use super::{AppShell, SourceSettings, row, source_title};
use crate::{
    sources::Change,
    theme::ThemePalette,
    ui::{CONTROL_HEIGHT, ContextMenu, ContextMenuExt, button, icon},
};
use gpui::{
    Animation, AnimationExt, Bounds, BoxShadow, CursorStyle, Div, MouseButton, MouseDownEvent,
    MouseMoveEvent, MouseUpEvent, Pixels, Rgba, canvas, div, ease_in_out, prelude::*, px,
};
use koma_core::InstalledSourceRecord;
use std::time::{Duration, Instant};

const SHIFT_ANIM_MS: u64 = 160;
pub(super) const ROW_GAP: f32 = 6.;

pub(super) struct SourceDrag {
    from: usize,
    target: usize,
    pointer_y: Pixels,
    grab_offset_y: Pixels,
    row_origin_x: Pixels,
    row_width: Pixels,
    row_height: Pixels,
    shifts: Vec<(f32, f32)>,
    guide_y: (f32, f32),
    anim_gen: u64,
    moved_at: Instant,
}

/// Compute non-overlapping visual shifts for every non-dragged row plus the
/// highlight guide's top offset relative to row 0, honoring variable row heights.
pub(super) fn compute_reordered_layout(
    bounds: &[Bounds<Pixels>],
    from: usize,
    target: usize,
) -> (Vec<f32>, f32) {
    let n = bounds.len();
    let mut shifts = vec![0.; n];
    if n == 0 || from >= n || target >= n {
        return (shifts, 0.);
    }
    let first_top = f32::from(bounds[0].origin.y);
    let mut order: Vec<usize> = (0..n).filter(|&idx| idx != from).collect();
    order.insert(target, from);

    let mut cursor_y = 0.;
    let mut guide_y = 0.;
    for (slot_pos, &orig_idx) in order.iter().enumerate() {
        if slot_pos > 0 {
            cursor_y += ROW_GAP;
        }
        if orig_idx == from {
            guide_y = cursor_y;
        } else {
            let orig_rel_y = f32::from(bounds[orig_idx].origin.y) - first_top;
            shifts[orig_idx] = cursor_y - orig_rel_y;
        }
        cursor_y += f32::from(bounds[orig_idx].size.height);
    }
    (shifts, guide_y)
}

impl SourceDrag {
    pub(super) fn start(from: usize, pointer_y: Pixels, slot_bounds: &[Bounds<Pixels>]) -> Self {
        let (row_origin_x, row_width, row_height, grab_offset_y, guide_start) = slot_bounds
            .get(from)
            .map_or((px(0.), px(600.), px(38.), px(19.), 0.), |b| {
                let first_y = slot_bounds.first().map_or(b.origin.y, |f| f.origin.y);
                (
                    b.origin.x,
                    b.size.width,
                    b.size.height,
                    pointer_y - b.origin.y,
                    f32::from(b.origin.y - first_y),
                )
            });
        let shifts = vec![(0., 0.); slot_bounds.len()];
        Self {
            from,
            target: from,
            pointer_y,
            grab_offset_y,
            row_origin_x,
            row_width,
            row_height,
            shifts,
            guide_y: (guide_start, guide_start),
            anim_gen: 0,
            moved_at: Instant::now(),
        }
    }

    fn retarget(&mut self, next_target: usize, slot_bounds: &[Bounds<Pixels>]) {
        if self.target == next_target {
            return;
        }
        let progress =
            (self.moved_at.elapsed().as_secs_f32() / (SHIFT_ANIM_MS as f32 / 1000.)).clamp(0., 1.);
        let eased = ease_in_out(progress);
        let (desired_shifts, desired_guide) =
            compute_reordered_layout(slot_bounds, self.from, next_target);
        if self.shifts.len() != desired_shifts.len() {
            self.shifts.resize(desired_shifts.len(), (0., 0.));
        }
        for (pair, desired) in self.shifts.iter_mut().zip(desired_shifts) {
            let current = pair.0 + (pair.1 - pair.0) * eased;
            *pair = (current, desired);
        }
        let current_guide = self.guide_y.0 + (self.guide_y.1 - self.guide_y.0) * eased;
        self.guide_y = (current_guide, desired_guide);
        self.target = next_target;
        self.anim_gen += 1;
        self.moved_at = Instant::now();
    }

    fn floating_top(&self, slot_bounds: &[Bounds<Pixels>]) -> Pixels {
        let raw = self.pointer_y - self.grab_offset_y;
        let (Some(first), Some(last)) = (slot_bounds.first(), slot_bounds.last()) else {
            return raw;
        };
        let min_y = first.origin.y - px(24.);
        let max_y = (last.bottom() - self.row_height + px(24.)).max(min_y);
        raw.clamp(min_y, max_y)
    }
}

fn target_in_bounds(bounds: &[Bounds<Pixels>], y: Pixels) -> Option<usize> {
    let last = bounds.len().checked_sub(1)?;
    Some(bounds.partition_point(|row| row.bottom() < y).min(last))
}

impl SourceSettings {
    #[cfg(test)]
    pub(super) fn drag_target(&self, y: Pixels) -> Option<usize> {
        let bounds = self.row_bounds.borrow();
        target_in_bounds(&bounds, y)
    }
}

impl AppShell {
    pub(super) fn source_drag_events(&self, cx: &Context<Self>) -> impl IntoElement {
        let dragging = self.settings.sources.drag.is_some();
        let cancelled = cx.listener(|shell, event: &MouseDownEvent, _, cx| {
            if event.button == MouseButton::Left && shell.settings.sources.drag.take().is_some() {
                cx.notify();
            }
        });
        let moved = cx.listener(|shell, event: &MouseMoveEvent, _, cx| {
            let state = &mut shell.settings.sources;
            if state.drag.is_none() || !event.dragging() {
                return;
            }
            let bounds = state.row_bounds.borrow();
            let target = target_in_bounds(&bounds, event.position.y);
            if let Some(drag) = &mut state.drag {
                drag.pointer_y = event.position.y;
                if let Some(slot) = bounds.get(drag.from) {
                    drag.row_origin_x = slot.origin.x;
                    drag.row_width = slot.size.width;
                }
                if let Some(target) = target {
                    drag.retarget(target, &bounds);
                }
                cx.notify();
            }
        });
        let released = cx.listener(|shell, event: &MouseUpEvent, _, cx| {
            let state = &mut shell.settings.sources;
            if event.button == MouseButton::Left
                && let Some(drag) = state.drag.take()
            {
                let target = {
                    let bounds = state.row_bounds.borrow();
                    target_in_bounds(&bounds, event.position.y).unwrap_or(drag.target)
                };
                shell.reorder_source(drag.from, target, cx);
                cx.notify();
            }
        });
        canvas(
            |_, _, _| (),
            move |_, (), window, _| {
                if dragging {
                    window.set_window_cursor_style(CursorStyle::ClosedHand);
                    window.on_mouse_event(move |event: &MouseDownEvent, phase, window, cx| {
                        // Clear any drag whose MouseUp was lost outside the window.
                        if phase.capture() {
                            cancelled(event, window, cx);
                        }
                    });
                    window.on_mouse_event(move |event: &MouseMoveEvent, phase, window, cx| {
                        if phase.capture() {
                            moved(event, window, cx);
                        }
                    });
                }
                window.on_mouse_event(move |event: &MouseUpEvent, phase, window, cx| {
                    if phase.capture() {
                        released(event, window, cx);
                    }
                });
            },
        )
        .absolute()
    }

    pub(super) fn managed_rows(
        &self,
        mut rows: Div,
        palette: ThemePalette,
        cx: &Context<Self>,
    ) -> Div {
        let state = &self.settings.sources;
        let bounds = state.row_bounds.clone();
        let drag = state.drag.as_ref();
        let row_count = self.explore.installed.len();
        rows = rows
            .relative()
            .on_children_prepainted(move |mut children, _, _| {
                // Only capture static row slots (exclude the highlight guide overlay if present).
                children.truncate(row_count);
                *bounds.borrow_mut() = children;
            });
        for (i, record) in self.explore.installed.iter().enumerate() {
            rows = rows.child(self.managed_row_slot(record, i, drag, palette, cx));
        }
        if let Some(drag) = drag
            && drag.from < self.explore.installed.len()
        {
            let (guide_start, guide_end) = drag.guide_y;
            let guide_height = drag.row_height;
            let guide = div()
                .w_full()
                .h(guide_height)
                .rounded(px(10.))
                .bg(Rgba {
                    a: 0.12,
                    ..palette.accent
                })
                .border_1()
                .border_color(palette.accent);
            let guide = if (guide_start - guide_end).abs() > 0.5 {
                guide
                    .with_animation(
                        ("source-guide", drag.anim_gen),
                        Animation::new(Duration::from_millis(SHIFT_ANIM_MS))
                            .with_easing(ease_in_out),
                        move |el, delta| {
                            let y = guide_start + (guide_end - guide_start) * delta;
                            el.absolute().left_0().right_0().top(px(y))
                        },
                    )
                    .into_any_element()
            } else {
                guide
                    .absolute()
                    .left_0()
                    .right_0()
                    .top(px(guide_end))
                    .into_any_element()
            };
            rows = rows.child(guide);
        }

        rows
    }

    /// Window-coordinate overlay for the dragged source row so it floats above
    /// scroll containers without double-applying the settings column's origin.
    pub(in crate::views) fn source_drag_overlay(
        &self,
        palette: ThemePalette,
        cx: &Context<Self>,
    ) -> Option<Div> {
        let drag = self.settings.sources.drag.as_ref()?;
        let record = self.explore.installed.get(drag.from)?;
        let bounds = self.settings.sources.row_bounds.borrow();
        let top = drag.floating_top(&bounds);
        let card = self
            .managed_row_body(record, drag.from, true, palette, cx)
            .px(px(6.))
            .bg(palette.elevated)
            .rounded(px(10.))
            .border_1()
            .border_color(palette.accent)
            .shadow(vec![
                BoxShadow::new(px(0.), px(8.), palette.shadow.into()).blur_radius(px(22.)),
            ]);
        Some(
            div()
                .absolute()
                .left(drag.row_origin_x)
                .top(top)
                .w(drag.row_width)
                .child(card),
        )
    }

    fn managed_row_slot(
        &self,
        r: &InstalledSourceRecord,
        i: usize,
        drag: Option<&SourceDrag>,
        palette: ThemePalette,
        cx: &Context<Self>,
    ) -> gpui::AnyElement {
        let is_dragged = drag.is_some_and(|d| d.from == i);
        let body = div()
            .child(self.managed_row_body(r, i, false, palette, cx))
            .when(self.explore.broken.contains_key(&r.id), |el| {
                el.child("加载失败")
            });
        // Wrap in a stationary outer slot div so `row_bounds` always measures
        // the true scrolled slot positions independently of the animated body.
        let inner = if is_dragged {
            body.opacity(0.).into_any_element()
        } else if let Some(drag) = drag
            && let Some(&(start_y, end_y)) = drag.shifts.get(i)
        {
            if (start_y - end_y).abs() > 0.5 {
                body.with_animation(
                    ("source-shift", (drag.anim_gen << 16) | (i as u64 & 0xffff)),
                    Animation::new(Duration::from_millis(SHIFT_ANIM_MS)).with_easing(ease_in_out),
                    move |el, delta| {
                        let y = start_y + (end_y - start_y) * delta;
                        el.relative().top(px(y))
                    },
                )
                .into_any_element()
            } else if end_y.abs() > 0.5 {
                body.relative().top(px(end_y)).into_any_element()
            } else {
                body.into_any_element()
            }
        } else {
            body.into_any_element()
        };
        div().w_full().child(inner).into_any_element()
    }

    fn managed_row_body(
        &self,
        r: &InstalledSourceRecord,
        i: usize,
        floating: bool,
        palette: ThemePalette,
        cx: &Context<Self>,
    ) -> Div {
        let ready = !self.explore.restoring.contains(&r.id);
        let enabled = !floating && ready && self.explore.mutation.is_none();
        let id = r.id.clone();
        let toggle = r.clone();
        let label = if !ready {
            "加载中…"
        } else if r.enabled {
            "停用"
        } else {
            "启用"
        };
        let configurable = self.explore.loaded.get(&id).is_some_and(|info| {
            !info.settings.is_empty()
                || info.account.has_password_login
                || !info.account.cookie_fields.is_empty()
                || info.account.has_webview_login
        });
        let action = cx.listener(move |shell, _, _, cx| {
            shell.change_source(Change::Toggle(toggle.clone()), cx);
        });
        let toggle_id = if floating {
            ("toggle-float", i)
        } else {
            ("toggle", i)
        };
        let switch = if r.enabled {
            button(toggle_id, label, palette, enabled, action)
                .bg(palette.hover)
                .justify_end()
        } else {
            button(toggle_id, label, palette, enabled, action)
                .border_1()
                .border_color(palette.rule_strong)
        }
        .w(px(34.))
        .h(px(20.))
        .px(px(if r.enabled { 3. } else { 2. }))
        .child(div().size(px(14.)).rounded_full().bg(if r.enabled {
            palette.ink
        } else {
            palette.muted
        }));

        let grip_color = if floating {
            palette.accent
        } else {
            palette.muted
        };
        let grip = div()
            .flex()
            .flex_none()
            .size(px(24.))
            .items_center()
            .justify_center()
            .rounded_full()
            .when(enabled && self.explore.installed.len() > 1, |el| {
                el.cursor(CursorStyle::OpenHand)
                    .hover(move |s| s.bg(palette.hover))
                    .on_mouse_down(
                        MouseButton::Left,
                        cx.listener(move |shell, event: &MouseDownEvent, _, cx| {
                            let bounds = shell.settings.sources.row_bounds.borrow();
                            shell.settings.sources.drag =
                                Some(SourceDrag::start(i, event.position.y, &bounds));
                            cx.stop_propagation();
                            cx.notify();
                        }),
                    )
            })
            .child(icon("M4 9h16 M4 15h16", grip_color, 16.));
        let settings_id = if floating {
            ("settings-float", i)
        } else {
            ("settings", i)
        };
        row()
            .rounded(px(10.))
            .child(grip)
            .child(source_title(&r.name, &r.version, palette))
            .child(
                button(
                    settings_id,
                    "设置",
                    palette,
                    enabled && configurable,
                    cx.listener(move |shell, _, _, cx| shell.open_source_settings(id.clone(), cx)),
                )
                .h(CONTROL_HEIGHT)
                .px(px(10.))
                .child("设置"),
            )
            .child(switch)
            .when(enabled, |el| {
                let target = r.clone();
                el.context_menu(cx, move |shell, position| {
                    let record = target.clone();
                    let mut menu = ContextMenu::new(position);
                    if record.source_url.is_some() || !shell.config.custom_catalogs.is_empty() {
                        let check = record.clone();
                        menu = menu.item("检查更新", move |shell, _, cx| {
                            shell.change_source(
                                Change::CheckUpdate {
                                    record: check.clone(),
                                    catalog_urls: shell.update_catalog_urls(),
                                },
                                cx,
                            );
                        });
                    }
                    menu.item("卸载", move |shell, _, cx| {
                        shell.change_source(Change::Remove(record.clone()), cx);
                    })
                })
            })
    }
}
