mod drawer;
mod hud;
mod layout;
mod page_favorite;
#[cfg(test)]
mod tests;

use super::{AppShell, pages, persistence::timestamp};
use crate::{
    media::MediaWindow,
    theme::{TEXT_CONTROL, ThemePalette},
    ui::scrollbar_on_axis,
};
use drawer::DRAWER_WIDTH;
use gpui::{
    Axis, Bounds, Div, KeyDownEvent, MouseButton, MouseDownEvent, Pixels, Point, ScrollDelta,
    ScrollEvent, ScrollHandle, ScrollStrategy, Size, Task, UniformListScrollHandle, Window, div,
    prelude::*, px, rems,
};
use koma_core::{
    ChapterId, ComicId, PageLocation, PageRef, ReaderState, ReadingAxis, ReadingDirection,
    ReadingMode, ReadingProgress, model::PageId,
};
pub(super) use layout::fitted;
use layout::{Command, Strip, page_turn, shortcut};
use std::{cell::Cell, ops::Range, rc::Rc};

pub(super) struct ReaderView {
    state: ReaderState,
    direction: ReadingDirection,
    strip_limit: f32,
    drawer_open: bool,
    thumb_scroll: UniformListScrollHandle,
    thumb_range: Cell<Range<usize>>,
    requested_thumbs: Option<(ComicId, ChapterId, Range<usize>, u64)>,
    scrubber_bounds: Rc<Cell<Bounds<Pixels>>>,
    scrubber_dragging: bool,
    pages: Vec<PageRef>,
    scroll: ScrollHandle,
    strip: Strip,
    mounted: Range<usize>,
    pending_target: Option<usize>,
    fraction: f32,
    hint: Option<(&'static str, Task<()>)>,
    turn_pixels: f32,
}

impl ReaderView {
    pub(super) fn new(
        comic: ComicId,
        chapter: ChapterId,
        pages: Vec<PageRef>,
        mode: ReadingMode,
        (index, fraction): (usize, f32),
    ) -> Self {
        let state = ReaderState::new(comic, chapter, pages.len(), index, mode);
        let current = state.current_page();
        Self {
            state,
            direction: ReadingDirection::Ltr,
            strip_limit: 0.,
            drawer_open: false,
            thumb_scroll: UniformListScrollHandle::new(),
            thumb_range: Cell::default(),
            requested_thumbs: None,
            scrubber_bounds: Rc::default(),
            scrubber_dragging: false,
            pages,
            scroll: ScrollHandle::new(),
            strip: Strip::default(),
            mounted: 0..0,
            pending_target: Some(current),
            fraction: if mode.is_continuous() && current == index && fraction.is_finite() {
                fraction.clamp(0., 1.)
            } else {
                0.
            },
            hint: None,
            turn_pixels: 0.,
        }
    }

    fn page_id(&self) -> PageId {
        self.page_id_at(self.state.current_page())
    }

    fn page_id_at(&self, index: usize) -> PageId {
        let snapshot = self.state.snapshot();
        PageId {
            comic_id: snapshot.comic_id,
            chapter_id: snapshot.chapter_id,
            index,
        }
    }

    pub(super) fn cursor(&self) -> (ComicId, ChapterId, usize, f32, usize) {
        let id = self.page_id();
        (
            id.comic_id,
            id.chapter_id,
            id.index,
            self.fraction,
            self.pages.len(),
        )
    }

    pub(super) fn progress(&self) -> ReadingProgress {
        let id = self.page_id();
        ReadingProgress {
            comic_title: None,
            chapter_title: None,
            cover: None,
            total_pages: Some(self.pages.len()),
            comic_id: id.comic_id,
            chapter_id: id.chapter_id,
            page_index: id.index,
            scroll_fraction: self.fraction,
            updated_at_unix: timestamp(),
        }
    }

    fn page_label(&self) -> String {
        format!(
            "{:02} / {:02}",
            self.state.current_page() + 1,
            self.state.total_pages()
        )
    }

    fn request_thumbnails(&mut self, visible: &Range<usize>, pipeline_gen: u64) -> bool {
        let page = self.page_id();
        let key = (
            page.comic_id,
            page.chapter_id,
            visible.clone(),
            pipeline_gen,
        );
        if self.requested_thumbs.as_ref() == Some(&key) {
            return false;
        }
        self.requested_thumbs = Some(key);
        true
    }

    fn toggle_drawer(&mut self) {
        self.drawer_open = !self.drawer_open;
        self.scrubber_dragging = false;
        if self.drawer_open {
            self.thumb_scroll
                .scroll_to_item_strict(self.state.current_page(), ScrollStrategy::Center);
        } else {
            self.thumb_range.set(0..0);
            self.requested_thumbs = None;
        }
    }

    fn jump_to(&mut self, index: usize) {
        self.set_current(index);
        self.anchor_current();
    }

    fn thumbnail_window(&self, visible: &Range<usize>) -> Range<usize> {
        if visible.is_empty() {
            return 0..0;
        }
        visible.start.saturating_sub(2)..visible.end.saturating_add(2).min(self.pages.len())
    }

    pub(super) fn mode(&self) -> ReadingMode {
        self.state.mode()
    }

    pub(super) fn cancel_drag(&mut self) -> bool {
        std::mem::take(&mut self.scrubber_dragging)
    }

    pub(super) fn set_mode(&mut self, mode: ReadingMode) {
        if mode != self.state.mode() {
            self.state.set_mode(mode);
            self.anchor_current();
            self.strip = Strip::default();
        }
    }

    pub(super) fn set_direction(&mut self, direction: ReadingDirection) {
        if self.direction != direction {
            self.direction = direction;
            self.turn_pixels = 0.;
            if self.mode() == ReadingMode::HorizontalContinuous {
                self.pending_target = Some(self.state.current_page());
            }
        }
    }

    fn reversed(&self) -> bool {
        self.direction == ReadingDirection::Rtl && self.mode() == ReadingMode::HorizontalContinuous
    }

    // Prefix sums and saved fractions always run in reading order. Only
    // the GPUI scroll handle measures from the physical left edge.
    fn mirror(&self, distance: f32) -> f32 {
        if self.reversed() {
            self.strip_limit - distance
        } else {
            distance
        }
    }

    fn distance(&self) -> f32 {
        let offset = self.scroll.offset();
        let physical = match self.mode().axis() {
            ReadingAxis::Horizontal => -offset.x,
            ReadingAxis::Vertical => -offset.y,
        };
        self.mirror(f32::from(physical)).clamp(0., self.strip_limit)
    }

    fn anchor_current(&mut self) {
        self.hint = None;
        self.pending_target = Some(self.state.current_page());
        self.fraction = 0.;
        self.turn_pixels = 0.;
    }

    fn set_current(&mut self, index: usize) {
        if let Err(error) = self.state.jump_to(index) {
            eprintln!("Reader navigation: {error}");
        }
    }

    fn command(&mut self, command: Command) {
        let before = self.state.current_page();
        let before_zoom = self.state.zoom();
        match command {
            Command::Next => {
                self.state.next_page();
            }
            Command::Previous => {
                self.state.prev_page();
            }
            Command::First => self.set_current(0),
            Command::Last => self.set_current(self.pages.len().saturating_sub(1)),
            Command::In => self.state.zoom_in(),
            Command::Out => self.state.zoom_out(),
            Command::Reset => self.state.reset_zoom(),
            Command::SetZoom(zoom) => self.state.set_zoom(zoom),
        }
        let paged_zoom_changed = !self.state.mode().is_continuous()
            && (self.state.zoom() - before_zoom).abs() > f32::EPSILON;
        if before != self.state.current_page()
            || matches!(command, Command::First | Command::Last)
            || paged_zoom_changed
        {
            self.anchor_current();
        }
    }

    fn scroll_strip(&mut self, offset: Point<Pixels>) {
        self.scroll.set_offset(offset);
        self.pending_target = None;
        if !self.strip.edges.is_empty() {
            self.follow_offset(self.distance());
        }
    }

    fn follow_offset(&mut self, distance: f32) {
        let (page, fraction) = self.strip.position(distance);
        if page != self.state.current_page() {
            self.hint = None;
        }
        self.set_current(page);
        self.fraction = fraction;
    }

    fn wheel(&mut self, event: &ScrollEvent) -> bool {
        let delta = event.delta.pixel_delta(px(36.));
        let vertical = delta.y.abs() >= delta.x.abs();
        let amount = if vertical { delta.y } else { delta.x };
        if amount == px(0.) {
            return false;
        }
        if event.modifiers.control {
            let before = self.state.zoom();
            self.command(if amount > px(0.) {
                Command::In
            } else {
                Command::Out
            });
            return (self.state.zoom() - before).abs() > f32::EPSILON;
        }
        let mut offset = self.scroll.offset();
        let max = self.scroll.max_offset();
        if self.mode().is_continuous() {
            let horizontal = self.mode().axis() == ReadingAxis::Horizontal;
            let (dx, dy) = match (horizontal, event.modifiers.shift) {
                (true, true) => (px(0.), amount),
                (true, false) if self.reversed() && vertical => (-amount, px(0.)),
                (true, false) | (false, true) => (amount, px(0.)),
                (false, false) => (delta.x, delta.y),
            };
            offset.x = (offset.x + dx).clamp(-max.x, px(0.));
            offset.y = (offset.y + dy).clamp(-max.y, px(0.));
            if offset != self.scroll.offset() {
                self.scroll_strip(offset);
                return true;
            }
            return false;
        }

        // Pan a zoomed page first. Wheel Y always advances downwards,
        // while wheel X follows the same physical mapping as arrow keys.
        let old = offset;
        if event.modifiers.shift || !vertical || max.y == px(0.) {
            offset.x = (offset.x + amount).clamp(-max.x, px(0.));
        } else {
            offset.y = (offset.y + amount).clamp(-max.y, px(0.));
        }
        if offset != old {
            self.turn_pixels = 0.;
            self.pending_target = None;
            self.scroll.set_offset(offset);
            return true;
        }
        let amount = f32::from(if !vertical && self.direction == ReadingDirection::Rtl {
            -amount
        } else {
            amount
        });
        if matches!(event.delta, ScrollDelta::Pixels(_)) {
            if self.turn_pixels * amount < 0. {
                self.turn_pixels = 0.;
            }
            self.turn_pixels += amount;
            if self.turn_pixels.abs() < 48. {
                return false;
            }
        }
        self.turn_pixels = 0.;
        let before = self.state.current_page();
        self.command(if amount < 0. {
            Command::Next
        } else {
            Command::Previous
        });
        self.state.current_page() != before
    }

    fn update_dimensions(&mut self, media: &MediaWindow) -> bool {
        let mut changed = false;
        for i in self.mounted.clone() {
            let page = &mut self.pages[i];
            if let Some(Ok(image)) = media.get(&page.location)
                && (page.width != Some(image.width) || page.height != Some(image.height))
            {
                page.width = Some(image.width);
                page.height = Some(image.height);
                changed = true;
            }
        }
        changed
    }

    fn prepare(
        &mut self,
        view: Size<f32>,
        media: &mut MediaWindow,
        window: &mut Window,
        cx: &mut Context<AppShell>,
    ) {
        let changed = self.update_dimensions(media);
        self.mounted = if self.state.mode().is_continuous() {
            self.layout_strip(view, changed)
        } else {
            let current = self.state.current_page();
            current..current + 1
        };
        let current = self.state.current_page();
        let location = |i: usize| &self.pages[i].location;
        let mut mounted = self.mounted.clone().map(location).collect::<Vec<_>>();
        // Prioritize the target even if many pages fit before it at the end.
        if self.mounted.contains(&current) {
            mounted.swap(0, current - self.mounted.start);
        }
        let prefetch = self
            .state
            .prefetch_window(2, 4)
            .into_iter()
            .filter(|i| !self.mounted.contains(i))
            .map(location)
            .collect::<Vec<_>>();
        media.pages(self.remote_context(), &mounted, &prefetch, window, cx);
    }

    fn remote_context(&self) -> Option<(ComicId, ChapterId)> {
        matches!(
            self.pages[self.state.current_page()].location,
            PageLocation::RemoteUrl { .. }
        )
        .then(|| {
            let page = self.page_id();
            (page.comic_id, page.chapter_id)
        })
    }
}

impl AppShell {
    fn toggle_direction(&mut self, cx: &mut Context<Self>) {
        let Some(reader) = &mut self.reader else {
            return;
        };
        let page = reader.page_id();
        let direction = reader.direction.toggled();
        reader.set_direction(direction);
        self.page_hint(&page, direction.label(), cx);
        let comic = page.comic_id;
        self.comic_reading_directions
            .insert(comic.clone(), direction);
        self.write_db(
            cx,
            "保存漫画阅读方向",
            move |db| Ok(db.save_comic_reading_direction(&comic, direction, timestamp())?),
            |_, _, _| {},
        );
    }

    pub(super) fn set_comic_reading_mode(&mut self, mode: ReadingMode, cx: &mut Context<Self>) {
        let Some(reader) = &mut self.reader else {
            return;
        };
        let comic = reader.page_id().comic_id;
        reader.set_mode(mode);
        self.schedule_progress(cx);
        self.comic_reading_modes.insert(comic.clone(), mode);
        self.write_db(
            cx,
            "保存漫画阅读模式",
            move |db| Ok(db.upsert_comic_reading_mode(&comic, mode, timestamp())?),
            |_, _, _| {},
        );
        cx.notify();
    }

    pub(super) fn retry_image(
        location: PageLocation,
        index: usize,
        palette: ThemePalette,
        cx: &Context<Self>,
    ) -> impl IntoElement + use<> {
        pages::pill(
            ("retry-image", index),
            "重新加载图片",
            false,
            palette,
            cx.listener(move |shell, _, _, cx| {
                shell.media.retry_image(&location);
                cx.notify();
            }),
        )
        .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
    }

    fn reader_command(&mut self, command: Command, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(reader) = &mut self.reader {
            reader.command(command);
            self.schedule_progress(cx);
            window.focus(&self.focus_handle(), cx);
            cx.notify();
        }
    }

    pub(super) fn reader_key(
        &mut self,
        event: &KeyDownEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.page_input.read(cx).is_focused(window)
            || self.zoom_input.read(cx).is_focused(window)
        {
            return;
        }
        let key = event.keystroke.key.as_str();
        if key == "escape" {
            if event.is_held {
                cx.stop_propagation();
                return;
            }
            if self
                .reader
                .as_ref()
                .is_some_and(|reader| reader.drawer_open)
            {
                self.toggle_drawer(window, cx);
            } else {
                self.back(window, cx);
            }
        } else if let Some(reader) = &self.reader
            && let Some(command) = shortcut(key, reader.mode(), reader.direction)
        {
            self.reader_command(command, window, cx);
        } else {
            return;
        }
        cx.stop_propagation();
    }

    pub(super) fn reader_view(
        &mut self,
        palette: ThemePalette,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Div {
        let canvas = div().relative().size_full().flex();
        if !self
            .reader
            .as_ref()
            .is_some_and(|reader| reader.drawer_open)
        {
            self.media.reader_thumbnails(None, &[], window, cx);
        }
        let Some(reader) = &mut self.reader else {
            self.media.pages(None, &[], &[], window, cx);
            return canvas
                .items_center()
                .justify_center()
                .text_color(palette.muted)
                .child(
                    self.open_status()
                        .unwrap_or_else(|| "暂无可阅读的页面".into()),
                );
        };
        let mut view = window.viewport_size().map(f32::from);
        view.width = view.width.max(1.);
        view.height = (view.height - crate::ui::TOPBAR_HEIGHT).max(1.);
        let before = (reader.state.current_page(), reader.fraction);
        reader.prepare(view, &mut self.media, window, cx);
        let continuous = reader.mode().is_continuous();
        let axis = match reader.mode().axis() {
            ReadingAxis::Horizontal => Axis::Horizontal,
            ReadingAxis::Vertical => Axis::Vertical,
        };
        let content = if continuous {
            reader.continuous(view, &self.media, palette, cx)
        } else {
            reader.paged(view, &self.media, palette, cx)
        };
        let content = content
            .on_scroll(cx.listener(|shell, event: &ScrollEvent, _, cx| {
                cx.stop_propagation();
                if let Some(reader) = &mut shell.reader
                    && reader.wheel(event)
                {
                    shell.schedule_progress(cx);
                    cx.notify();
                }
            }))
            .when(!continuous, |el| {
                el.on_mouse_down(
                    MouseButton::Left,
                    cx.listener(move |shell, event: &MouseDownEvent, window, cx| {
                        if let Some(reader) = &mut shell.reader {
                            let left = if reader.drawer_open { DRAWER_WIDTH } else { 0. };
                            if let Some(command) = page_turn(
                                f32::from(event.position.x),
                                left,
                                view.width - left,
                                reader.direction,
                            ) {
                                shell.reader_command(command, window, cx);
                            }
                        }
                    }),
                )
            });
        let drawer_open = reader.drawer_open;
        let scroll = reader.scroll.clone();
        let hint = reader.hint.as_ref().map(|(text, _)| *text);
        if before.0 != reader.state.current_page()
            || (before.1 - reader.fraction).abs() > f32::EPSILON
        {
            self.schedule_progress(cx);
        }
        let main = div()
            .flex_1()
            .min_w_0()
            .h_full()
            .overflow_hidden()
            .child(
                div()
                    .id("reader")
                    .size_full()
                    .overflow_x_scroll()
                    .overflow_y_scroll()
                    .track_scroll(&scroll)
                    .child(content),
            )
            .when(continuous, |el| {
                el.child(scrollbar_on_axis(
                    "reader-scrollbar",
                    &scroll,
                    axis,
                    if drawer_open && axis == Axis::Horizontal {
                        px(DRAWER_WIDTH)
                    } else {
                        px(0.)
                    },
                    palette,
                    cx.listener(|shell, offset, _, cx| {
                        if let Some(reader) = &mut shell.reader {
                            reader.scroll_strip(*offset);
                            shell.schedule_progress(cx);
                        }
                    }),
                ))
            })
            .when_some(hint, |el, text| {
                el.child(
                    div()
                        .absolute()
                        .bottom(px(30.))
                        .w_full()
                        .flex()
                        .justify_center()
                        .child(
                            div()
                                .rounded_full()
                                .bg(palette.popover_bg)
                                .px(px(14.))
                                .py(px(6.))
                                .text_size(rems(TEXT_CONTROL))
                                .child(text),
                        ),
                )
            });
        canvas.child(main).when(drawer_open, |el| {
            el.child(self.reader_drawer(
                palette,
                self.page_input.read(cx).is_focused(window),
                Some(window),
                cx,
            ))
        })
    }
}
