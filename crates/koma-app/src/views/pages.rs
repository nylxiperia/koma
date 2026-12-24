mod fonts;

use gpui::{
    AnyElement, App, Div, FocusHandle, FontWeight, KeyDownEvent, ScrollHandle, Window, div,
    prelude::*, px, rems,
};
use koma_core::{AppConfig, FontConfig, ReadingAxis, ThemeMode};

use super::AppShell;
use crate::{
    router::Route,
    theme::ThemePalette,
    ui::{button, icon},
};

pub(super) fn page(shell: &AppShell, palette: ThemePalette, cx: &Context<AppShell>) -> AnyElement {
    let (title, detail, art) = match shell.history.current() {
        Route::Library => (
            "书架还是空的",
            "添加的漫画会显示在这里。",
            "M12 6Q8 3 2 5v14q6-2 10 1 4-3 10-1V5Q16 3 12 6v14 M16 5v6l1.5-1 1.5 1V4.5",
        ),
        Route::FavoriteImages => (
            "还没有收藏图片",
            "阅读时收藏的画页会保存在这里。",
            "M12 21C9 18 2 13 2 8a5.5 5.5 0 0 1 10-3 5.5 5.5 0 0 1 10 3c0 5-7 10-10 13z",
        ),
        Route::Explore => (
            "暂无可探索的内容",
            "图源中的漫画会显示在这里。",
            "M21 11a9 9 0 1 1-18 0 9 9 0 1 1 18 0 M16 7l-2.5 5.5L8 15l2.5-5.5z",
        ),
        Route::Downloads => (
            "暂无下载任务",
            "下载进度会显示在这里。",
            "M12 3v11 M8 10l4 4 4-4 M7 6H5L2 15v5h20v-5l-3-9h-2 M2 15h5l2 2h6l2-2h5",
        ),
        Route::Settings => return settings(shell, palette, cx).into_any_element(),
    };
    div()
        .flex_1()
        .flex()
        .flex_col()
        .items_center()
        .justify_center()
        .pb(px(44.))
        .child(icon(art, palette.subtle, 32.))
        .child(
            div()
                .mt(px(14.))
                .text_size(rems(1.25))
                .font_weight(FontWeight::SEMIBOLD)
                .child(title),
        )
        .child(div().mt(px(6.)).text_color(palette.muted).child(detail))
        .into_any_element()
}

pub(super) struct SettingsState {
    scroll: ScrollHandle,
    appearance: FocusHandle,
    font_trigger: FocusHandle,
    picker: Option<fonts::FontPicker>,
    reading: FocusHandle,
}

impl SettingsState {
    pub fn new(cx: &App) -> Self {
        Self {
            scroll: ScrollHandle::new(),
            appearance: cx.focus_handle(),
            font_trigger: cx.focus_handle().tab_stop(true),
            picker: None,
            reading: cx.focus_handle(),
        }
    }

    pub fn close_picker(&mut self) {
        self.picker = None;
    }

    // These are direct children of the scroll viewport. Only follow focus
    // on keyboard navigation so manual scrolling can move away from it.
    pub fn reveal_focus(&self, window: &Window, cx: &App) {
        if self.appearance.contains_focused(window, cx) {
            self.scroll.scroll_to_item(0);
        } else if self.font_trigger.is_focused(window)
            || self
                .picker
                .as_ref()
                .is_some_and(|picker| picker.reveal_focus(window))
        {
            self.scroll.scroll_to_item(1);
        } else if self.reading.contains_focused(window, cx) {
            self.scroll.scroll_to_item(2);
        }
    }
}

fn settings(shell: &AppShell, palette: ThemePalette, cx: &Context<AppShell>) -> impl IntoElement {
    let state = &shell.settings;
    let config = &shell.config;
    let mode = config.default_reading_mode;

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

    let column = || div().flex().flex_col().flex_none().w_full().max_w(px(680.));
    let heading = |title: &'static str| {
        div()
            .text_size(rems(1.55))
            .font_weight(FontWeight::SEMIBOLD)
            .mb(px(12.))
            .child(title)
    };
    let row = |group: &'static str, label: &'static str, control: AnyElement| {
        div()
            .flex()
            .items_center()
            .min_h(px(50.))
            .child(
                div()
                    .flex_none()
                    .w(px(110.))
                    .text_size(rems(0.85))
                    .text_color(palette.subtle)
                    .child(group),
            )
            .child(div().flex_1().min_w(rems(4.)).mr(px(12.)).child(label))
            .child(control)
    };

    div()
        .id("settings")
        .flex_1()
        .min_h_0()
        .overflow_y_scroll()
        .track_scroll(&state.scroll)
        .flex()
        .flex_col()
        .items_center()
        .px(px(28.))
        .pt(px(32.))
        .pb(px(40.))
        .child(
            column()
                .track_focus(&state.appearance)
                .child(heading("外观"))
                .child(row("显示", "主题模式", theme.into_any_element()))
                .child(row(
                    "排版",
                    "界面字号",
                    font_size(config.font.base_size_px, palette, cx).into_any_element(),
                )),
        )
        .child(
            column()
                .on_key_down(cx.listener(|shell, event: &KeyDownEvent, window, cx| {
                    if event.keystroke.key == "escape" && shell.settings.picker.is_some() {
                        shell.settings.close_picker();
                        window.focus(&shell.settings.font_trigger, cx);
                        cx.notify();
                    }
                }))
                .child(row(
                    "",
                    "界面字体",
                    fonts::trigger(shell, palette, cx).into_any_element(),
                ))
                .when_some(state.picker.as_ref(), |el, picker| {
                    el.child(picker.panel(palette, cx))
                }),
        )
        .child(
            column()
                .track_focus(&state.reading)
                .mt(px(32.))
                .child(heading("阅读"))
                .child(row("翻页", "翻页方向", direction.into_any_element()))
                .child(row("", "页面排布", layout.into_any_element()))
                .child(
                    div()
                        .mt(px(4.))
                        .text_right()
                        .text_size(rems(0.85))
                        .text_color(palette.muted)
                        .child(format!("当前：{}", mode.label())),
                ),
        )
        .child(
            column().mt(px(32.)).child(heading("数据")).child(row(
                "文件",
                "配置文件",
                div()
                    .min_w_0()
                    .text_right()
                    .text_size(rems(0.85))
                    .text_color(palette.muted)
                    .child(shell.store.path().display().to_string())
                    .into_any_element(),
            )),
        )
}

fn track(palette: ThemePalette) -> Div {
    div()
        .flex()
        .flex_none()
        .items_center()
        .rounded_full()
        .bg(palette.surface_subtle)
        .text_size(rems(0.93))
        .p(px(3.))
}

fn segmented<T: Copy + Eq + 'static>(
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
        .min_w(px(58.))
        .min_h(px(28.))
        .px(px(12.))
        .justify_center()
        .text_color(palette.muted)
        .when(selected, |el| {
            el.bg(palette.surface_elevated)
                .border_1()
                .border_color(palette.border)
                .text_color(palette.ink)
                .font_weight(FontWeight::MEDIUM)
        })
        .child(label)
    }))
}

fn font_size(size: f32, palette: ThemePalette, cx: &Context<AppShell>) -> Div {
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
        .size(px(28.))
        .justify_center()
        .child(icon(path, palette.ink, 15.5))
    };
    track(palette)
        .child(step(
            "减小字号",
            "M5 12h14",
            -1.,
            size > FontConfig::MIN_SIZE_PX,
        ))
        .child(
            div()
                .min_w(px(60.))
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
