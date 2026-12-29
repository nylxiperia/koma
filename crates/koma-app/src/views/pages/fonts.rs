use super::{AppShell, ThemePalette, button, icon};
use crate::views::{
    input::{self, Input},
    shell::ActivePopover,
};
use crate::{
    theme::TEXT_CONTROL,
    ui::{CONTROL_HEIGHT, popover, uniform_scrollbar},
};
use gpui::{
    Anchor, AnchoredPositionMode, App, Bounds, Entity, FocusHandle, MouseButton, ScrollStrategy,
    UniformListScrollHandle, Window, anchored, deferred, div, point, prelude::*, px, rems, size,
    uniform_list,
};
use std::rc::Rc;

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
    window: Option<&Window>,
    cx: &Context<AppShell>,
) -> impl IntoElement {
    let current = label(
        shell.config.font.ui_family.as_deref(),
        &shell.installed_fonts,
    );
    let active = shell.font_picker();
    let open = active.is_some();
    let chevron = if open {
        "M6 15l6-6 6 6"
    } else {
        "M6 9l6 6 6-6"
    };

    let height = CONTROL_HEIGHT;
    let button = button(
        "font-trigger",
        format!("界面字体，{current}"),
        palette,
        true,
        cx.listener(|shell, _, window, cx| {
            if shell.font_picker().is_some() {
                shell.dismiss_lists(window, cx);
            } else {
                let picker = FontPicker::new(
                    shell.config.font.ui_family.as_deref(),
                    &shell.installed_fonts,
                    cx,
                );
                window.focus(&picker.panel_focus, cx);
                cx.observe(&picker.search, |shell, search, cx| {
                    if let ActivePopover::Font(picker) = &mut shell.popover
                        && picker.search == search
                    {
                        picker.refilter(cx);
                        cx.notify();
                    }
                })
                .detach();
                shell.popover = ActivePopover::Font(Box::new(picker));
            }
            cx.notify();
        }),
    )
    .debug_selector(|| "font-trigger".into())
    .track_focus(&shell.settings.font_trigger)
    .aria_expanded(open)
    .h(height)
    .min_w_0()
    .flex_shrink_1()
    .px(px(11.))
    .gap(px(8.))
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

    div()
        .flex()
        .min_w_0()
        .child(button)
        .when_some(active, |el, picker| {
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
                .child(picker.panel(palette, window, cx));
            el.child(
                div()
                    .absolute()
                    .top_0()
                    .right_0()
                    .size_0()
                    .child(deferred(menu).with_priority(1)),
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

impl AppShell {
    fn font_picker(&self) -> Option<&FontPicker> {
        match &self.popover {
            ActivePopover::Font(picker) => Some(picker),
            _ => None,
        }
    }

    pub(in crate::views) fn font_key(
        &mut self,
        stroke: &gpui::Keystroke,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let ActivePopover::Font(picker) = &mut self.popover else {
            return;
        };
        let key = stroke.key.as_str();
        let input = picker.search.read(cx);
        if input.is_focused(window) && input.composing() && key != "tab" {
            return;
        }
        match key {
            "escape" if input.is_focused(window) && !input.text.is_empty() => {
                picker.clear(window, cx);
            }
            "escape" => self.dismiss_lists(window, cx),
            "up" | "down" | "tab" => {
                picker.move_focus(key == "up" || (key == "tab" && stroke.modifiers.shift));
            }
            "enter" => {
                if let Some(choice) = picker.active_family() {
                    self.dismiss_lists(window, cx);
                    self.change_config(cx, |config| config.font.ui_family = choice.into_option());
                }
            }
            _ => return,
        }
        window.prevent_default();
        cx.stop_propagation();
        cx.notify();
    }
}

pub(in crate::views) struct FontPicker {
    panel_focus: FocusHandle,
    search: Entity<Input>,
    scroll: UniformListScrollHandle,
    options: Rc<[FontOption]>,
    filtered: Rc<[usize]>,
    edit_gen: u64,
    active: usize,
    keyboard_navigation: bool,
}

struct FontOption {
    family: Option<String>,
    name: String,
    name_lower: String,
    installed: bool,
    selected: bool,
}

fn filter_choices(options: &[FontOption], query: &str) -> Rc<[usize]> {
    let query = query.to_lowercase();
    options
        .iter()
        .enumerate()
        .filter_map(|(i, option)| {
            (query.is_empty()
                || option.name_lower.contains(&query)
                || (option.family.is_none() && "default".contains(&query)))
            .then_some(i)
        })
        .collect()
}

impl FontPicker {
    fn new(current: Option<&str>, fonts: &[String], cx: &mut App) -> Self {
        let scroll = UniformListScrollHandle::new();
        let current_installed = current.is_some_and(|name| installed(name, fonts));
        let all_choices = choices(current, fonts);
        let missing_last = current.is_some() && !current_installed;
        let last_index = all_choices.len().saturating_sub(1);
        let options = all_choices
            .into_iter()
            .enumerate()
            .map(|(idx, family)| {
                let is_installed = family.is_some() && !(missing_last && idx == last_index);
                let selected = match (family, current) {
                    (Some(name), Some(current)) => name.eq_ignore_ascii_case(current),
                    _ => family == current,
                };
                // Only a configured custom family can be missing.
                let name = match family {
                    None => "系统默认".to_owned(),
                    Some(name) if selected && !is_installed => format!("{name}（未安装）"),
                    Some(name) => name.to_owned(),
                };
                let name_lower = name.to_lowercase();
                FontOption {
                    family: family.map(str::to_owned),
                    name,
                    name_lower,
                    installed: is_installed,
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
            panel_focus: cx.focus_handle(),
            search: Input::font_search(cx),
            scroll,
            filtered: filter_choices(&options, ""),
            edit_gen: 0,
            options,
            active,
            keyboard_navigation: false,
        }
    }

    fn refilter(&mut self, cx: &App) {
        let input = self.search.read(cx);
        if self.edit_gen == input.edit_gen {
            return;
        }
        self.edit_gen = input.edit_gen;
        self.filtered = filter_choices(&self.options, &input.text);
        self.active = 0;
        self.keyboard_navigation = false;
        self.scroll.scroll_to_item(0, ScrollStrategy::Top);
    }

    fn clear(&self, window: &mut Window, cx: &mut Context<AppShell>) {
        self.search.update(cx, |input, cx| input.clear(window, cx));
    }

    pub(super) fn move_focus(&mut self, reverse: bool) {
        let count = self.filtered.len();
        if count == 0 {
            return;
        }
        self.keyboard_navigation = true;
        self.active = if reverse {
            (self.active + count - 1) % count
        } else {
            (self.active + 1) % count
        };
        self.scroll
            .scroll_to_item(self.active, ScrollStrategy::Nearest);
    }

    pub(super) fn active_family(&self) -> Option<FontChoice> {
        self.filtered.get(self.active).map(|&i| {
            let option = &self.options[i];
            option
                .family
                .clone()
                .map_or(FontChoice::SystemDefault, FontChoice::Family)
        })
    }

    pub(super) fn panel(
        &self,
        palette: ThemePalette,
        window: Option<&Window>,
        cx: &Context<AppShell>,
    ) -> impl IntoElement {
        let options = self.options.clone();
        let active = self.keyboard_navigation.then_some(self.active);
        let shell = cx.entity();
        let filtered = self.filtered.clone();
        let list = uniform_list("font-list", filtered.len(), move |range, window, _| {
            range
                .map(|index| {
                    let option = &options[filtered[index]];
                    let family = option.family.clone();
                    let preview_family = option.installed.then(|| option.family.clone()).flatten();
                    let highlighted = Some(index) == active;
                    button(
                        ("font", index),
                        option.name.clone(),
                        palette,
                        true,
                        window.listener_for(&shell, move |shell, _, window, cx| {
                            shell.dismiss_lists(window, cx);
                            shell.change_config(cx, |config| {
                                config.font.ui_family.clone_from(&family);
                            });
                        }),
                    )
                    .aria_selected(option.selected)
                    .w_full()
                    .h(CONTROL_HEIGHT)
                    .px(px(10.))
                    .on_hover(window.listener_for(&shell, |shell, over: &bool, _, cx| {
                        if *over
                            && let ActivePopover::Font(picker) = &mut shell.popover
                            && picker.keyboard_navigation
                        {
                            picker.keyboard_navigation = false;
                            cx.notify();
                        }
                    }))
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .truncate()
                            .text_ellipsis_middle()
                            .when_some(preview_family, Styled::font_family)
                            .child(option.name.clone()),
                    )
                    .when(highlighted, |el| el.bg(palette.hover))
                })
                .collect()
        })
        .track_scroll(&self.scroll)
        .w_full()
        .h(CONTROL_HEIGHT * self.filtered.len().min(10) as f32);

        let focused = window.is_some_and(|w| self.search.read(cx).is_focused(w));
        let search = div()
            .flex()
            .items_center()
            .flex_none()
            .h(CONTROL_HEIGHT)
            .mx(px(3.))
            .my(px(4.))
            .pl(px(10.))
            .pr(px(3.))
            .gap(px(7.))
            .rounded_full()
            .border_1()
            .border_color(if focused {
                palette.rule_strong
            } else {
                palette.surface
            })
            .bg(palette.surface)
            .cursor_text()
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(|shell, _, window, cx| {
                    if let Some(picker) = shell.font_picker() {
                        picker
                            .search
                            .update(cx, |input, cx| input.focus(window, cx));
                    }
                }),
            )
            .child(icon(
                "M17 17l4 4 M18 10.5a7.5 7.5 0 1 1-15 0 7.5 7.5 0 1 1 15 0",
                palette.muted,
                14.5,
            ))
            .child(
                input::field(&self.search, "搜索字体…", palette, window, cx, |_, _, _| {})
                    .relative()
                    .px_0()
                    .border_0()
                    .h_full()
                    .min_w_0(),
            )
            .when(!self.search.read(cx).text.is_empty(), |el| {
                el.child(
                    button(
                        "clear-query",
                        "清除搜索",
                        palette,
                        true,
                        cx.listener(|shell, _, window, cx| {
                            if let Some(picker) = shell.font_picker() {
                                picker.clear(window, cx);
                            }
                        }),
                    )
                    .size(px(22.))
                    .justify_center()
                    .text_color(palette.muted)
                    .child("×"),
                )
            });

        popover("font-picker", palette)
            .track_focus(&self.panel_focus)
            .w(px(264.))
            .overflow_hidden()
            .child(search)
            .when(self.filtered.is_empty(), |el| {
                el.child(
                    div()
                        .py(px(16.))
                        .text_center()
                        .text_color(palette.muted)
                        .child("无匹配字体"),
                )
            })
            .when(!self.filtered.is_empty(), |el| {
                el.child(list)
                    .child(uniform_scrollbar("font-scrollbar", &self.scroll, palette))
            })
    }
}

#[cfg(test)]
mod tests {
    use super::{FontOption, FontPicker, choices, filter_choices, label};

    #[cfg(debug_assertions)]
    #[gpui::test]
    fn font_field_edits_filter_and_escape_clears_then_returns_focus(cx: &mut gpui::TestAppContext) {
        use super::{ActivePopover, AppShell};
        use gpui::{Modifiers, point, px};
        use koma_storage::{AppPaths, ConfigStore};
        let Ok(root) = tempfile::tempdir() else {
            panic!("temp dir")
        };
        let paths = AppPaths::under_root(root.path());
        let (shell, cx) = cx.add_window_view(|window, cx| {
            let mut s = AppShell::new(
                koma_core::AppConfig::default(),
                ConfigStore::new(paths.config_file()),
                &paths,
                cx,
            );
            s.persistence.pending = None;
            s.installed_fonts = vec!["Demo".into(), "Mono".into()];
            s.history.navigate(crate::router::Route::Settings);
            window.focus(&s.focus_handle(), cx);
            s
        });
        let Some(trigger) = cx.debug_bounds("font-trigger") else {
            panic!("trigger")
        };
        cx.simulate_click(trigger.center(), Modifiers::none());
        let Some(panel) = cx.debug_bounds("font-picker") else {
            panic!("panel")
        };
        cx.simulate_click(panel.origin + point(px(54.), px(18.)), Modifiers::none());
        cx.simulate_input("Dem");
        cx.simulate_keystrokes("left backspace");
        shell.read_with(cx, |s, cx| {
            let ActivePopover::Font(picker) = &s.popover else {
                panic!("picker")
            };
            assert_eq!(picker.search.read(cx).text, "Dm");
            assert_eq!(picker.filtered.len(), 0);
        });
        cx.simulate_keystrokes("escape");
        shell.read_with(cx, |s, cx| {
            let ActivePopover::Font(picker) = &s.popover else {
                panic!("picker")
            };
            assert_eq!(picker.search.read(cx).text, "");
            assert_eq!(picker.filtered.len(), 3);
        });
        cx.simulate_keystrokes("escape");
        cx.update(|window, cx| {
            assert!(!shell.read(cx).popover.is_open());
            assert!(shell.read(cx).settings.font_trigger.is_focused(window));
        });
    }

    #[test]
    fn keyboard_navigation_does_not_start_the_search_caret() {
        gpui_platform::headless().run(|cx| {
            let mut picker = FontPicker::new(None, &["Demo".into()], cx);
            assert!(!picker.keyboard_navigation);
            picker.move_focus(false);
            assert!(picker.keyboard_navigation);
            assert_eq!(
                picker
                    .active_family()
                    .and_then(super::FontChoice::into_option)
                    .as_deref(),
                Some("Demo")
            );
            picker.move_focus(true);
            assert_eq!(picker.active, 0);
            picker
                .search
                .update(cx, |input, cx| input.replace(None, "Demo", false, None, cx));
            picker.refilter(cx);
            assert!(!picker.keyboard_navigation);
            assert_eq!(picker.filtered.len(), 1);
            assert!(!picker.search.read(cx).blinking());
            cx.quit();
        });
    }

    #[test]
    fn altgr_text_filters_fonts_and_control_input_preserves_selection() {
        gpui_platform::headless().run(|cx| {
            let fonts = ["Łódź", "Mały"].map(str::to_owned);
            let mut picker = FontPicker::new(None, &fonts, cx);
            picker
                .search
                .update(cx, |input, cx| input.replace(None, "ł", false, None, cx));
            picker.refilter(cx);
            assert_eq!(picker.search.read(cx).text, "ł");
            assert_eq!(picker.filtered.len(), 2);
            picker.active = 1;
            picker.search.update(cx, |input, cx| {
                input.replace(None, "\u{1}\r\n", false, None, cx);
            });
            picker.refilter(cx);
            assert_eq!(picker.search.read(cx).text, "ł");
            assert_eq!(picker.active, 1);
            picker.search.update(cx, |input, cx| {
                input.replace(Some(0..1), "", false, None, cx);
            });
            picker.refilter(cx);
            assert_eq!(picker.search.read(cx).text, "");
            cx.quit();
        });
    }

    #[test]
    fn search_matches_substrings_and_default_alias_in_display_order() {
        let fonts = ["Noto Sans SC", "思源宋体", "Zeta Sans"].map(str::to_owned);
        let options: Vec<_> = choices(None, &fonts)
            .into_iter()
            .map(|family| {
                let name = label(family, &fonts);
                let name_lower = name.to_lowercase();
                FontOption {
                    family: family.map(str::to_owned),
                    name,
                    name_lower,
                    installed: family.is_some_and(|name| super::installed(name, &fonts)),
                    selected: false,
                }
            })
            .collect();
        for (query, matches) in [
            ("", &[0, 1, 2, 3][..]),
            ("系统", &[0]),
            ("DeFaULT", &[0]),
            ("sAnS", &[1, 2]),
            ("o s", &[1]),
            ("宋体", &[3]),
            ("missing", &[]),
        ] {
            assert_eq!(&*filter_choices(&options, query), matches);
        }
    }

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
