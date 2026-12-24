use gpui::{
    CursorStyle, FontWeight, MouseButton, MouseDownEvent, MouseMoveEvent, MouseUpEvent, Pixels,
    canvas, div, prelude::*, px, rems,
};
use koma_core::AppConfig;

use super::{button, icon};
use crate::{
    router::Route,
    theme::{TEXT_BODY, ThemePalette},
    views::AppShell,
};

pub struct SidebarDrag {
    offset: Pixels,
    width: f32,
}

impl SidebarDrag {
    fn new(width: f32, x: Pixels) -> Self {
        Self {
            offset: x - px(width),
            width,
        }
    }

    pub fn width(&self) -> f32 {
        self.width
    }

    fn width_at(&self, x: Pixels) -> f32 {
        f32::from(x - self.offset).clamp(
            AppConfig::MIN_SIDEBAR_WIDTH_PX,
            AppConfig::MAX_SIDEBAR_WIDTH_PX,
        )
    }
}

pub fn divider(
    width: f32,
    dragging: bool,
    palette: ThemePalette,
    cx: &Context<AppShell>,
) -> impl IntoElement {
    let moved = cx.listener(|shell, event: &MouseMoveEvent, _, cx| {
        if let Some(drag) = &mut shell.sidebar_drag {
            drag.width = drag.width_at(event.position.x);
            cx.notify();
        }
    });
    let released = cx.listener(|shell, event: &MouseUpEvent, _, cx| {
        if event.button == MouseButton::Left
            && let Some(drag) = shell.sidebar_drag.take()
        {
            let width = drag.width_at(event.position.x);
            shell.change_config(cx, |config| config.sidebar_width_px = width);
        }
    });
    div()
        .absolute()
        .left(px(width - 4.))
        .top(px(20.))
        .bottom(px(20.))
        .w(px(8.))
        .flex()
        .justify_center()
        .group("sidebar-divider")
        .occlude()
        .cursor(CursorStyle::ResizeLeftRight)
        .on_mouse_down(
            MouseButton::Left,
            cx.listener(move |shell, event: &MouseDownEvent, _, cx| {
                shell.sidebar_drag = Some(SidebarDrag::new(width, event.position.x));
                cx.stop_propagation();
                cx.notify();
            }),
        )
        .child(
            div()
                .w(px(1.))
                .bg(if dragging {
                    palette.rule_strong
                } else {
                    palette.rule
                })
                .group_hover("sidebar-divider", |style| style.bg(palette.rule_strong)),
        )
        // Keep receiving moves and the final release outside the narrow hit zone.
        .child(
            canvas(
                |_, _, _| (),
                move |_, (), window, _| {
                    if dragging {
                        window.set_window_cursor_style(CursorStyle::ResizeLeftRight);
                    }
                    window.on_mouse_event(move |event: &MouseMoveEvent, phase, window, cx| {
                        if phase.capture() && event.dragging() {
                            moved(event, window, cx);
                        }
                    });
                    window.on_mouse_event(move |event: &MouseUpEvent, phase, window, cx| {
                        if phase.capture() {
                            released(event, window, cx);
                        }
                    });
                },
            )
            .absolute(),
        )
}

pub fn sidebar(
    current: &Route,
    collapsed: bool,
    width: f32,
    palette: ThemePalette,
    cx: &Context<AppShell>,
) -> impl IntoElement {
    let item = |route: Route| {
        let selected = &route == current.active_sidebar_route();
        let color = if selected { palette.ink } else { palette.muted };
        let target = route.clone();
        button(
            route.label(),
            route.label(),
            palette,
            true,
            cx.listener(move |shell, _, window, cx| {
                shell.navigate(target.clone(), window, cx);
            }),
        )
        .aria_selected(selected)
        .h(px(if collapsed { 36. } else { 30. }))
        .gap(px(9.))
        .text_size(rems(TEXT_BODY))
        .text_color(color)
        .when(collapsed, Styled::justify_center)
        .when(!collapsed, |el| el.px(px(12.)))
        .when(selected, |el| {
            el.bg(palette.hover).font_weight(FontWeight::MEDIUM)
        })
        .child(icon(
            route_icon(&route),
            color,
            if collapsed { 18. } else { 15. },
        ))
        .when(!collapsed, |el| {
            el.child(div().min_w_0().truncate().child(route.label()))
        })
    };

    div()
        .flex()
        .flex_col()
        .flex_none()
        .w(px(if collapsed { 56. } else { width }))
        .my(px(20.))
        .when(collapsed, |el| el.border_r_1().border_color(palette.rule))
        .px(px(if collapsed { 10. } else { 14. }))
        .pt(px(16.))
        .pb(px(4.))
        .gap(px(if collapsed { 6. } else { 4. }))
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

fn route_icon(route: &Route) -> &'static str {
    match route {
        Route::Library | Route::ComicDetail(_) | Route::Reader { .. } => {
            "M3 4h4v16H3z M10 4h3v16h-3z M16 5l4 15 M3 8h4 M10 16h3"
        }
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn drag_preserves_grab_offset_and_clamps_both_edges() {
        let drag = SidebarDrag::new(168., px(171.));
        for (x, expected) in [(20., 136.), (171., 168.), (245.5, 242.5), (540., 320.)] {
            assert!((drag.width_at(px(x)) - expected).abs() < f32::EPSILON);
        }
    }
}
