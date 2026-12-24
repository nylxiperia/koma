use crate::theme::TEXT_CONTROL;
use gpui::{
    Anchor, AnchoredPositionMode, App, Bounds, BoxShadow, FocusHandle, ScrollHandle, Window,
    anchored, deferred, div, point, prelude::*, px, rems, size,
};

use super::{AppShell, ThemePalette, button, icon};

const PREFERRED_FAMILIES: [&str; 8] = [
    "LXGW Neo XiHei Plus",
    "LXGW Neo ZhiSong Plus",
    "Sarasa Gothic SC",
    "Noto Sans SC",
    "Noto Serif SC",
    "MiSans VF",
    "Microsoft YaHei UI",
    "Segoe UI",
];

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

fn choices<'a>(current: Option<&'a str>, fonts: &[String]) -> Vec<Option<&'a str>> {
    let mut families = vec![None];
    families.extend(
        PREFERRED_FAMILIES
            .into_iter()
            .filter(|name| installed(name, fonts))
            .map(Some),
    );
    if let Some(name) = current {
        if let Some(preset) = families
            .iter_mut()
            .find(|family| family.is_some_and(|preset| preset.eq_ignore_ascii_case(name)))
        {
            *preset = current;
        } else {
            families.push(current);
        }
    }
    families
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
                shell.settings.picker = Some(FontPicker::new(shell, cx));
                window.focus(&shell.settings.font_trigger, cx);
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

pub(super) struct FontPicker {
    scroll: ScrollHandle,
    options: Vec<FontOption>,
}

struct FontOption {
    family: Option<String>,
    name: String,
    selected: bool,
    focus: FocusHandle,
}

impl FontPicker {
    fn new(shell: &AppShell, cx: &App) -> Self {
        let current = shell.config.font.ui_family.as_deref();
        let fonts = &shell.installed_fonts;
        let scroll = ScrollHandle::new();
        let options = choices(current, fonts)
            .into_iter()
            .map(|family| FontOption {
                family: family.map(str::to_owned),
                name: label(family, fonts),
                selected: family == current,
                focus: cx.focus_handle().tab_stop(true),
            })
            .collect::<Vec<_>>();
        if let Some(index) = options.iter().position(|option| option.selected) {
            scroll.scroll_to_item(index);
        }
        Self { scroll, options }
    }

    pub(super) fn move_focus(&self, reverse: bool, window: &mut Window, cx: &mut App) {
        let current = self
            .options
            .iter()
            .position(|option| option.focus.is_focused(window));
        // The system default is always present. Keep Tab inside the deferred menu.
        let count = self.options.len();
        let index = if reverse {
            (current.unwrap_or(0) + count - 1) % count
        } else {
            current.map_or(0, |i| (i + 1) % count)
        };
        window.focus(&self.options[index].focus, cx);
        self.scroll.scroll_to_item(index);
    }

    pub(super) fn panel(&self, palette: ThemePalette, cx: &Context<AppShell>) -> impl IntoElement {
        div()
            .id("font-picker")
            .flex()
            .flex_col()
            .w(px(264.))
            .max_h(px(172.))
            .rounded(px(12.))
            .border_1()
            .border_color(palette.rule_strong)
            .bg(palette.elevated)
            .shadow(vec![
                BoxShadow::new(px(0.), px(5.), palette.shadow.into()).blur_radius(px(18.)),
            ])
            .text_size(rems(TEXT_CONTROL))
            .p(px(5.))
            .overflow_y_scroll()
            .track_scroll(&self.scroll)
            .occlude()
            .on_mouse_down_out(
                cx.listener(|shell, event: &gpui::MouseDownEvent, window, cx| {
                    // Let a second trigger click toggle once, on release.
                    let trigger = shell.settings.trigger_bounds.get();
                    if !trigger.contains(&event.position) {
                        shell.settings.dismiss_picker(window, cx);
                    }
                }),
            )
            .children(self.options.iter().enumerate().map(|(index, option)| {
                let family = option.family.clone();
                button(
                    ("font", index),
                    option.name.clone(),
                    palette,
                    true,
                    cx.listener(move |shell, _, window, cx| {
                        shell.settings.dismiss_picker(window, cx);
                        shell.change_config(cx, |config| config.font.ui_family.clone_from(&family));
                    }),
                )
                .track_focus(&option.focus)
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
                .when(option.selected, |el| {
                    el.bg(palette.hover)
                        .child(icon("M4 12l5 5L20 6", palette.ink, 13.))
                })
            }))
    }
}

#[cfg(test)]
mod tests {
    use super::{choices, label};

    #[test]
    fn offers_only_installed_presets_in_preference_order_plus_the_current_font() {
        let fonts = ["Custom", "Microsoft YaHei UI", "Noto Sans SC"].map(str::to_owned);
        let presets = vec![None, Some("Noto Sans SC"), Some("Microsoft YaHei UI")];
        assert_eq!(choices(None, &fonts), presets);
        assert_eq!(choices(Some("Noto Sans SC"), &fonts), presets);
        assert_eq!(
            choices(Some("noto sans SC"), &fonts),
            vec![None, Some("noto sans SC"), Some("Microsoft YaHei UI")]
        );
        assert_eq!(label(Some("CUSTOM"), &fonts), "CUSTOM");
        for current in ["Custom", "Missing", "Segoe UI"] {
            let mut expected = presets.clone();
            expected.push(Some(current));
            assert_eq!(choices(Some(current), &fonts), expected);
        }
        assert_eq!(label(Some("Missing"), &fonts), "Missing（未安装）");
        assert_eq!(label(Some("Custom"), &fonts), "Custom");
        assert_eq!(label(None, &fonts), "系统默认");
    }
}
