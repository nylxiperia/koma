use std::rc::Rc;

use gpui::{
    Anchor, AnchoredPositionMode, App, Bounds, FocusHandle, ScrollStrategy,
    UniformListScrollHandle, Window, anchored, deferred, div, point, prelude::*, px, rems, size,
    uniform_list,
};

use super::{AppShell, ThemePalette, button, icon};
use crate::{theme::TEXT_CONTROL, ui::popover};

pub(super) fn installed(name: &str, fonts: &[String]) -> bool {
    fonts.iter().any(|f| f.eq_ignore_ascii_case(name))
}

fn label(family: Option<&str>, fonts: &[String]) -> String {
    match family {
        None => "系统默认".to_owned(),
        Some(name) if installed(name, fonts) => name.to_owned(),
        Some(name) => format!("{name}（未安装）"),
    }
}

fn choices<'a>(current: Option<&'a str>, fonts: &'a [String]) -> Vec<Option<&'a str>> {
    let mut families = fonts.iter().map(String::as_str).collect::<Vec<_>>();
    families.sort_by_cached_key(|name| name.to_lowercase());
    families.dedup_by(|a, b| a.eq_ignore_ascii_case(b));
    if let Some(name) = current
        && !installed(name, fonts)
    {
        families.push(name);
    }
    std::iter::once(None)
        .chain(families.into_iter().map(Some))
        .collect()
}

pub(super) fn trigger(
    shell: &AppShell,
    palette: ThemePalette,
    cx: &Context<AppShell>,
) -> impl IntoElement {
    let current = label(
        shell.config.font.ui_family.as_deref(),
        &shell.installed_fonts,
    );
    let open = shell.settings.picker.is_some();
    let chevron = if open {
        "M6 15l6-6 6 6"
    } else {
        "M6 9l6 6 6-6"
    };

    let height = px(26.);
    let button = button(
        "font-trigger",
        format!("界面字体，{current}"),
        palette,
        true,
        cx.listener(|shell, _, window, cx| {
            if shell.settings.picker.is_some() {
                shell.settings.dismiss_picker(window, cx);
            } else {
                let picker = FontPicker::new(shell, cx);
                window.focus(&picker.focus_handle(), cx);
                shell.settings.picker = Some(picker);
                cx.notify();
            }
        }),
    )
    .track_focus(&shell.settings.font_trigger)
    .aria_expanded(open)
    .h(height)
    .min_w_0()
    .flex_shrink_1()
    .px(px(11.))
    .gap(px(8.))
    .bg(palette.surface)
    .text_size(rems(TEXT_CONTROL))
    .line_height(px(22.))
    .child(
        div()
            .min_w_0()
            .truncate()
            .text_ellipsis_middle()
            .child(current),
    )
    .child(icon(chevron, palette.muted, 11.));

    let bounds = shell.settings.trigger_bounds.clone();
    div()
        .flex()
        .min_w_0()
        .on_children_prepainted(move |children, _, _| {
            if let Some(trigger) = children.first() {
                bounds.set(*trigger);
            }
        })
        .child(button)
        .when_some(shell.settings.picker.as_ref(), |el, picker| {
            // This zero-size origin follows the trigger through scrolling and resizing.
            // Only the button contributes to the row's layout.
            let menu = anchored()
                .position_mode(AnchoredPositionMode::Local)
                .anchor(Anchor::TopRight)
                .attach(
                    Bounds::new(point(px(0.), px(0.)), size(px(0.), height)),
                    Anchor::BottomRight,
                )
                .offset(point(px(0.), px(6.)))
                .snap_to_window_with_margin(px(12.))
                .child(picker.panel(palette, cx));
            el.child(
                div()
                    .absolute()
                    .top_0()
                    .right_0()
                    .size_0()
                    .child(deferred(menu)),
            )
        })
}

pub(crate) enum FontChoice {
    SystemDefault,
    Family(String),
}

impl FontChoice {
    pub(crate) fn into_option(self) -> Option<String> {
        match self {
            Self::SystemDefault => None,
            Self::Family(name) => Some(name),
        }
    }
}

pub(super) struct FontPicker {
    focus: FocusHandle,
    scroll: UniformListScrollHandle,
    options: Rc<[FontOption]>,
    active: usize,
}

struct FontOption {
    family: Option<String>,
    name: String,
    selected: bool,
}

impl FontPicker {
    fn new(shell: &AppShell, cx: &App) -> Self {
        let current = shell.config.font.ui_family.as_deref();
        let fonts = &shell.installed_fonts;
        let scroll = UniformListScrollHandle::new();
        let options = choices(current, fonts)
            .into_iter()
            .map(|family| {
                let selected = match (family, current) {
                    (Some(name), Some(current)) => name.eq_ignore_ascii_case(current),
                    _ => family == current,
                };
                // Only a configured custom family can be missing.
                let name = if selected {
                    label(family, fonts)
                } else {
                    family.unwrap_or("系统默认").to_owned()
                };
                FontOption {
                    family: family.map(str::to_owned),
                    name,
                    selected,
                }
            })
            .collect::<Rc<[_]>>();
        let active = options
            .iter()
            .position(|option| option.selected)
            .unwrap_or(0);
        scroll.scroll_to_item(active, ScrollStrategy::Nearest);
        Self {
            focus: cx.focus_handle(),
            scroll,
            options,
            active,
        }
    }

    pub(super) fn focus_handle(&self) -> FocusHandle {
        self.focus.clone()
    }

    pub(super) fn move_focus(&mut self, reverse: bool, window: &mut Window, cx: &mut App) {
        let count = self.options.len();
        if count == 0 {
            return;
        }
        self.active = if reverse {
            (self.active + count - 1) % count
        } else {
            (self.active + 1) % count
        };
        window.focus(&self.focus, cx);
        self.scroll.scroll_to_item(self.active, ScrollStrategy::Nearest);
    }

    pub(super) fn active_family(&self) -> Option<FontChoice> {
        self.options.get(self.active).map(|option| {
            option
                .family
                .clone()
                .map_or(FontChoice::SystemDefault, FontChoice::Family)
        })
    }

    pub(super) fn panel(&self, palette: ThemePalette, cx: &Context<AppShell>) -> impl IntoElement {
        let options = self.options.clone();
        let active = self.active;
        let shell = cx.entity();
        let list = uniform_list("font-list", options.len(), move |range, window, _| {
            range
                .map(|index| {
                    let option = &options[index];
                    let family = option.family.clone();
                    let highlighted = index == active;
                    button(
                        ("font", index),
                        option.name.clone(),
                        palette,
                        true,
                        window.listener_for(&shell, move |shell, _, window, cx| {
                            shell.settings.dismiss_picker(window, cx);
                            shell.change_config(cx, |config| {
                                config.font.ui_family.clone_from(&family);
                            });
                        }),
                    )
                    .aria_selected(option.selected)
                    .h(px(28.))
                    .px(px(10.))
                    .gap(px(8.))
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .truncate()
                            .text_ellipsis_middle()
                            .child(option.name.clone()),
                    )
                    .when(option.selected || highlighted, |el| el.bg(palette.hover))
                    .when(option.selected, |el| {
                        el.child(icon("M4 12l5 5L20 6", palette.ink, 13.))
                    })
                })
                .collect()
        })
        .track_scroll(&self.scroll)
        .w_full()
        .h(px(28. * self.options.len().min(10) as f32));

        popover("font-picker", palette)
            .track_focus(&self.focus)
            .w(px(264.))
            .overflow_hidden()
            .on_mouse_down_out(
                cx.listener(|shell, event: &gpui::MouseDownEvent, window, cx| {
                    // Let a second trigger click toggle once, on release.
                    let trigger = shell.settings.trigger_bounds.get();
                    if !trigger.contains(&event.position) {
                        shell.settings.dismiss_picker(window, cx);
                    }
                }),
            )
            .child(list)
    }
}

#[cfg(test)]
mod tests {
    use super::{choices, label};

    #[test]
    fn lists_every_family_in_alphabetical_order_after_system_default() {
        let fonts =
            ["Zeta", "Custom", "alpha", "宋体", "Custom", "Noto Sans SC"].map(str::to_owned);
        let all = vec![
            None,
            Some("alpha"),
            Some("Custom"),
            Some("Noto Sans SC"),
            Some("Zeta"),
            Some("宋体"),
        ];
        assert_eq!(choices(None, &fonts), all);
        assert_eq!(choices(Some("CUSTOM"), &fonts), all);
        assert_eq!(choices(None, &[]), vec![None]);
        assert_eq!(label(Some("CUSTOM"), &fonts), "CUSTOM");
        assert_eq!(label(None, &fonts), "系统默认");
    }

    #[test]
    fn missing_current_family_is_appended_and_marked() {
        let fonts = ["Zeta"].map(str::to_owned);
        assert_eq!(
            choices(Some("Missing"), &fonts),
            vec![None, Some("Zeta"), Some("Missing")]
        );
        assert_eq!(label(Some("Missing"), &fonts), "Missing（未安装）");
    }
}
