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
            cx,
            move |shell, cx| {
                shell.history.navigate(route);
                cx.notify();
            },
        )
        .aria_selected(selected)
        .h(px(42.))
        .gap(px(12.))
        .when(collapsed, Styled::justify_center)
        .when(!collapsed, |el| el.px(px(13.)))
        .when(selected, |el| {
            el.bg(palette.active).font_weight(FontWeight::SEMIBOLD)
        })
        .child(icon(route_icon(route), color, 19.))
        .when(!collapsed, |el| el.child(route.label()))
    };

    div()
        .flex()
        .flex_col()
        .flex_none()
        .w(px(if collapsed { 66. } else { 218. }))
        .h_full()
        .px(px(11.))
        .pb(px(14.))
        .border_r_1()
        .border_color(palette.border)
        .bg(palette.sidebar)
        .child(
            div()
                .flex()
                .items_center()
                .flex_none()
                .h(px(64.))
                .gap(px(10.))
                .when(collapsed, Styled::justify_center)
                .when(!collapsed, |el| el.px(px(12.)))
                .child(icon(
                    "M3 3h18v18H3z M3 14h10 M13 3v18 M13 10h8",
                    palette.ink,
                    21.,
                ))
                .when(!collapsed, |el| {
                    el.text_size(rems(1.25))
                        .font_weight(FontWeight::BOLD)
                        .child("Koma")
                }),
        )
        .child(
            div().flex().flex_col().gap(px(3.)).mt(px(10.)).children(
                [
                    Route::Library,
                    Route::FavoriteImages,
                    Route::Explore,
                    Route::Downloads,
                ]
                .map(item),
            ),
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
