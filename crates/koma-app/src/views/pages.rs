mod fonts;

use std::{cell::Cell, rc::Rc};

use gpui::{
    App, Bounds, BoxShadow, Div, FocusHandle, FontWeight, Pixels, ScrollHandle, Window, div,
    prelude::*, px, rems,
};
use koma_core::{AppConfig, FontConfig, ReadingAxis, ThemeMode};

use super::AppShell;
use crate::{
    router::Route,
    theme::{TEXT_BODY, TEXT_CONTROL, TEXT_HEADING, ThemePalette},
    ui::{button, icon, stroke_icon},
};

fn column() -> Div {
    div().flex().flex_col().flex_none().w_full().max_w(px(600.))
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
    let route = shell.history.current();
    // Increase the margin from 24 px at minimum width to 56 px at 936 px.
    let margin = (px(24.) + (window.viewport_size().width - px(680.)) / 8.).clamp(px(24.), px(56.));
    let viewport = div()
        .id(if route == &Route::Settings {
            "settings"
        } else {
            "plate"
        })
        .flex_1()
        .min_h_0()
        .overflow_y_scroll()
        .flex()
        .flex_col()
        .items_center()
        .px(margin)
        .pt(px(36.))
        .pb(px(56.));
    let (note, art) = match route {
        Route::Library | Route::FavoriteImages | Route::ComicDetail(_) | Route::Reader { .. } => {
            return viewport;
        }
        Route::Explore => (
            "图源中的漫画会显示在这里。",
            "M21 12a9 9 0 1 1-18 0 9 9 0 1 1 18 0 M16 8l-2.5 5.5L8 16l2.5-5.5z",
        ),
        Route::Downloads => (
            "暂无下载任务。",
            "M12 3v11 M8 10l4 4 4-4 M7 6H5L2 15v5h20v-5l-3-9h-2 M2 15h5l2 2h6l2-2h5",
        ),
        Route::Settings => {
            return viewport
                .track_scroll(&shell.settings.scroll)
                .on_scroll(cx.listener(|shell, _, window, cx| {
                    if shell.settings.picker.is_some() {
                        shell.settings.dismiss_picker(window, cx);
                    }
                }))
                .children(settings(shell, palette, cx));
        }
    };
    viewport.child(
        column()
            .flex_grow(1.)
            .items_center()
            .justify_center()
            .gap(px(14.))
            .pb(px(36.))
            .child(
                div()
                    .flex()
                    .items_center()
                    .justify_center()
                    .size(px(56.))
                    .rounded(px(18.))
                    .bg(palette.surface)
                    .child(stroke_icon(art, palette.muted, 24., 1.2)),
            )
            .child(
                div()
                    .text_size(rems(TEXT_BODY))
                    .text_color(palette.muted)
                    .child(note),
            ),
    )
}

pub(super) struct SettingsState {
    scroll: ScrollHandle,
    appearance: FocusHandle,
    font_trigger: FocusHandle,
    trigger_bounds: Rc<Cell<Bounds<Pixels>>>,
    picker: Option<fonts::FontPicker>,
    reading: FocusHandle,
    serif: Option<&'static str>,
    mono: Option<&'static str>,
}

impl SettingsState {
    pub fn new(cx: &App, fonts: &[String]) -> Self {
        Self {
            scroll: ScrollHandle::new(),
            appearance: cx.focus_handle(),
            font_trigger: cx.focus_handle().tab_stop(true),
            trigger_bounds: Rc::default(),
            picker: None,
            reading: cx.focus_handle(),
            serif: ["LXGW Neo ZhiSong Plus", "Noto Serif SC", "Georgia"]
                .into_iter()
                .find(|name| fonts::installed(name, fonts)),
            mono: ["JetBrains Mono", "Cascadia Mono", "Consolas"]
                .into_iter()
                .find(|name| fonts::installed(name, fonts)),
        }
    }

    pub fn close_picker(&mut self) {
        self.picker = None;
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
            if stroke.modifiers.alt || (stroke.modifiers.control && key != "backspace") {
                return None;
            }
            match key {
                "escape" if picker.is_empty() => self.dismiss_picker(window, cx),
                "escape" | "backspace" => picker.erase(key == "escape", window),
                "tab" | "up" | "down" => {
                    picker.move_focus(key == "up" || (key == "tab" && shift), window, cx);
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
            // The two settings sections are direct children of the viewport.
            if self.appearance.contains_focused(window, cx) {
                self.scroll.scroll_to_item(0);
            } else if self.reading.contains_focused(window, cx) {
                self.scroll.scroll_to_item(1);
            }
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

fn settings(shell: &AppShell, palette: ThemePalette, cx: &Context<AppShell>) -> [Div; 2] {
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

    let theme = segmented(
        [ThemeMode::Light, ThemeMode::Dark].map(|theme| (theme.label(), theme)),
        config.theme,
        palette,
        cx,
        |config, theme| config.theme = theme,
    );
    let direction = segmented(
        [
            ("横向", ReadingAxis::Horizontal),
            ("纵向", ReadingAxis::Vertical),
        ],
        mode.axis(),
        palette,
        cx,
        |config, axis| config.default_reading_mode = config.default_reading_mode.with_axis(axis),
    );
    let layout = segmented(
        [("分页", false), ("连续", true)],
        mode.is_continuous(),
        palette,
        cx,
        |config, continuous| {
            config.default_reading_mode = config.default_reading_mode.with_continuous(continuous);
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
            .child(row("界面字体", fonts::trigger(shell, palette, cx))),
        section(false, "阅读")
            .track_focus(&state.reading)
            .pb(px(20.))
            .border_b_1()
            .border_color(palette.rule)
            .child(row("翻页方向", direction))
            .child(row("页面排布", layout))
            .child(
                div()
                    .mt(px(4.))
                    .text_right()
                    .text_size(rems(TEXT_CONTROL))
                    .text_color(palette.muted)
                    .child(format!("当前组合：{}", mode.label())),
            ),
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
    set: fn(&mut AppConfig, T),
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
                    shell.change_config(cx, |config| set(config, value));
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
        .child(label)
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
