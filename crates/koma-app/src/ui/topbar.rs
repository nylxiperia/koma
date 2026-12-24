use gpui::{FontWeight, div, prelude::*, px, rems};
use koma_core::{AppConfig, ThemeMode};

use super::{button, icon};
use crate::{router::NavigationHistory, theme::ThemePalette, views::AppShell};

pub fn topbar(
    history: &NavigationHistory,
    config: &AppConfig,
    palette: ThemePalette,
    cx: &Context<AppShell>,
) -> impl IntoElement {
    let sidebar_label = if config.sidebar_collapsed {
        "展开侧栏"
    } else {
        "收起侧栏"
    };
    let (theme_label, theme_icon) = match config.theme {
        ThemeMode::Light => (
            "切换到纯黑",
            "M20.5 14a9 9 0 0 1-10.5-11A9 9 0 1 0 20.5 14z",
        ),
        ThemeMode::Dark => (
            "切换到纯白",
            "M17 12a5 5 0 1 1-10 0 5 5 0 1 1 10 0 M12 2v2m0 16v2M2 12h2m16 0h2M5 5l1.5 1.5m11 11L19 19M5 19l1.5-1.5m11-11L19 5",
        ),
    };
    div()
        .flex()
        .flex_none()
        .items_center()
        .h(px(64.))
        .px(px(20.))
        .gap(px(2.))
        .border_b_1()
        .border_color(palette.border)
        .child(
            button("sidebar", sidebar_label, palette, true, cx, |shell, cx| {
                shell.change_config(cx, |c| c.sidebar_collapsed = !c.sidebar_collapsed);
            })
            .size(px(34.))
            .justify_center()
            .mr(px(8.))
            .child(icon(
                "M4 4h16q1 0 1 1v14q0 1-1 1H4q-1 0-1-1V5q0-1 1-1z M9 4v16",
                palette.muted,
                19.,
            )),
        )
        .child(
            button(
                "back",
                "后退",
                palette,
                history.can_go_back(),
                cx,
                |shell, cx| {
                    shell.history.back();
                    cx.notify();
                },
            )
            .size(px(34.))
            .justify_center()
            .child(icon("M15 5l-7 7 7 7", palette.ink, 18.)),
        )
        .child(
            button(
                "forward",
                "前进",
                palette,
                history.can_go_forward(),
                cx,
                |shell, cx| {
                    shell.history.forward();
                    cx.notify();
                },
            )
            .size(px(34.))
            .justify_center()
            .child(icon("M9 5l7 7-7 7", palette.ink, 18.)),
        )
        .child(
            div()
                .ml(px(12.))
                .flex_1()
                .text_size(rems(1.15))
                .font_weight(FontWeight::SEMIBOLD)
                .child(history.current().label()),
        )
        .child(
            button("theme", theme_label, palette, true, cx, |shell, cx| {
                shell.change_config(cx, |c| c.theme = c.theme.toggled());
            })
            .size(px(34.))
            .justify_center()
            .child(icon(theme_icon, palette.ink, 19.)),
        )
}
