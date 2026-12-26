use super::ReaderView;
use crate::{media::MediaWindow, theme::ThemePalette, ui::ContextMenuExt, views::AppShell};
use gpui::{Div, Pixels, Size, div, point, prelude::*, px, size};
use koma_core::{PageRef, ReadingAxis, ReadingDirection, ReadingMode};
use std::ops::Range;

/// Prefix sums include estimated extents for undecoded pages. Two spacers
/// stand in for everything outside the mounted range.
#[derive(Default)]
pub(super) struct Strip {
    pub(super) edges: Vec<f32>,
    cross: f32,
    known_prefix: usize,
}

const ESTIMATED_ASPECT: f32 = 5. / 7.;
// Mirroring a fractional offset twice can land just to either side of an edge.
const EDGE_EPSILON: f32 = 0.01;

impl Strip {
    pub(super) fn layout(pages: &[PageRef], cross: f32, horizontal: bool) -> Self {
        let mut edges = Vec::with_capacity(pages.len() + 1);
        let mut start = 0.;
        edges.push(start);
        let mut known_prefix = pages.len();
        for (index, page) in pages.iter().enumerate() {
            let aspect = known_aspect(page).unwrap_or_else(|| {
                known_prefix = known_prefix.min(index);
                ESTIMATED_ASPECT
            });
            start += (if horizontal {
                cross * aspect
            } else {
                cross / aspect
            })
            .max(1.);
            edges.push(start);
        }
        Self {
            edges,
            cross,
            known_prefix,
        }
    }

    pub(super) fn page_at(&self, position: f32) -> usize {
        self.edges
            .partition_point(|&edge| edge <= position + EDGE_EPSILON)
            .saturating_sub(1)
            .min(self.edges.len().saturating_sub(2))
    }

    pub(super) fn position(&self, distance: f32) -> (usize, f32) {
        let page = self.page_at(distance);
        let within = distance - self.edges[page];
        let fraction = if distance <= self.edges[page] + EDGE_EPSILON {
            0.
        } else {
            (within / self.extent(page)).min(1.)
        };
        (page, fraction)
    }

    fn extent(&self, index: usize) -> f32 {
        self.edges[index + 1] - self.edges[index]
    }

    pub(super) fn total(&self) -> f32 {
        self.edges.last().copied().unwrap_or_default()
    }

    pub(super) fn window(&self, distance: f32, span: f32) -> Range<usize> {
        let first = self.page_at(distance);
        let end = self.edges.partition_point(|&edge| edge < distance + span);
        first.saturating_sub(2)..(end + 2).min(self.edges.len() - 1)
    }

    pub(super) fn remap(&self, new: &Self, position: f32) -> f32 {
        let (index, fraction) = self.position(position);
        new.edges[index] + fraction * new.extent(index)
    }
}

fn known_aspect(page: &PageRef) -> Option<f32> {
    match (page.width, page.height) {
        (Some(w), Some(h)) if w > 0 && h > 0 => Some(w as f32 / h as f32),
        _ => None,
    }
}

pub(in crate::views) fn fitted(view: Size<f32>, aspect: f32, zoom: f32) -> Size<f32> {
    let width = view.width.min(view.height * aspect) * zoom;
    size(width, width / aspect)
}

fn axis_size(horizontal: bool, length: f32, cross: f32) -> Size<Pixels> {
    if horizontal {
        size(px(length), px(cross))
    } else {
        size(px(cross), px(length))
    }
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub(super) enum Command {
    Next,
    Previous,
    First,
    Last,
    In,
    Out,
    Reset,
    SetZoom(f32),
}

pub(super) fn horizontal_turn(right: bool, direction: ReadingDirection) -> Command {
    if right == (direction == ReadingDirection::Ltr) {
        Command::Next
    } else {
        Command::Previous
    }
}

pub(super) fn shortcut(
    key: &str,
    mode: ReadingMode,
    direction: ReadingDirection,
) -> Option<Command> {
    let vertical = !mode.is_continuous() || mode.axis() == ReadingAxis::Vertical;
    Some(match key {
        "left" | "a" => horizontal_turn(false, direction),
        "up" | "w" | "pageup" if vertical => Command::Previous,
        "right" | "d" => horizontal_turn(true, direction),
        "down" | "s" | "pagedown" if vertical => Command::Next,
        "space" => Command::Next,
        "home" => Command::First,
        "end" => Command::Last,
        "+" | "=" => Command::In,
        "-" => Command::Out,
        "0" => Command::Reset,
        _ => return None,
    })
}

pub(super) fn page_turn(
    x: f32,
    left: f32,
    width: f32,
    direction: ReadingDirection,
) -> Option<Command> {
    let local = x - left;
    if local < width / 3. {
        Some(horizontal_turn(false, direction))
    } else if local > 2. * width / 3. {
        Some(horizontal_turn(true, direction))
    } else {
        None
    }
}

impl ReaderView {
    fn page(
        &self,
        index: usize,
        dimensions: Size<Pixels>,
        media: &MediaWindow,
        palette: ThemePalette,
        cx: &Context<AppShell>,
    ) -> Div {
        let page = div()
            .flex_none()
            .w(dimensions.width)
            .h(dimensions.height)
            .overflow_hidden();
        match media.get(&self.pages[index].location) {
            Some(Ok(image)) => image.paint(page, dimensions.height),
            Some(Err(_)) => page
                .flex()
                .items_center()
                .justify_center()
                .bg(palette.surface)
                .text_color(palette.muted)
                .child(AppShell::retry_image(
                    self.pages[index].location.clone(),
                    index,
                    palette,
                    cx,
                )),
            None => page.bg(palette.surface),
        }
        .context_menu(cx, move |shell, position| shell.page_menu(index, position))
    }

    pub(super) fn paged(
        &mut self,
        view: Size<f32>,
        media: &MediaWindow,
        palette: ThemePalette,
        cx: &Context<AppShell>,
    ) -> Div {
        let current = self.state.current_page();
        let aspect = known_aspect(&self.pages[current]);
        let dimensions = fitted(view, aspect.unwrap_or(ESTIMATED_ASPECT), self.state.zoom());
        let width = view.width.max(dimensions.width);
        let height = view.height.max(dimensions.height);
        if self.pending_target.is_some() {
            self.scroll
                .set_offset(point(px((view.width - width) * 0.5), px(0.)));
            if aspect.is_some() {
                self.pending_target = None;
            }
        }
        div()
            .flex()
            .flex_none()
            .items_center()
            .justify_center()
            .w(px(width))
            .h(px(height))
            .child(self.page(current, dimensions.map(px), media, palette, cx))
    }

    pub(super) fn layout_strip(&mut self, view: Size<f32>, changed: bool) -> Range<usize> {
        let horizontal = self.state.mode().axis() == ReadingAxis::Horizontal;
        let (span, across) = if horizontal {
            (view.width, view.height)
        } else {
            (view.height, view.width)
        };
        let cross = if horizontal { across } else { across.min(920.) } * self.state.zoom();
        let resized = (self.strip.cross - cross).abs() > f32::EPSILON;
        let offset = self.scroll.offset();
        let secondary = if horizontal { -offset.y } else { -offset.x };
        // Convert with the previous limit before remapping or resizing.
        let mut distance = self.distance();
        // Scrolling alone needs only a binary search. Rebuild the prefix
        // sums when zoom, viewport or actual dimensions change.
        if changed || resized || self.strip.edges.is_empty() {
            let next = Strip::layout(&self.pages, cross, horizontal);
            if self.pending_target.is_none() && !self.strip.edges.is_empty() {
                distance = self.strip.remap(&next, distance);
            }
            self.strip = next;
        }
        let limit = (self.strip.total() - span).max(0.);
        self.strip_limit = limit;
        let aligning = self.pending_target.is_some();
        if let Some(target) = self.pending_target {
            // Reapply the logical anchor as estimated pages acquire real dimensions.
            distance = self.strip.edges[target] + self.fraction * self.strip.extent(target);
            // The trailing pages also determine the clamp near the strip end.
            let through = if distance > limit {
                self.pages.len()
            } else {
                target + 1
            };
            if self.strip.known_prefix >= through {
                self.pending_target = None;
            }
        } else if distance < limit {
            // A resize can move a previously clamped selection off screen.
            self.follow_offset(distance);
        }
        distance = distance.clamp(0., limit);
        let pan = if aligning || resized {
            (cross - across).max(0.) * 0.5
        } else {
            f32::from(secondary)
        };
        let scroll = axis_size(horizontal, -self.mirror(distance), -pan);
        self.scroll.set_offset(point(scroll.width, scroll.height));

        self.strip.window(distance, span)
    }

    pub(super) fn continuous(
        &self,
        view: Size<f32>,
        media: &MediaWindow,
        palette: ThemePalette,
        cx: &Context<AppShell>,
    ) -> Div {
        let horizontal = self.state.mode().axis() == ReadingAxis::Horizontal;
        let strip = &self.strip;
        let cross = strip.cross;
        let range = &self.mounted;
        let spacer = |extent| {
            let dimensions = axis_size(horizontal, extent, cross);
            div().flex_none().w(dimensions.width).h(dimensions.height)
        };
        let dimensions = axis_size(horizontal, strip.total(), cross);
        div()
            .flex()
            .flex_none()
            .items_center()
            .when(horizontal, Styled::flex_row)
            .when(self.reversed(), Styled::flex_row_reverse)
            .when(!horizontal, Styled::flex_col)
            .w(dimensions.width.max(px(view.width)))
            .h(dimensions.height.max(px(view.height)))
            .child(spacer(strip.edges[range.start]))
            .children(range.clone().map(|i| {
                self.page(
                    i,
                    axis_size(horizontal, strip.extent(i), cross),
                    media,
                    palette,
                    cx,
                )
            }))
            .child(spacer(strip.total() - strip.edges[range.end]))
    }
}
