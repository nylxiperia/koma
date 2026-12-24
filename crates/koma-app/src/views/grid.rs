use std::ops::Range;

use gpui::{Div, ScrollHandle, div, prelude::*, px};

use super::AppShell;

pub(super) const CARD_WIDTH: f32 = 152.;
const COLUMN_GAP: f32 = 24.;
const ROW_GAP: f32 = 28.;

#[derive(Clone, Copy, Default, PartialEq)]
struct GridViewport {
    width: f32,
    height: f32,
    top: f32,
}

pub(super) struct GridWindow {
    columns: usize,
    pub(super) cards: Range<usize>,
    before: f32,
    after: f32,
}

impl GridViewport {
    fn visible(self, count: usize, scroll: f32, card_height: f32) -> GridWindow {
        self.window(count, scroll, card_height, false)
    }

    fn window(self, count: usize, scroll: f32, card_height: f32, shared: bool) -> GridWindow {
        let columns = ((self.width + COLUMN_GAP) / (CARD_WIDTH + COLUMN_GAP))
            .floor()
            .max(1.) as usize;
        let rows = count.div_ceil(columns);
        let stride = card_height + ROW_GAP;
        let start = scroll - self.top;
        // Sections share a viewport. Don't prefetch the first or last two
        // rows of every section when the whole grid is outside overscan.
        let total = (rows as f32 * stride - ROW_GAP).max(0.);
        if shared
            && (self.height == 0.
                || start + self.height < -2. * stride
                || start > total + 2. * stride)
        {
            return GridWindow {
                columns,
                cards: 0..0,
                before: total,
                after: 0.,
            };
        }
        let first = ((start + ROW_GAP) / stride).floor() as usize;
        let end = ((start + self.height) / stride).ceil() as usize;
        let first = first.min(rows).saturating_sub(2);
        let end = (end + 2).min(rows);
        GridWindow {
            columns,
            cards: first * columns..(end * columns).min(count),
            before: first as f32 * stride,
            after: (rows - end) as f32 * stride,
        }
    }
}

#[derive(Default)]
pub(super) struct Grid {
    pub scroll: ScrollHandle,
    viewport: GridViewport,
}

impl Grid {
    pub fn sharing(scroll: &ScrollHandle) -> Self {
        Self {
            scroll: scroll.clone(),
            ..Self::default()
        }
    }

    pub fn visible(&self, count: usize, height: f32) -> GridWindow {
        self.viewport
            .visible(count, -f32::from(self.scroll.offset().y), height)
    }

    pub fn visible_section(&self, count: usize, height: f32) -> GridWindow {
        self.viewport
            .window(count, -f32::from(self.scroll.offset().y), height, true)
    }

    // The last child is the grid, below any filter, manager or status text.
    pub fn measure(
        &self,
        column: Div,
        cx: &Context<AppShell>,
        select: fn(&mut AppShell) -> &mut Self,
    ) -> Div {
        self.measure_section(column, cx, move |shell| Some(select(shell)))
    }

    pub fn measure_section(
        &self,
        column: Div,
        cx: &Context<AppShell>,
        select: impl Fn(&mut AppShell) -> Option<&mut Self> + Copy + 'static,
    ) -> Div {
        let viewport = self.viewport;
        let scroll = self.scroll.clone();
        let entity = cx.weak_entity();
        let scroll_y = scroll.offset().y;
        column.on_children_prepainted(move |bounds, window, cx| {
            let Some(grid) = bounds.last() else { return };
            let view = scroll.bounds();
            let offset = window.pixel_snap_point(window.element_offset());
            let measured = GridViewport {
                width: grid.size.width.into(),
                height: view.size.height.into(),
                top: window.pixel_snap(grid.top() - offset.y - view.top()).into(),
            };
            // GPUI may clamp the offset during layout after a rescan.
            if measured != viewport || scroll.offset().y != scroll_y {
                let entity = entity.clone();
                cx.defer(move |cx| {
                    if let Some(shell) = entity.upgrade() {
                        shell.update(cx, |shell, cx| {
                            if let Some(grid) = select(shell) {
                                grid.viewport = measured;
                                cx.notify();
                            }
                        });
                    }
                });
            }
        })
    }
}

impl GridWindow {
    pub fn rows(&self, height: f32, card: impl Fn(usize) -> gpui::AnyElement) -> Div {
        let rows = self.cards.clone().step_by(self.columns).map(|start| {
            let end = (start + self.columns).min(self.cards.end);
            div()
                .flex()
                .flex_none()
                .gap(px(COLUMN_GAP))
                .h(px(height))
                .children((start..end).map(&card))
        });
        div()
            .flex()
            .flex_col()
            .flex_none()
            .w_full()
            .child(div().flex_none().h(px(self.before)))
            .child(
                div()
                    .flex()
                    .flex_col()
                    .flex_none()
                    .gap(px(ROW_GAP))
                    .children(rows),
            )
            .child(div().flex_none().h(px(self.after)))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn distant_sections_keep_their_height_without_loading_covers() {
        let view = GridViewport {
            width: 504.,
            height: 600.,
            top: 2400.,
        };
        for scroll in [0., 6000.] {
            let section = view.window(12, scroll, 272., true);
            assert_eq!(section.cards, 0..0);
            assert!((section.before + section.after - 1172.).abs() < f32::EPSILON);
        }
    }

    #[test]
    fn gallery_only_mounts_viewport_and_overscan_for_large_collections() {
        let viewport = GridViewport {
            width: 960.,
            height: 800.,
            top: 40.,
        };
        let height = 213. + 10. + 21.;
        let stride = height + ROW_GAP;
        let middle = viewport.visible(100_003, 40. + stride * 500., height);
        assert_eq!(middle.columns, 5);
        assert_eq!(middle.cards, 2490..2525);
        let end = viewport.visible(100_003, 40. + 20_001. * stride - 828., height);
        assert_eq!(end.cards.end, 100_003);
        assert!(end.cards.len() <= 30);
        assert!(end.after.abs() < f32::EPSILON);
    }

    #[test]
    fn wrapped_rows_preserve_exact_height_with_overscan_and_partial_last_row() {
        let mut view = GridViewport {
            width: 504.,
            height: 600.,
            top: 70.,
        };
        let top = view.visible(299, 0., 272.);
        assert_eq!(top.columns, 3);
        assert_eq!(top.cards, 0..12);
        assert_eq!((top.before, top.after), (0., 96. * 300.));

        let middle = view.visible(299, 3070., 272.);
        assert_eq!(middle.cards, 24..42);
        assert_eq!((middle.before, middle.after), (8. * 300., 86. * 300.));
        let mounted = middle.cards.len().div_ceil(middle.columns) as f32;
        let height = middle.before + mounted * 300. - ROW_GAP + middle.after;
        assert!((height - 29_972.).abs() < f32::EPSILON);

        let end = view.visible(299, 29_442., 272.);
        assert_eq!(end.cards, 288..299);
        assert_eq!((end.before, end.after), (96. * 300., 0.));
        assert_eq!(view.visible(5, 29_442., 272.).cards, 0..5);
        view.width = 503.;
        assert_eq!(view.visible(299, 0., 272.).columns, 2);
        assert_eq!(view.visible(0, 0., 272.).cards, 0..0);
    }
}
