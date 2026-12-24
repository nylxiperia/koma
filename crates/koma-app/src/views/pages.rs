use std::path::Path;

use gpui::{AnyElement, Div, FontWeight, div, prelude::*, px, rems};
use koma_core::{AppConfig, FontConfig, ReadingMode, ThemeMode};

use super::AppShell;
use crate::{
    router::Route,
    theme::ThemePalette,
    ui::{button, icon},
};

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

pub(super) fn page(
    route: Route,
    config: &AppConfig,
    installed_fonts: &[String],
    path: &Path,
    palette: ThemePalette,
    cx: &Context<AppShell>,
) -> AnyElement {
    let (title, detail, art) = match route {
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
        Route::Settings => {
            return settings(config, installed_fonts, path, palette, cx).into_any_element();
        }
    };
    div()
        .flex_1()
        .flex()
        .flex_col()
        .items_center()
        .justify_center()
        .pb(px(64.))
        .child(icon(art, palette.muted, 36.))
        .child(
            div()
                .mt(px(18.))
                .text_size(rems(1.25))
                .font_weight(FontWeight::SEMIBOLD)
                .child(title),
        )
        .child(div().mt(px(6.)).text_color(palette.muted).child(detail))
        .into_any_element()
}

fn settings(
    config: &AppConfig,
    installed_fonts: &[String],
    path: &Path,
    palette: ThemePalette,
    cx: &Context<AppShell>,
) -> impl IntoElement {
    let themes = [ThemeMode::Light, ThemeMode::Dark].map(|theme| {
        choice(
            theme.label(),
            theme == config.theme,
            palette,
            cx,
            move |c| c.theme = theme,
        )
    });
    let modes = ReadingMode::ALL.map(|mode| {
        choice(
            mode.label(),
            mode == config.default_reading_mode,
            palette,
            cx,
            move |c| {
                c.default_reading_mode = mode;
            },
        )
    });

    let row = |label: &'static str, controls: Div| {
        div()
            .flex()
            .items_start()
            .gap(px(16.))
            .py(px(18.))
            .border_b_1()
            .border_color(palette.border)
            .child(
                div()
                    .w(rems(7.))
                    .flex_none()
                    .py(px(6.))
                    .font_weight(FontWeight::MEDIUM)
                    .child(label),
            )
            .child(controls.flex_1().min_w_0())
    };
    let options = || div().flex().flex_wrap().gap(px(6.));
    div()
        .id("settings")
        .flex_1()
        .min_h_0()
        .overflow_y_scroll()
        .flex()
        .flex_col()
        .items_center()
        .px(px(32.))
        .py(px(18.))
        .child(
            div()
                .flex_none()
                .w_full()
                .max_w(px(720.))
                .child(row("主题", options().children(themes)))
                .child(row("默认阅读模式", options().children(modes)))
                .child(row(
                    "界面字号",
                    font_size(config.font.base_size_px, palette, cx),
                ))
                .child(row(
                    "界面字体",
                    font_list(
                        config.font.ui_family.as_deref(),
                        installed_fonts,
                        palette,
                        cx,
                    ),
                ))
                .child(
                    div()
                        .mt(px(24.))
                        .text_color(palette.muted)
                        .child("配置文件"),
                )
                .child(
                    div()
                        .mt(px(6.))
                        .pb(px(24.))
                        .child(path.display().to_string()),
                ),
        )
}

fn choice(
    label: &'static str,
    selected: bool,
    palette: ThemePalette,
    cx: &Context<AppShell>,
    change: impl Fn(&mut AppConfig) + 'static,
) -> impl IntoElement {
    button(label, label, palette, true, cx, move |shell, cx| {
        shell.change_config(cx, &change);
    })
    .aria_selected(selected)
    .px(px(13.))
    .py(px(5.))
    .border_1()
    .border_color(palette.border)
    .when(selected, |el| {
        el.bg(palette.active).border_color(palette.muted)
    })
    .child(label)
}

fn font_size(size: f32, palette: ThemePalette, cx: &Context<AppShell>) -> Div {
    let step = |label: &'static str, glyph: &'static str, delta: f32, enabled: bool| {
        button(label, label, palette, enabled, cx, move |shell, cx| {
            shell.change_config(cx, |c| {
                c.font.base_size_px = (c.font.base_size_px + delta)
                    .clamp(FontConfig::MIN_SIZE_PX, FontConfig::MAX_SIZE_PX);
            });
        })
        .size(px(34.))
        .justify_center()
        .border_1()
        .border_color(palette.border)
        .text_size(rems(1.2))
        .child(glyph)
    };
    div()
        .flex()
        .items_center()
        .child(step("减小字号", "−", -1., size > FontConfig::MIN_SIZE_PX))
        .child(div().w(rems(5.)).text_center().child(format!("{size} px")))
        .child(step("增大字号", "+", 1., size < FontConfig::MAX_SIZE_PX))
}

fn font_list(
    current: Option<&str>,
    installed_fonts: &[String],
    palette: ThemePalette,
    cx: &Context<AppShell>,
) -> Div {
    let is_installed = |name: &str| installed_fonts.binary_search_by(|f| f.as_str().cmp(name)).is_ok();
    let available_presets: Vec<&str> = PREFERRED_FAMILIES
        .into_iter()
        .filter(|name| is_installed(name))
        .collect();
    let custom = current.filter(|name| !available_presets.contains(name));
    let families = std::iter::once(None)
        .chain(available_presets.into_iter().map(Some))
        .chain(custom.map(Some));

    div()
        .flex()
        .flex_col()
        .gap(px(2.))
        .children(families.enumerate().map(|(index, family)| {
            let selected = family == current;
            let unavailable = family.is_some_and(|name| !is_installed(name));
            let label = match family {
                None => "系统默认".to_owned(),
                Some(name) if unavailable => format!("{name}（未安装）"),
                Some(name) => name.to_owned(),
            };
            let value = family.map(str::to_owned);
            button(
                ("font", index),
                label.clone(),
                palette,
                true,
                cx,
                move |shell, cx| {
                    shell.change_config(cx, |c| c.font.ui_family.clone_from(&value));
                },
            )
            .aria_selected(selected)
            .py(px(6.))
            .px(px(12.))
            .gap(px(10.))
            .child(div().flex_1().min_w_0().child(label))
            .when(selected, |el| {
                el.bg(palette.active)
                    .child(icon("M4 12l5 5L20 6", palette.ink, 16.))
            })
        }))
}
