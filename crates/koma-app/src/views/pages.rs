mod fonts;

use std::{cell::Cell, rc::Rc};

use gpui::{
    App, Bounds, BoxShadow, Div, FocusHandle, FontWeight, Pixels, ScrollHandle, Window, div,
    prelude::*, px, rems,
};
use koma_core::{FontConfig, ReadingAxis, ThemeMode};

use super::{AppShell, explore::SourceSettings};
use crate::{
    theme::{TEXT_BODY, TEXT_CONTROL, TEXT_HEADING, ThemePalette},
    ui::{MOON_ICON, SUN_ICON, button, icon},
};

fn column() -> Div {
    div().flex().flex_col().flex_none().w_full().max_w(px(600.))
}

pub(super) fn pill(
    id: impl Into<gpui::ElementId>,
    label: impl Into<gpui::SharedString>,
    selected: bool,
    palette: ThemePalette,
    action: impl Fn(&gpui::ClickEvent, &mut Window, &mut App) + 'static,
) -> gpui::Stateful<Div> {
    let label = label.into();
    button(id, label.clone(), palette, true, action)
        .aria_selected(selected)
        .px(px(11.))
        .h(px(26.))
        .text_size(rems(TEXT_CONTROL))
        .text_color(if selected { palette.ink } else { palette.muted })
        .when(selected, |el| el.bg(palette.hover))
        .child(label)
}

pub(super) fn heading(shell: &AppShell, title: impl Into<gpui::SharedString>) -> Div {
    div()
        .text_size(rems(TEXT_HEADING))
        .font_weight(FontWeight::SEMIBOLD)
        .when(shell.config.font.ui_family.is_none(), |el| {
            el.when_some(shell.settings.serif, Styled::font_family)
        })
        .child(title.into())
}

pub(super) fn mono(state: &SettingsState) -> Div {
    div()
        .text_size(rems(TEXT_CONTROL))
        .when_some(state.mono, Styled::font_family)
}

pub(super) fn page(
    shell: &AppShell,
    palette: ThemePalette,
    window: &Window,
    cx: &Context<AppShell>,
) -> impl IntoElement {
    // Increase the margin from 24 px at minimum width to 56 px at 936 px.
    let margin = (px(24.) + (window.viewport_size().width - px(680.)) / 8.).clamp(px(24.), px(56.));
    settings_page(shell, palette, margin, Some(window), cx)
}

fn settings_page(
    shell: &AppShell,
    palette: ThemePalette,
    margin: Pixels,
    window: Option<&Window>,
    cx: &Context<AppShell>,
) -> Div {
    let content = if shell.settings.sources.has_panel() {
        shell
            .source_settings_page(palette, window, cx)
            .into_any_element()
    } else {
        let viewport = div()
            .id("settings")
            .flex_1()
            .min_h_0()
            .overflow_y_scroll()
            .flex()
            .flex_col()
            .items_center()
            .w_full()
            .pb(px(56.));
        viewport
            .track_scroll(&shell.settings.scroll)
            .on_scroll(cx.listener(|shell, _, window, cx| {
                if shell.settings.picker.is_some() {
                    shell.settings.dismiss_picker(window, cx);
                }
            }))
            .children(settings(shell, palette, window, cx))
            .into_any_element()
    };
    div()
        .flex()
        .flex_col()
        .flex_1()
        .min_h_0()
        .items_center()
        .px(margin)
        .pt(px(36.))
        .child(content)
}

impl AppShell {
    pub(super) fn manage_sources(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.navigate(crate::router::Route::Settings, window, cx);
        self.settings.scroll.scroll_to_item(2);
    }
}

pub(super) struct SettingsState {
    pub(super) sources: SourceSettings,
    scroll: ScrollHandle,
    appearance: FocusHandle,
    font_trigger: FocusHandle,
    trigger_bounds: Rc<Cell<Bounds<Pixels>>>,
    picker: Option<fonts::FontPicker>,
    reading: FocusHandle,
    source_section: FocusHandle,
    last_tab_section: Option<usize>,
    serif: Option<&'static str>,
    mono: Option<&'static str>,
}

impl SettingsState {
    pub fn new(cx: &App, fonts: &[String]) -> Self {
        Self {
            sources: SourceSettings::default(),
            scroll: ScrollHandle::new(),
            appearance: cx.focus_handle(),
            font_trigger: cx.focus_handle().tab_stop(true),
            trigger_bounds: Rc::default(),
            picker: None,
            reading: cx.focus_handle(),
            source_section: cx.focus_handle(),
            last_tab_section: None,
            serif: ["LXGW Neo ZhiSong Plus", "Noto Serif SC", "Georgia"]
                .into_iter()
                .find(|name| fonts::installed(name, fonts)),
            mono: ["JetBrains Mono", "Cascadia Mono", "Consolas"]
                .into_iter()
                .find(|name| fonts::installed(name, fonts)),
        }
    }

    pub(super) fn picker_open(&self) -> bool {
        self.picker.is_some()
    }

    pub fn close_picker(&mut self) {
        self.picker = None;
    }

    pub fn clear_tab_section(&mut self) {
        self.last_tab_section = None;
    }

    pub fn dismiss_picker(&mut self, window: &mut Window, cx: &mut Context<AppShell>) {
        self.close_picker();
        window.focus(&self.font_trigger, cx);
        cx.notify();
    }

    pub fn handle_key(
        &mut self,
        stroke: &gpui::Keystroke,
        window: &mut Window,
        cx: &mut Context<AppShell>,
    ) -> Option<fonts::FontChoice> {
        let key = stroke.key.as_str();
        let shift = stroke.modifiers.shift;
        if let Some(picker) = &mut self.picker {
            if stroke.modifiers.alt
                || (stroke.modifiers.control
                    && key != "backspace"
                    && !key.eq_ignore_ascii_case("f"))
            {
                return None;
            }
            match key {
                k if !picker.search_focused(window)
                    && ((stroke.modifiers.control && k.eq_ignore_ascii_case("f"))
                        || (!stroke.modifiers.control && k == "/")) =>
                {
                    picker.focus_search(window, cx);
                }
                "escape" if picker.is_empty() || !picker.search_focused(window) => {
                    self.dismiss_picker(window, cx);
                }
                "escape" | "backspace" if picker.search_focused(window) => {
                    picker.erase(key == "escape", window);
                    picker.reset_caret(cx);
                }
                "tab" | "up" | "down" => {
                    picker.move_focus(key == "up" || (key == "tab" && shift));
                }
                "enter" => {
                    cx.stop_propagation();
                    let chosen = picker.active_family()?;
                    self.dismiss_picker(window, cx);
                    return Some(chosen);
                }
                // Native text commits include spaces and composed characters.
                _ => return None,
            }
            cx.notify();
            cx.stop_propagation();
        } else if key == "tab" {
            if shift {
                window.focus_prev(cx);
            } else {
                window.focus_next(cx);
            }
            let section = if self.appearance.contains_focused(window, cx) {
                Some(0)
            } else if self.reading.contains_focused(window, cx) {
                Some(1)
            } else if self.source_section.contains_focused(window, cx) {
                Some(2)
            } else {
                None
            };
            if let Some(index) = section
                && self.last_tab_section != Some(index)
            {
                self.scroll.scroll_to_item(index);
            }
            self.last_tab_section = section;
        }
        None
    }
}

fn row(label: &'static str, control: impl IntoElement) -> Div {
    div()
        .flex()
        .items_center()
        .min_h(px(40.))
        .gap(px(16.))
        .child(
            div()
                .flex_1()
                .min_w(rems(4. * TEXT_BODY))
                .text_size(rems(TEXT_BODY))
                .child(label),
        )
        .child(control)
}

fn settings(
    shell: &AppShell,
    palette: ThemePalette,
    window: Option<&Window>,
    cx: &Context<AppShell>,
) -> [Div; 3] {
    let state = &shell.settings;
    let config = &shell.config;
    let mode = config.default_reading_mode;
    let section = |first: bool, title: &'static str| {
        column()
            .when(!first, |el| {
                el.mt(px(28.))
                    .pt(px(24.))
                    .border_t_1()
                    .border_color(palette.rule)
            })
            .child(div().mb(px(12.)).child(heading(shell, title)))
    };

    let theme = segments(
        [ThemeMode::Light, ThemeMode::Dark].map(|theme| (theme.label(), theme)),
        config.theme,
        palette,
        cx,
        |shell, theme, cx| shell.change_config(cx, |config| config.theme = theme),
        |theme, _, selected| {
            icon(
                if theme == ThemeMode::Light {
                    SUN_ICON
                } else {
                    MOON_ICON
                },
                if selected { palette.ink } else { palette.muted },
                16.,
            )
        },
    );
    let direction = segmented(
        [
            ("横向", ReadingAxis::Horizontal),
            ("纵向", ReadingAxis::Vertical),
        ],
        mode.axis(),
        palette,
        cx,
        move |shell, axis, cx| {
            shell.change_config(cx, |c| c.default_reading_mode = mode.with_axis(axis));
        },
    );
    let layout = segmented(
        [("分页", false), ("连续", true)],
        mode.is_continuous(),
        palette,
        cx,
        move |shell, continuous, cx| {
            shell.change_config(cx, |c| {
                c.default_reading_mode = mode.with_continuous(continuous);
            });
        },
    );

    [
        section(true, "外观")
            .track_focus(&state.appearance)
            .child(row("主题模式", theme))
            .child(row(
                "界面字号",
                font_size(config.font.base_size_px, state, palette, cx),
            ))
            .child(row("界面字体", fonts::trigger(shell, palette, window, cx))),
        section(false, "默认阅读模式")
            .track_focus(&state.reading)
            .child(row("页面排布", layout))
            .when(mode.is_continuous(), |el| {
                el.child(row("翻页方向", direction))
            }),
        section(false, "漫画源")
            .track_focus(&state.source_section)
            .child(shell.source_settings_page(palette, window, cx)),
    ]
}

pub(super) fn track(palette: ThemePalette) -> Div {
    div()
        .flex()
        .flex_none()
        .items_center()
        .rounded_full()
        .bg(palette.surface)
        .text_size(rems(TEXT_CONTROL))
        .line_height(px(22.))
        .h(px(26.))
        .p(px(2.))
}

pub(super) fn segmented<T: Copy + Eq + 'static>(
    options: [(&'static str, T); 2],
    current: T,
    palette: ThemePalette,
    cx: &Context<AppShell>,
    set: impl Fn(&mut AppShell, T, &mut Context<AppShell>) + Copy + 'static,
) -> Div {
    segments(options, current, palette, cx, set, |_, label, _| label)
}

fn segments<T: Copy + Eq + 'static, E: IntoElement>(
    options: [(&'static str, T); 2],
    current: T,
    palette: ThemePalette,
    cx: &Context<AppShell>,
    set: impl Fn(&mut AppShell, T, &mut Context<AppShell>) + Copy + 'static,
    content: impl Fn(T, &'static str, bool) -> E,
) -> Div {
    track(palette).children(options.map(|(label, value)| {
        let selected = value == current;
        button(
            label,
            label,
            palette,
            true,
            cx.listener(move |shell, _, _, cx| {
                if !selected {
                    set(shell, value, cx);
                }
            }),
        )
        .aria_selected(selected)
        .h_full()
        .px(px(11.))
        .justify_center()
        .text_color(palette.muted)
        .when(selected, |el| {
            el.bg(palette.elevated)
                .shadow(vec![
                    BoxShadow::new(px(0.), px(1.), palette.shadow.into()).blur_radius(px(3.)),
                ])
                .text_color(palette.ink)
                .font_weight(FontWeight::MEDIUM)
        })
        .child(content(value, label, selected))
    }))
}

fn font_size(
    size: f32,
    state: &SettingsState,
    palette: ThemePalette,
    cx: &Context<AppShell>,
) -> Div {
    let step = |label: &'static str, path: &str, delta: f32, enabled: bool| {
        button(
            label,
            label,
            palette,
            enabled,
            cx.listener(move |shell, _, _, cx| {
                shell.change_config(cx, |config| {
                    config.font.base_size_px = (config.font.base_size_px + delta)
                        .clamp(FontConfig::MIN_SIZE_PX, FontConfig::MAX_SIZE_PX);
                });
            }),
        )
        .size(px(22.))
        .justify_center()
        .child(icon(path, palette.ink, 13.))
    };
    track(palette)
        .child(step(
            "减小字号",
            "M5 12h14",
            -1.,
            size > FontConfig::MIN_SIZE_PX,
        ))
        .child(
            mono(state)
                .min_w(px(48.))
                .px(px(4.))
                .text_center()
                .child(format!("{size} px")),
        )
        .child(step(
            "增大字号",
            "M5 12h14M12 5v14",
            1.,
            size < FontConfig::MAX_SIZE_PX,
        ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use koma_core::{AppConfig, InstalledSourceRecord, ReadingMode, SourceId};
    use koma_storage::{AppPaths, ConfigStore, LibraryDb};

    #[test]
    fn headless_single_page_renders_appearance_reading_and_installed_sources() -> anyhow::Result<()>
    {
        let root =
            std::env::temp_dir().join(format!("koma-single-settings-{}", std::process::id()));
        let paths = AppPaths::under_root(&root);
        paths.ensure_all()?;
        let db = LibraryDb::open(paths.library_db(), paths.favorite_images_dir())?;
        db.upsert_installed_source(&InstalledSourceRecord {
            id: SourceId("disabled".into()),
            name: "测试源".into(),
            version: "1".into(),
            script_file: "disabled.js".into(),
            source_url: None,
            enabled: false,
            added_at_unix: 0,
            sort_order: 0,
        })?;
        drop(db);
        gpui_platform::headless().run(move |cx| {
            let store = ConfigStore::new(paths.config_file());
            let shell = cx.new(|cx| AppShell::new(AppConfig::default(), store, &paths, cx));
            cx.spawn(async move |cx| {
                if let Some(startup) = shell.update(cx, |s, _| s.persistence.pending.take()) {
                    startup.await;
                }
                shell.update(cx, |s, cx| {
                    s.history.navigate(crate::router::Route::Settings);
                    assert!(!s.settings.sources.has_panel());
                    for theme in [ThemeMode::Light, ThemeMode::Dark] {
                        s.config.theme = theme;
                        for mode in ReadingMode::ALL {
                            s.config.default_reading_mode = mode;
                            let _ = settings_page(s, ThemePalette::from(theme), px(24.), None, cx);
                        }
                    }
                });
                shell.update(cx, AppShell::close_services).await;
                cx.update(|cx| cx.quit());
            })
            .detach();
        });
        std::fs::remove_dir_all(root)?;
        Ok(())
    }
}
