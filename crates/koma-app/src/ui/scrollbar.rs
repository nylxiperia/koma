use std::rc::Rc;

use gpui::{
    Along, App, Axis, Bounds, HitboxBehavior, MouseButton, MouseDownEvent, MouseMoveEvent,
    MouseUpEvent, Pixels, Point, ScrollHandle, UniformListScrollHandle, Window, canvas, fill,
    prelude::*, px,
};

use crate::theme::ThemePalette;

const RAIL_WIDTH: Pixels = px(10.);

#[derive(Clone, Copy)]
struct Thumb {
    start: Pixels,
    length: Pixels,
    travel: Pixels,
    max: Pixels,
}

impl Thumb {
    fn new(track: Pixels, max: Pixels, offset: Pixels) -> Option<Self> {
        if max <= px(0.5) || track <= px(0.) {
            return None;
        }
        // Leave some travel even when a pane is shorter than the minimum thumb.
        let min_length = px(28.).min((track - px(1.)).max(px(0.)));
        let length = (track * (track / (track + max))).max(min_length);
        let travel = track - length;
        Some(Self {
            start: travel * (-offset / max).clamp(0., 1.),
            length,
            travel,
            max,
        })
    }

    fn grab(self, pointer: Pixels) -> Pixels {
        let within = pointer - self.start;
        if (px(0.)..=self.length).contains(&within) {
            within
        } else {
            self.length / 2.
        }
    }

    fn offset(self, pointer: Pixels, grab: Pixels) -> Pixels {
        -self.max * ((pointer - grab) / self.travel).clamp(0., 1.)
    }
}

/// Add as a sibling after the tracked viewport so the rail stays out of scroll layout.
pub fn scrollbar(
    id: &'static str,
    handle: &ScrollHandle,
    palette: ThemePalette,
) -> impl IntoElement + use<> {
    let scroll = handle.clone();
    scrollbar_on_axis(
        id,
        handle,
        Axis::Vertical,
        px(0.),
        palette,
        move |offset, _, _| {
            scroll.set_offset(*offset);
        },
    )
}

pub fn uniform_scrollbar(
    id: &'static str,
    handle: &UniformListScrollHandle,
    palette: ThemePalette,
) -> impl IntoElement + use<> {
    scrollbar(id, &handle.0.borrow().base_handle, palette)
}

fn inset_track(mut bounds: Bounds<Pixels>, axis: Axis, leading: Pixels) -> Bounds<Pixels> {
    let inset = leading.max(px(0.)).min(bounds.size.along(axis));
    bounds.origin = bounds.origin.apply_along(axis, |x| x + inset);
    bounds.size = bounds.size.apply_along(axis, |length| length - inset);
    bounds
}

/// Custom setters can also update logical positions such as the reader's current page.
pub fn scrollbar_on_axis<F>(
    id: &'static str,
    handle: &ScrollHandle,
    axis: Axis,
    leading: Pixels,
    palette: ThemePalette,
    set_offset: F,
) -> impl IntoElement + use<F>
where
    F: Fn(&Point<Pixels>, &mut Window, &mut App) + 'static,
{
    let handle = handle.clone();
    canvas(
        move |_, window, cx| {
            // Prepaint follows GPUI's clamping and any deferred uniform-list jump.
            let bounds = inset_track(handle.bounds(), axis, leading);
            let thumb = Thumb::new(
                bounds.size.along(axis),
                handle.max_offset().along(axis),
                handle.offset().along(axis),
            )?;
            let cross = axis.invert();
            let rail = Bounds::new(
                bounds
                    .origin
                    .apply_along(cross, |x| x + bounds.size.along(cross) - RAIL_WIDTH),
                bounds.size.apply_along(cross, |_| RAIL_WIDTH),
            );
            let hit = window.insert_hitbox(rail, HitboxBehavior::BlockMouseExceptScroll);
            // The grab offset lives only while this rail is mounted. Notifying the
            // keyed state also redraws the owning view, including virtualized rows.
            let drag = window.use_keyed_state(id, cx, |_, _| None::<Pixels>);
            Some((handle, thumb, hit, drag))
        },
        move |_, state, window, cx| {
            let Some((handle, thumb, hit, drag)) = state else {
                return;
            };
            let hovered = hit.is_hovered(window);
            let (width, color) = if drag.read(cx).is_some() {
                (px(6.), palette.accent)
            } else if hovered {
                (px(6.), palette.muted)
            } else {
                (px(4.), palette.rule_strong)
            };
            let cross = axis.invert();
            let rect = Bounds::new(
                hit.origin
                    .apply_along(axis, |x| x + thumb.start)
                    .apply_along(cross, |x| x + (RAIL_WIDTH - width) / 2.),
                hit.size
                    .apply_along(axis, |_| thumb.length)
                    .apply_along(cross, |_| width),
            );
            window.paint_quad(fill(rect, color).corner_radii(width / 2.));

            let origin = hit.origin.along(axis);
            let hit = hit.id;
            let drag_id = drag.entity_id();
            let scroll = Rc::new(move |pointer, grab, window: &mut Window, cx: &mut App| {
                let offset = handle
                    .offset()
                    .apply_along(axis, |_| thumb.offset(pointer, grab));
                if offset != handle.offset() {
                    set_offset(&offset, window, cx);
                    cx.notify(drag_id);
                }
            });
            let pressed = drag.clone();
            let jump = scroll.clone();
            window.on_mouse_event(move |event: &MouseDownEvent, phase, window, cx| {
                // A fresh press also clears a drag whose release was lost outside the window.
                if phase.capture()
                    && event.button == MouseButton::Left
                    && pressed.read(cx).is_some()
                {
                    pressed.write(cx, None);
                }
                if phase.bubble() && hit.is_hovered(window) {
                    cx.stop_propagation();
                    if event.button == MouseButton::Left {
                        let pointer = event.position.along(axis) - origin;
                        let grab = thumb.grab(pointer);
                        pressed.write(cx, Some(grab));
                        jump(pointer, grab, window, cx);
                    }
                }
            });
            let moving = drag.clone();
            let slide = scroll.clone();
            window.on_mouse_event(move |event: &MouseMoveEvent, phase, window, cx| {
                if !phase.capture() || (!hovered && !hit.is_hovered(window) && !event.dragging()) {
                    return;
                }
                if let Some(grab) = *moving.read(cx) {
                    // Windows can also send buttonless moves while redrawing the window.
                    if event.dragging() {
                        slide(event.position.along(axis) - origin, grab, window, cx);
                        cx.stop_propagation();
                    }
                } else if hovered != hit.is_hovered(window) {
                    cx.notify(moving.entity_id());
                }
            });
            window.on_mouse_event(move |event: &MouseUpEvent, phase, window, cx| {
                if phase.capture()
                    && event.button == MouseButton::Left
                    && let Some(grab) = *drag.read(cx)
                {
                    scroll(event.position.along(axis) - origin, grab, window, cx);
                    drag.write(cx, None);
                    cx.stop_propagation();
                }
            });
        },
    )
    .absolute()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn visible_thumb(max: f32, offset: f32) -> Thumb {
        let Some(thumb) = Thumb::new(px(200.), px(max), px(offset)) else {
            panic!("expected a visible thumb");
        };
        thumb
    }

    #[test]
    fn drawer_inset_keeps_full_logical_range() {
        let viewport = Bounds::new(gpui::point(px(10.), px(2.)), gpui::size(px(624.), px(300.)));
        let track = inset_track(viewport, Axis::Horizontal, px(224.));
        assert_eq!(track.left(), px(234.));
        assert_eq!(track.right(), viewport.right());
        assert_eq!(track.bottom(), viewport.bottom());
        let Some(thumb) = Thumb::new(track.size.width, px(1200.), px(-600.)) else {
            panic!("expected horizontal thumb");
        };
        assert_eq!(thumb.start, px(150.));
        assert_eq!(thumb.offset(px(0.), px(0.)), px(0.));
        assert_eq!(thumb.offset(px(300.), px(0.)), px(-1200.));
        assert_eq!(inset_track(viewport, Axis::Vertical, px(0.)), viewport);
    }

    #[test]
    fn no_rail_for_short_content_or_rounding_noise() {
        for max in [0., 0.25, 0.5] {
            assert!(Thumb::new(px(200.), px(max), px(0.)).is_none());
        }
        assert!(Thumb::new(px(0.), px(200.), px(0.)).is_none());
    }

    #[test]
    fn thumb_tracks_viewport_ratio_and_scroll_fraction() {
        let thumb = visible_thumb(600., -300.);
        assert_eq!(thumb.length, px(50.));
        assert_eq!(thumb.start, px(75.));
    }

    #[test]
    fn minimum_thumb_still_reaches_both_ends() {
        let thumb = visible_thumb(50_000., -50_000.);
        assert_eq!(thumb.length, px(28.));
        assert_eq!(thumb.start, px(172.));
        assert_eq!(thumb.offset(px(-10.), px(5.)), px(0.));
        assert_eq!(thumb.offset(px(300.), px(5.)), px(-50_000.));
    }

    #[test]
    fn dragging_preserves_grab_position() {
        let thumb = visible_thumb(600., -300.);
        let grab = thumb.grab(px(82.));
        assert_eq!(grab, px(7.));
        assert_eq!(thumb.offset(px(82.), grab), px(-300.));
        assert_eq!(thumb.offset(px(107.), grab), px(-400.));
    }

    #[test]
    fn track_click_centers_thumb_and_continues_dragging() {
        let thumb = visible_thumb(600., 0.);
        let grab = thumb.grab(px(100.));
        assert_eq!(grab, px(25.));
        assert_eq!(thumb.offset(px(100.), grab), px(-300.));
        assert_eq!(thumb.offset(px(175.), grab), px(-600.));
    }
}
