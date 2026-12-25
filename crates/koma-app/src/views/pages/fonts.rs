use std::{ops::Range, rc::Rc, time::Duration};

use gpui::{
    Anchor, AnchoredPositionMode, App, Bounds, ElementInputHandler, EntityInputHandler,
    FocusHandle, MouseButton, Pixels, Point, ScrollStrategy, Task, UTF16Selection,
    UniformListScrollHandle, Window, anchored, canvas, deferred, div, point, prelude::*, px, rems,
    size, uniform_list,
};

use super::{AppShell, ThemePalette, button, icon};
use crate::{
    theme::TEXT_CONTROL,
    ui::{CONTROL_HEIGHT, popover, uniform_scrollbar},
};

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
    let open = shell.settings.picker_open();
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
            shell.dropdown.open = None;
            shell.mode_menu.dismiss();
            if shell.settings.picker_open() {
                shell.settings.dismiss_picker(window, cx);
            } else {
                let mut picker = FontPicker::new(
                    shell.config.font.ui_family.as_deref(),
                    &shell.installed_fonts,
                    cx,
                );
                window.focus(&picker.panel_focus, cx);
                picker.search_blur =
                    Some(cx.on_blur(&picker.search_focus, window, |shell, _, cx| {
                        if let Some(picker) = &mut shell.settings.picker {
                            picker.caret_blink = None;
                            picker.caret_visible = false;
                            picker.marked = None;
                            cx.notify();
                        }
                    }));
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
            let focused = window.is_some_and(|window| picker.search_focused(window));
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
                .child(picker.panel(palette, focused, cx));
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
    panel_focus: FocusHandle,
    search_focus: FocusHandle,
    search_blur: Option<gpui::Subscription>,
    scroll: UniformListScrollHandle,
    options: Rc<[FontOption]>,
    filtered: Rc<[usize]>,
    query: String,
    marked: Option<Range<usize>>,
    active: usize,
    keyboard_navigation: bool,
    caret_visible: bool,
    caret_blink: Option<Task<()>>,
}

struct FontOption {
    family: Option<String>,
    name: String,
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
                || option.name.to_lowercase().contains(&query)
                || (option.family.is_none() && "default".contains(&query)))
            .then_some(i)
        })
        .collect()
}

impl FontPicker {
    fn new(current: Option<&str>, fonts: &[String], cx: &App) -> Self {
        let scroll = UniformListScrollHandle::new();
        let options = choices(current, fonts)
            .into_iter()
            .map(|family| {
                let selected = match (family, current) {
                    (Some(name), Some(current)) => name.eq_ignore_ascii_case(current),
                    _ => family == current,
                };
                let is_installed = family.is_some_and(|name| installed(name, fonts));
                // Only a configured custom family can be missing.
                let name = if selected {
                    label(family, fonts)
                } else {
                    family.unwrap_or("系统默认").to_owned()
                };
                FontOption {
                    family: family.map(str::to_owned),
                    name,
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
            search_focus: cx.focus_handle(),
            search_blur: None,
            scroll,
            filtered: filter_choices(&options, ""),
            query: String::new(),
            marked: None,
            options,
            active,
            keyboard_navigation: false,
            caret_visible: false,
            caret_blink: None,
        }
    }

    pub(super) fn reset_caret(&mut self, cx: &mut Context<AppShell>) {
        self.caret_visible = true;
        drop(self.caret_blink.take());
        self.caret_blink = Some(cx.spawn(async move |shell, cx| {
            loop {
                cx.background_executor()
                    .timer(Duration::from_millis(530))
                    .await;
                let keep_running = shell
                    .update(cx, |shell, cx| {
                        if let Some(picker) = &mut shell.settings.picker {
                            picker.caret_visible = !picker.caret_visible;
                            cx.notify();
                            true
                        } else {
                            false
                        }
                    })
                    .unwrap_or(false);
                if !keep_running {
                    break;
                }
            }
        }));
    }

    pub(super) fn search_focused(&self, window: &Window) -> bool {
        self.search_focus.is_focused(window)
    }

    pub(super) fn is_empty(&self) -> bool {
        self.query.is_empty()
    }

    fn refilter(&mut self) {
        self.filtered = filter_choices(&self.options, &self.query);
        self.active = 0;
        self.keyboard_navigation = false;
        self.scroll.scroll_to_item(0, ScrollStrategy::Top);
    }

    pub(super) fn erase(&mut self, all: bool, window: &Window) {
        self.marked = None;
        if all {
            self.query.clear();
        } else {
            self.query.pop();
        }
        self.refilter();
        window.notify_text_input_changed(&self.search_focus);
    }

    fn replace(&mut self, range: Option<Range<usize>>, text: &str, mark: bool) {
        let text: String = text.chars().filter(|c| !c.is_control()).collect();
        if text.is_empty() && range.is_none() && self.marked.is_none() {
            return;
        }
        let mut units: Vec<_> = self.query.encode_utf16().collect();
        let range = range
            .or_else(|| self.marked.clone())
            .unwrap_or(units.len()..units.len());
        if units.get(range.clone()).is_none() {
            return;
        }
        self.marked = (mark && !text.is_empty())
            .then(|| range.start..range.start + text.encode_utf16().count());
        units.splice(range, text.encode_utf16());
        self.query = String::from_utf16_lossy(&units);
        self.refilter();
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
        focused: bool,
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
                            shell.settings.dismiss_picker(window, cx);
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
                            && let Some(picker) = &mut shell.settings.picker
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

        let focus = self.search_focus.clone();
        let show_caret = focused && self.caret_visible;
        let caret = || {
            div()
                .flex_none()
                .w(px(1.5))
                .h(px(14.))
                .rounded_full()
                .bg(palette.ink)
                .when(!show_caret, |el| el.opacity(0.))
        };
        let entity = cx.entity();
        let search = div()
            .track_focus(&self.search_focus)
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
                    if let Some(picker) = &mut shell.settings.picker {
                        window.focus(&picker.search_focus, cx);
                        picker.reset_caret(cx);
                        cx.notify();
                    }
                }),
            )
            .child(icon(
                "M17 17l4 4 M18 10.5a7.5 7.5 0 1 1-15 0 7.5 7.5 0 1 1 15 0",
                palette.muted,
                14.5,
            ))
            .child(
                div()
                    .relative()
                    .flex()
                    .items_center()
                    .flex_1()
                    .min_w_0()
                    .h_full()
                    .child(
                        canvas(
                            |_, _, _| (),
                            move |bounds, (), window, cx| {
                                window.handle_input(
                                    &focus,
                                    ElementInputHandler::new(bounds, entity),
                                    cx,
                                );
                            },
                        )
                        .absolute()
                        .size_full(),
                    )
                    .when(self.is_empty() && !focused, |el| {
                        el.child(
                            div()
                                .flex_1()
                                .min_w_0()
                                .truncate()
                                .text_color(palette.muted)
                                .child("搜索字体…"),
                        )
                    })
                    .when(!self.is_empty(), |el| {
                        el.child(
                            div()
                                .min_w_0()
                                .truncate()
                                .text_ellipsis_middle()
                                .child(self.query.clone()),
                        )
                    })
                    .when(focused, |el| el.child(caret())),
            )
            .when(!self.is_empty(), |el| {
                el.child(
                    button(
                        "clear-query",
                        "清除搜索",
                        palette,
                        true,
                        cx.listener(|shell, _, window, cx| {
                            if let Some(picker) = &mut shell.settings.picker {
                                window.focus(&picker.search_focus, cx);
                                picker.erase(true, window);
                                picker.reset_caret(cx);
                                cx.notify();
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
            .on_mouse_down_out(
                cx.listener(|shell, event: &gpui::MouseDownEvent, window, cx| {
                    // Let a second trigger click toggle once, on release.
                    let trigger = shell.settings.trigger_bounds.get();
                    if !trigger.contains(&event.position) {
                        shell.settings.dismiss_picker(window, cx);
                    }
                }),
            )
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

// GPUI sends both ordinary character input and IME commits through this handler.
// Only register it while the search field owns focus.
impl EntityInputHandler for AppShell {
    fn text_for_range(
        &mut self,
        range: Range<usize>,
        _: &mut Option<Range<usize>>,
        _: &mut Window,
        _: &mut Context<Self>,
    ) -> Option<String> {
        let units: Vec<_> = self
            .settings
            .picker
            .as_ref()?
            .query
            .encode_utf16()
            .collect();
        Some(String::from_utf16_lossy(units.get(range)?))
    }

    fn selected_text_range(
        &mut self,
        _: bool,
        _: &mut Window,
        _: &mut Context<Self>,
    ) -> Option<UTF16Selection> {
        let end = self.settings.picker.as_ref()?.query.encode_utf16().count();
        Some(UTF16Selection {
            range: end..end,
            reversed: false,
        })
    }

    fn marked_text_range(&self, _: &mut Window, _: &mut Context<Self>) -> Option<Range<usize>> {
        self.settings.picker.as_ref()?.marked.clone()
    }

    fn unmark_text(&mut self, _: &mut Window, _: &mut Context<Self>) {
        if let Some(picker) = &mut self.settings.picker {
            picker.marked = None;
        }
    }

    fn replace_text_in_range(
        &mut self,
        range: Option<Range<usize>>,
        text: &str,
        _: &mut Window,
        cx: &mut Context<Self>,
    ) {
        // Windows can report Ctrl+Alt for printable AltGr input.
        if let Some(picker) = &mut self.settings.picker {
            picker.replace(range, text, false);
            picker.reset_caret(cx);
            cx.notify();
        }
    }

    fn replace_and_mark_text_in_range(
        &mut self,
        range: Option<Range<usize>>,
        text: &str,
        _: Option<Range<usize>>,
        _: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if let Some(picker) = &mut self.settings.picker {
            picker.replace(range, text, true);
            picker.reset_caret(cx);
            cx.notify();
        }
    }

    fn bounds_for_range(
        &mut self,
        _: Range<usize>,
        bounds: Bounds<Pixels>,
        _: &mut Window,
        _: &mut Context<Self>,
    ) -> Option<Bounds<Pixels>> {
        Some(bounds)
    }

    fn character_index_for_point(
        &mut self,
        _: Point<Pixels>,
        _: &mut Window,
        _: &mut Context<Self>,
    ) -> Option<usize> {
        Some(self.settings.picker.as_ref()?.query.encode_utf16().count())
    }
}

#[cfg(test)]
mod tests {
    use super::{FontOption, FontPicker, choices, filter_choices, label};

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
            picker.refilter();
            assert!(!picker.keyboard_navigation);
            assert!(picker.is_empty());
            assert!(!picker.caret_visible);
            assert!(picker.caret_blink.is_none());
            cx.quit();
        });
    }

    #[test]
    fn altgr_text_filters_fonts_and_control_input_preserves_selection() {
        gpui_platform::headless().run(|cx| {
            let fonts = ["Łódź", "Mały"].map(str::to_owned);
            let mut picker = FontPicker::new(None, &fonts, cx);
            picker.replace(None, "ł", false);
            assert_eq!(picker.query, "ł");
            assert_eq!(picker.filtered.len(), 2);
            picker.active = 1;
            picker.replace(None, "\u{1}\r\n", false);
            assert_eq!(picker.query, "ł");
            assert_eq!(picker.active, 1);
            picker.replace(Some(0..1), "", false);
            assert!(picker.is_empty());
            cx.quit();
        });
    }

    #[test]
    fn search_matches_substrings_and_default_alias_in_display_order() {
        let fonts = ["Noto Sans SC", "思源宋体", "Zeta Sans"].map(str::to_owned);
        let options: Vec<_> = choices(None, &fonts)
            .into_iter()
            .map(|family| FontOption {
                family: family.map(str::to_owned),
                name: label(family, &fonts),
                installed: family.is_some_and(|name| super::installed(name, &fonts)),
                selected: false,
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
