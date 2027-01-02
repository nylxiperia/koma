use std::{cell::Cell, ops::Range};

use gpui::{Div, ImageSource, ObjectFit, ScrollHandle, div, img, prelude::*, px, rems};

use super::AppShell;
use crate::theme::{TEXT_BODY, TEXT_CONTROL, ThemePalette};
use koma_core::PageLocation;

pub(super) const CARD_WIDTH: f32 = 152.;
const COLUMN_GAP: f32 = 24.;
const ROW_GAP: f32 = 28.;

pub(super) fn card_metrics(base_size_px: f32) -> (f32, f32) {
    let line = (base_size_px * 1.4).ceil();
    (line, (CARD_WIDTH * 1.4).ceil() + 12. + 2. * line)
}

impl AppShell {
    pub(super) fn cover(
        &self,
        location: Option<&PageLocation>,
        width: f32,
        palette: ThemePalette,
    ) -> Div {
        let cover = location
            .and_then(|key| self.media.get(key))
            .and_then(|r| r.as_ref().ok())
            .and_then(|page| page.tiles.first());
        div()
            .flex_none()
            .w(px(width))
            .h(px(width * 1.4))
            .rounded(px(10.))
            .bg(palette.surface)
            .when_some(cover, |el, image| {
                el.child(
                    img(ImageSource::Render(image.clone()))
                        .size_full()
                        .rounded(px(10.))
                        .object_fit(ObjectFit::Cover),
                )
            })
    }

    pub(super) fn comic_card(
        &self,
        button: gpui::Stateful<Div>,
        cover: Option<&PageLocation>,
        title: String,
        subtitle: Option<String>,
        (line, height): (f32, f32),
        palette: ThemePalette,
    ) -> gpui::AnyElement {
        button
            .flex_col()
            .items_start()
            .rounded(px(10.))
            .w(px(CARD_WIDTH))
            .h(px(height))
            .line_height(px(line))
            .gap(px(4.))
            .child(self.cover(cover, CARD_WIDTH, palette))
            .child(
                div()
                    .mt(px(4.))
                    .w_full()
                    .truncate()
                    .text_size(rems(TEXT_BODY))
                    .child(title),
            )
            .when_some(subtitle, |el, label| {
                el.child(
                    div()
                        .w_full()
                        .truncate()
                        .text_color(palette.muted)
                        .text_size(rems(TEXT_CONTROL))
                        .child(label),
                )
            })
            .into_any_element()
    }
}

#[derive(Clone, Copy, Default, PartialEq)]
struct GridViewport {
    width: f32,
    height: f32,
    top: f32,
}

#[derive(Clone, Copy, PartialEq)]
struct GridWindowKey {
    columns: usize,
    start: usize,
    end: usize,
    before: f32,
    after: f32,
}

#[derive(Clone, Copy)]
struct LastLayout {
    count: usize,
    height: f32,
    shared: bool,
    window: GridWindowKey,
}

pub(super) struct GridWindow {
    columns: usize,
    pub(super) cards: Range<usize>,
    before: f32,
    after: f32,
}

impl GridWindow {
    fn key(&self) -> GridWindowKey {
        GridWindowKey {
            columns: self.columns,
            start: self.cards.start,
            end: self.cards.end,
            before: self.before,
            after: self.after,
        }
    }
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
    last: Cell<Option<LastLayout>>,
}

impl Grid {
    pub fn sharing(scroll: &ScrollHandle) -> Self {
        Self {
            scroll: scroll.clone(),
            ..Self::default()
        }
    }

    pub fn visible(&self, count: usize, height: f32) -> GridWindow {
        let window = self
            .viewport
            .visible(count, -f32::from(self.scroll.offset().y), height);
        self.last.set(Some(LastLayout {
            count,
            height,
            shared: false,
            window: window.key(),
        }));
        window
    }

    pub fn visible_section(&self, count: usize, height: f32) -> GridWindow {
        let window = self
            .viewport
            .window(count, -f32::from(self.scroll.offset().y), height, true);
        self.last.set(Some(LastLayout {
            count,
            height,
            shared: true,
            window: window.key(),
        }));
        window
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
        let last = self.last.get();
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
            let current_y = scroll.offset().y;
            let window_changed = last.map_or(current_y != scroll_y, |spec| {
                measured
                    .window(spec.count, -f32::from(current_y), spec.height, spec.shared)
                    .key()
                    != spec.window
            });
            // Only re-render when viewport metrics change or scrolling crosses a
            // virtualized row boundary (including after layout clamping).
            if measured != viewport || window_changed {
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
    fn window_key_tracks_overscanned_rows_and_column_changes() {
        let mut view = GridViewport {
            width: 504.,
            height: 600.,
            top: 0.,
        };
        // Three columns, 300px stride. Rows 3..6 plus two rows on each side.
        let window = view.visible(300, 901., 272.);
        assert_eq!(window.cards, 3..24);
        assert!(window.key() == view.visible(300, 1171., 272.).key());
        // The leading row leaves the viewport at the start of its trailing gap.
        let next = view.visible(300, 1172., 272.);
        assert_eq!(next.cards, 6..24);
        assert!(window.key() != next.key());
        view.width = 503.;
        assert!(next.key() != view.visible(300, 1172., 272.).key());
    }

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
