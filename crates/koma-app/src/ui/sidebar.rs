use gpui::{FontWeight, div, prelude::*, px, rems};

use super::{button, icon};
use crate::{router::Route, theme::ThemePalette, views::AppShell};

pub fn sidebar(
    current: Route,
    collapsed: bool,
    palette: ThemePalette,
    cx: &Context<AppShell>,
) -> impl IntoElement {
    let item = |route: Route| {
        let selected = route == current;
        let color = if selected { palette.ink } else { palette.muted };
        button(
            route.label(),
            route.label(),
            palette,
            true,
            cx.listener(move |shell, _, _, cx| {
                shell.history.navigate(route);
                cx.notify();
            }),
        )
        .aria_selected(selected)
        .h(px(28.))
        .gap(px(9.))
        .text_size(rems(0.86))
        .text_color(color)
        .when(collapsed, Styled::justify_center)
        .when(!collapsed, |el| el.px(px(12.)))
        .when(selected, |el| {
            el.bg(palette.hover).font_weight(FontWeight::MEDIUM)
        })
        .child(icon(route_icon(route), color, 13.))
        .when(!collapsed, |el| el.child(route.label()))
    };

    div()
        .flex()
        .flex_col()
        .flex_none()
        .w(px(if collapsed { 48. } else { 168. }))
        .my(px(20.))
        .border_r_1()
        .border_color(palette.rule)
        .px(px(if collapsed { 9. } else { 14. }))
        .pt(px(16.))
        .pb(px(4.))
        .gap(px(4.))
        .when(!collapsed, |rail| {
            rail.child(
                div()
                    .pl(px(12.))
                    .mb(px(8.))
                    .text_size(rems(0.72))
                    .text_color(palette.subtle)
                    .child("目录"),
            )
        })
        .children(
            [
                Route::Library,
                Route::FavoriteImages,
                Route::Explore,
                Route::Downloads,
            ]
            .map(item),
        )
        .child(div().flex_1())
        .child(item(Route::Settings))
}

fn route_icon(route: Route) -> &'static str {
    match route {
        Route::Library => "M3 4h4v16H3z M10 4h3v16h-3z M16 5l4 15 M3 8h4 M10 16h3",
        Route::FavoriteImages => {
            "M5 3h14q2 0 2 2v14q0 2-2 2H5q-2 0-2-2V5q0-2 2-2z M3 17l5-5 4 4 4-5 5 6 M11 8a1.5 1.5 0 1 1-3 0 1.5 1.5 0 1 1 3 0"
        }
        Route::Explore => "M21.5 12a9.5 9.5 0 1 1-19 0 9.5 9.5 0 1 1 19 0 M16.5 7.5l-3 6-6 3 3-6z",
        Route::Downloads => "M12 3v12 M7 10l5 5 5-5 M4 15v4q0 1 1 1h14q1 0 1-1v-4",
        Route::Settings => {
            "M3 7h4m4 0h10 M3 17h10m4 0h4 M11 7a2 2 0 1 1-4 0 2 2 0 1 1 4 0 M17 17a2 2 0 1 1-4 0 2 2 0 1 1 4 0"
        }
    }
}
