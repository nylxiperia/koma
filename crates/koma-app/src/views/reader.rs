use std::{cell::Cell, ops::Range, path::Path, rc::Rc, time::Duration};

use gpui::{
    Axis, Bounds, BoxShadow, Div, ImageSource, KeyDownEvent, MouseButton, MouseDownEvent,
    MouseMoveEvent, MouseUpEvent, ObjectFit, Pixels, Point, ScrollDelta, ScrollEvent, ScrollHandle,
    ScrollStrategy, Size, Task, UniformListScrollHandle, Window, WindowControlArea, canvas, div,
    img, point, prelude::*, px, relative, rems, size, uniform_list,
};
use koma_core::{
    Chapter, ChapterId, ComicId, FavoriteImage, FavoriteImageId, PageLocation, PageRef,
    ReaderState, ReadingAxis, ReadingDirection, ReadingMode, ReadingProgress, model::PageId,
};
use koma_storage::{FavoriteImageMeta, LibraryDb, content_hash_hex};

use super::{AppShell, input, pages, persistence::timestamp};
use crate::{
    media::{MediaWindow, PageReader},
    router::Route,
    theme::{TEXT_CONTROL, ThemePalette},
    ui::{
        CONTROL_HEIGHT, ContextMenu, ContextMenuExt, button, scrollbar_on_axis, uniform_scrollbar,
    },
};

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

/// Prefix sums include estimated extents for undecoded pages. Two spacers
/// stand in for everything outside the mounted range.
#[derive(Default)]
struct Strip {
    edges: Vec<f32>,
    cross: f32,
    known_prefix: usize,
}

const ESTIMATED_ASPECT: f32 = 5. / 7.;
// Mirroring a fractional offset twice can land just to either side of an edge.
const EDGE_EPSILON: f32 = 0.01;

impl Strip {
    fn layout(pages: &[PageRef], cross: f32, horizontal: bool) -> Self {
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

    fn page_at(&self, position: f32) -> usize {
        self.edges
            .partition_point(|&edge| edge <= position + EDGE_EPSILON)
            .saturating_sub(1)
            .min(self.edges.len().saturating_sub(2))
    }

    fn position(&self, distance: f32) -> (usize, f32) {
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

    fn total(&self) -> f32 {
        self.edges.last().copied().unwrap_or_default()
    }

    fn window(&self, distance: f32, span: f32) -> Range<usize> {
        let first = self.page_at(distance);
        let end = self.edges.partition_point(|&edge| edge < distance + span);
        first.saturating_sub(2)..(end + 2).min(self.edges.len() - 1)
    }

    fn remap(&self, new: &Self, position: f32) -> f32 {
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

pub(super) fn fitted(view: Size<f32>, aspect: f32, zoom: f32) -> Size<f32> {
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
enum Command {
    Next,
    Previous,
    First,
    Last,
    In,
    Out,
    Reset,
    SetZoom(f32),
}

fn horizontal_turn(right: bool, direction: ReadingDirection) -> Command {
    if right == (direction == ReadingDirection::Ltr) {
        Command::Next
    } else {
        Command::Previous
    }
}

fn shortcut(key: &str, mode: ReadingMode, direction: ReadingDirection) -> Option<Command> {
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

const DRAWER_WIDTH: f32 = 224.;

// Match the detail view's group identity, including the ungrouped (None) group.
// Scan the original order so interleaved groups need no allocation on each render.
fn adjacent_chapters<'a>(
    chapters: &'a [Chapter],
    current: &ChapterId,
) -> [Option<&'a ChapterId>; 2] {
    let Some(index) = chapters.iter().position(|chapter| &chapter.id == current) else {
        return [None, None];
    };
    let same_group = |chapter: &&Chapter| chapter.group == chapters[index].group;
    [
        chapters[..index]
            .iter()
            .rev()
            .find(same_group)
            .map(|c| &c.id),
        chapters[index + 1..].iter().find(same_group).map(|c| &c.id),
    ]
}

fn page_index(text: &str, total: usize) -> Option<usize> {
    let page = text.trim().parse::<usize>().ok()?;
    (page > 0 && total > 0).then(|| page.min(total) - 1)
}

fn parse_zoom_percent(text: &str) -> Option<f32> {
    let trimmed = text.trim().trim_end_matches('%').trim();
    let percent = trimmed.parse::<f32>().ok()?;
    (percent.is_finite() && percent > 0.)
        .then(|| (percent / 100.).clamp(ReaderState::MIN_ZOOM, ReaderState::MAX_ZOOM))
}

fn page_from_fraction(fraction: f32, total: usize) -> usize {
    let last = total.saturating_sub(1);
    ((fraction.clamp(0., 1.) * last as f32).round() as usize).min(last)
}

fn page_turn(x: f32, left: f32, width: f32, direction: ReadingDirection) -> Option<Command> {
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
        if before != self.state.current_page() || matches!(command, Command::First | Command::Last)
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

    fn wheel(&mut self, event: &ScrollEvent) {
        let delta = event.delta.pixel_delta(px(36.));
        let vertical = delta.y.abs() >= delta.x.abs();
        let amount = if vertical { delta.y } else { delta.x };
        if amount == px(0.) {
            return;
        }
        if event.modifiers.control {
            self.command(if amount > px(0.) {
                Command::In
            } else {
                Command::Out
            });
            return;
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
            }
            return;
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
            return;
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
                return;
            }
        }
        self.turn_pixels = 0.;
        self.command(if amount < 0. {
            Command::Next
        } else {
            Command::Previous
        });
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

    fn paged(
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

    fn layout_strip(&mut self, view: Size<f32>, changed: bool) -> Range<usize> {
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

    fn continuous(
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

fn extension(location: &PageLocation) -> Option<&str> {
    let name = match location {
        PageLocation::LocalFile { path } => path,
        PageLocation::ArchiveEntry { entry_name, .. } => entry_name,
        PageLocation::RemoteUrl { .. } => return None,
    };
    Path::new(name).extension()?.to_str()
}

enum PageFavoriteAction {
    Save,
    Remove(FavoriteImageId),
}

enum PageFavoriteOutcome {
    Saved(FavoriteImage),
    Removed(FavoriteImageId),
    ContentChanged,
}

impl PageFavoriteAction {
    fn apply(
        self,
        db: &LibraryDb,
        reader: &PageReader,
        location: &PageLocation,
        dimensions: Option<(u32, u32)>,
        source_bytes: Option<&[u8]>,
        mut meta: FavoriteImageMeta,
    ) -> anyhow::Result<PageFavoriteOutcome> {
        let context = meta
            .source_comic_id
            .as_ref()
            .zip(meta.source_chapter_id.as_ref());
        let fetched;
        let bytes = if let Some(bytes) = source_bytes {
            bytes
        } else {
            fetched = reader
                .read_page_bytes_any(location, context)
                .map_err(anyhow::Error::msg)?;
            &fetched
        };
        if let Self::Remove(id) = self {
            // A page index can point to different bytes after a chapter is edited.
            if id.0 != content_hash_hex(bytes) {
                return Ok(PageFavoriteOutcome::ContentChanged);
            }
            db.remove_favorite_image(&id)?;
            return Ok(PageFavoriteOutcome::Removed(id));
        }
        (meta.width, meta.height) = if let Some(size) = dimensions {
            size
        } else {
            let decoded = koma_imaging::decode_bgra8(bytes)?;
            (decoded.width, decoded.height)
        };
        let image = db.save_favorite_image(bytes, extension(location), meta)?;
        Ok(PageFavoriteOutcome::Saved(image))
    }
}

fn matches_page(image: &FavoriteImage, page: &PageId) -> bool {
    image.source_page_index == Some(page.index)
        && image.source_chapter_id.as_ref() == Some(&page.chapter_id)
        && image.source_comic_id.as_ref() == Some(&page.comic_id)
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

    fn page_favorite_status(
        &self,
        page: &PageId,
        location: &PageLocation,
    ) -> (Option<FavoriteImageId>, bool) {
        let mut busy = self.persistence.saving.contains(page);
        let content_id = self
            .media
            .get(location)
            .and_then(|result| result.as_ref().ok())
            .and_then(|rendered| rendered.content_id.as_ref());
        let Some(actual_id) = content_id else {
            for image in self
                .favorite_images
                .iter()
                .filter(|image| matches_page(image, page))
            {
                busy |= self.persistence.removing.contains(&image.id);
            }
            return (None, busy);
        };
        let mut saved = None;
        for image in self
            .favorite_images
            .iter()
            .filter(|image| matches_page(image, page) && &image.id == actual_id)
        {
            saved = Some(image.id.clone());
            busy |= self.persistence.removing.contains(&image.id);
        }
        (saved, busy)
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

    pub(super) fn page_hint(&mut self, page: &PageId, text: &'static str, cx: &mut Context<Self>) {
        let Some(reader) = &mut self.reader else {
            return;
        };
        if reader.page_id_at(page.index) != *page {
            return;
        }
        let timer = cx.background_executor().timer(Duration::from_millis(1600));
        reader.hint = Some((
            text,
            cx.spawn(async move |shell, cx| {
                timer.await;
                if let Err(error) = shell.update(cx, |shell, cx| {
                    if let Some(reader) = &mut shell.reader {
                        reader.hint = None;
                        cx.notify();
                    }
                }) {
                    eprintln!("Dismissing page status: {error}");
                }
            }),
        ));
        cx.notify();
    }

    fn page_menu(&self, index: usize, position: Point<Pixels>) -> ContextMenu {
        let menu = ContextMenu::new(position);
        let Some(reader) = &self.reader else {
            return menu;
        };
        let Some(target) = reader.pages.get(index) else {
            return menu;
        };
        let page = reader.page_id_at(index);
        let (saved_id, busy) = self.page_favorite_status(&page, &target.location);
        if busy {
            menu.disabled_item("正在更新收藏…")
        } else if let Some(id) = saved_id {
            menu.item("取消收藏此页", move |shell, _, cx| {
                shell.update_reader_page(index, PageFavoriteAction::Remove(id.clone()), cx);
            })
        } else {
            menu.item("收藏此页", move |shell, _, cx| {
                shell.update_reader_page(index, PageFavoriteAction::Save, cx);
            })
        }
    }

    fn update_reader_page(
        &mut self,
        index: usize,
        action: PageFavoriteAction,
        cx: &mut Context<Self>,
    ) {
        let Some(reader) = &self.reader else { return };
        let Some(target) = reader.pages.get(index) else {
            return;
        };
        let page = reader.page_id_at(index);
        let location = target.location.clone();
        let (_, busy) = self.page_favorite_status(&page, &location);
        if busy {
            return;
        }
        let image = self
            .media
            .get(&location)
            .and_then(|result| result.as_ref().ok());
        let (dimensions, source_bytes) = if matches!(location, PageLocation::RemoteUrl { .. }) {
            if self
                .media
                .mounted_remote(&location, &page.comic_id, &page.chapter_id)
            {
                let Some(image) = image else {
                    self.page_hint(&page, "当前页尚未加载完成", cx);
                    return;
                };
                (Some(image.original_size), image.source_bytes.clone())
            } else {
                (None, None)
            }
        } else {
            (image.map(|image| image.original_size), None)
        };
        self.persistence.saving.insert(page.clone());
        cx.notify();
        let reader = self.media.page_reader();
        let meta = FavoriteImageMeta {
            source_comic_id: Some(page.comic_id.clone()),
            source_chapter_id: Some(page.chapter_id.clone()),
            source_page_index: Some(page.index),
            source_comic_title: self.detail.as_ref().map(|d| d.summary.title.clone()),
            added_at_unix: timestamp(),
            ..FavoriteImageMeta::default()
        };
        self.write_db(
            cx,
            "更新画页收藏",
            move |db| {
                action.apply(
                    db,
                    &reader,
                    &location,
                    dimensions,
                    source_bytes.as_deref(),
                    meta,
                )
            },
            move |shell, outcome, cx| {
                shell.persistence.saving.remove(&page);
                let hint = match outcome {
                    None => return,
                    Some(PageFavoriteOutcome::ContentChanged) => "当前页内容已变化，保留原收藏",
                    Some(PageFavoriteOutcome::Removed(id)) => {
                        shell.forget_image(&id);
                        "已取消收藏"
                    }
                    Some(PageFavoriteOutcome::Saved(image)) => {
                        // Identical bytes retain the first source and original metadata.
                        let hint = if matches_page(&image, &page) {
                            "已收藏此页"
                        } else {
                            "相同画页已收藏"
                        };
                        if !shell
                            .favorite_images
                            .iter()
                            .any(|saved| saved.id == image.id)
                        {
                            shell.favorite_images.insert(0, image);
                            if let Some(index) = &mut shell.gallery.lightbox {
                                *index += 1;
                            }
                        }
                        hint
                    }
                };
                shell.page_hint(&page, hint, cx);
            },
        );
    }

    fn reader_neighbors(&self) -> [Option<&ChapterId>; 2] {
        match (self.history.current(), &self.detail) {
            (
                Route::Reader {
                    comic_id,
                    chapter_id,
                },
                Some(detail),
            ) if *comic_id == detail.summary.id => adjacent_chapters(&detail.chapters, chapter_id),
            _ => [None, None],
        }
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
        view.height = (view.height - 36.).max(1.);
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
                if let Some(reader) = &mut shell.reader {
                    reader.wheel(event);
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

    fn toggle_drawer(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(reader) = &mut self.reader else {
            return;
        };
        reader.toggle_drawer();
        if !reader.drawer_open {
            self.media.reader_thumbnails(None, &[], window, cx);
        }
        window.focus(&self.focus_handle(), cx);
        cx.notify();
    }

    fn jump_to_page(&mut self, index: usize, cx: &mut Context<Self>) {
        if let Some(reader) = &mut self.reader {
            reader.jump_to(index);
            self.schedule_progress(cx);
            cx.notify();
        }
    }

    fn scrub(&mut self, x: Pixels, cx: &mut Context<Self>) {
        let Some(reader) = &self.reader else { return };
        if !reader.scrubber_dragging {
            return;
        }
        let bounds = reader.scrubber_bounds.get();
        let fraction = f32::from(x - bounds.origin.x) / f32::from(bounds.size.width).max(1.);
        let index = page_from_fraction(fraction, reader.pages.len());
        if index != reader.state.current_page() || reader.fraction > 0. {
            self.jump_to_page(index, cx);
        }
    }

    fn edit_page(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(reader) = &self.reader else { return };
        let text = format!("{:02}", reader.state.current_page() + 1);
        self.page_input.update(cx, |field, cx| {
            field.set_text(text, cx);
            field.focus_and_select_all(window, cx);
        });
        cx.notify();
    }

    fn submit_page(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        window.focus(&self.focus_handle(), cx);
        if let Some(reader) = &self.reader
            && let Some(index) = page_index(&self.page_input.read(cx).text, reader.pages.len())
        {
            self.jump_to_page(index, cx);
        }
        cx.notify();
    }

    fn page_control(
        &self,
        reader: &ReaderView,
        palette: ThemePalette,
        editing: bool,
        window: Option<&Window>,
        cx: &Context<Self>,
    ) -> Div {
        let width = px(46.);
        let row = pages::mono(&self.settings)
            .flex()
            .w_full()
            .items_center()
            .justify_center()
            .h(CONTROL_HEIGHT)
            .gap(px(6.))
            .child(div().child("第"));
        let row = if editing {
            row.child(
                input::field(&self.page_input, "", palette, window, cx, Self::submit_page)
                    .flex_none()
                    .min_w_0()
                    .w(width)
                    .justify_center()
                    .h(CONTROL_HEIGHT)
                    .px(px(4.))
                    .text_size(rems(TEXT_CONTROL))
                    .on_mouse_down_out(cx.listener(|shell, _, window, cx| {
                        window.focus(&shell.focus_handle(), cx);
                    })),
            )
        } else {
            let label = format!("{:02}", reader.state.current_page() + 1);
            row.child(
                button(
                    "edit-page",
                    format!("编辑当前页，第 {label} 页"),
                    palette,
                    true,
                    cx.listener(|shell, _, window, cx| shell.edit_page(window, cx)),
                )
                .h(CONTROL_HEIGHT)
                .w(width)
                .justify_center()
                .child(label),
            )
        };
        row.child(div().child(format!("/ {:02} 页", reader.pages.len())))
    }

    fn scrubber(
        &self,
        reader: &ReaderView,
        palette: ThemePalette,
        editing: bool,
        window: Option<&Window>,
        cx: &Context<Self>,
    ) -> Div {
        let bounds = reader.scrubber_bounds.clone();
        let fraction =
            reader.state.current_page() as f32 / reader.pages.len().saturating_sub(1).max(1) as f32;
        let moved = cx.listener(|shell, event: &MouseMoveEvent, _, cx| {
            shell.scrub(event.position.x, cx);
        });
        let released = cx.listener(|shell, event: &MouseUpEvent, _, cx| {
            shell.scrub(event.position.x, cx);
            if let Some(reader) = &mut shell.reader {
                reader.scrubber_dragging = false;
            }
        });
        div()
            .flex()
            .flex_col()
            .flex_none()
            .px(px(18.))
            .pt(px(14.))
            .pb(px(8.))
            .child(self.page_control(reader, palette, editing, window, cx))
            .child(
                div()
                    .h(px(24.))
                    .flex()
                    .items_center()
                    .cursor_pointer()
                    .on_mouse_down(
                        MouseButton::Left,
                        cx.listener(|shell, event: &MouseDownEvent, _, cx| {
                            if let Some(reader) = &mut shell.reader {
                                reader.scrubber_dragging = true;
                                shell.scrub(event.position.x, cx);
                                cx.stop_propagation();
                            }
                        }),
                    )
                    .child(
                        div()
                            .w_full()
                            .h(px(3.))
                            .rounded_full()
                            .bg(palette.surface)
                            .child(
                                div()
                                    .h_full()
                                    .w(relative(fraction))
                                    .rounded_full()
                                    .bg(palette.accent),
                            ),
                    )
                    .child(
                        div()
                            .absolute()
                            .left(relative(fraction))
                            .ml(px(-5.))
                            .top(px(7.))
                            .size(px(10.))
                            .rounded_full()
                            .bg(palette.accent),
                    )
                    .child(
                        canvas(
                            move |area, _, _| bounds.set(area),
                            move |_, (), window, _| {
                                window.on_mouse_event(
                                    move |event: &MouseMoveEvent, phase, window, cx| {
                                        if phase.capture() && event.dragging() {
                                            moved(event, window, cx);
                                        }
                                    },
                                );
                                window.on_mouse_event(
                                    move |event: &MouseUpEvent, phase, window, cx| {
                                        if phase.capture() && event.button == MouseButton::Left {
                                            released(event, window, cx);
                                        }
                                    },
                                );
                            },
                        )
                        .absolute()
                        .size_full(),
                    ),
            )
    }

    fn thumbnail(
        &self,
        reader: &ReaderView,
        index: usize,
        palette: ThemePalette,
        cx: &Context<Self>,
    ) -> gpui::Stateful<Div> {
        let current = reader.state.current_page() == index;
        let mut card = div()
            .flex_none()
            .size(px(188.))
            .rounded(px(8.))
            .bg(palette.surface)
            .overflow_hidden()
            .border_2()
            .border_color(if current {
                palette.accent
            } else {
                palette.surface
            });
        if let Some(Ok(page)) = self.media.get_thumb(&reader.pages[index].location) {
            // Tall full-resolution pages may span multiple textures.
            card = if let [tile] = page.tiles.as_slice() {
                card.child(
                    img(ImageSource::Render(tile.clone()))
                        .size_full()
                        .object_fit(ObjectFit::Contain),
                )
            } else {
                let dims = fitted(size(184., 184.), page.width as f32 / page.height as f32, 1.);
                card.flex()
                    .items_center()
                    .justify_center()
                    .child(page.paint(div().w(px(dims.width)).h(px(dims.height)), px(dims.height)))
            };
        }
        button(
            ("reader-thumb", index),
            format!("跳到第 {} 页", index + 1),
            palette,
            true,
            cx.listener(move |shell, _, _, cx| shell.jump_to_page(index, cx)),
        )
        .aria_selected(current)
        .w_full()
        .h(px(224.))
        .rounded(px(10.))
        .flex_col()
        .justify_center()
        .gap(px(4.))
        .child(card)
        .child(
            pages::mono(&self.settings)
                .line_height(px(20.))
                .text_color(if current { palette.ink } else { palette.muted })
                .child(format!("{:02}", index + 1)),
        )
    }

    fn reader_drawer(
        &self,
        palette: ThemePalette,
        editing: bool,
        window: Option<&Window>,
        cx: &Context<Self>,
    ) -> Div {
        let Some(reader) = &self.reader else {
            return div();
        };
        let list = uniform_list(
            "reader-thumbs",
            reader.pages.len(),
            cx.processor(move |shell, range: Range<usize>, _, cx| {
                let Some(reader) = &shell.reader else {
                    return Vec::new();
                };
                reader.thumb_range.set(range.clone());
                range
                    .map(|index| shell.thumbnail(reader, index, palette, cx))
                    .collect()
            }),
        )
        .track_scroll(&reader.thumb_scroll)
        .w_full()
        .flex_1()
        .min_h_0();
        div()
            .absolute()
            .top_0()
            .bottom_0()
            .left_0()
            .flex()
            .flex_col()
            .w(px(DRAWER_WIDTH))
            .bg(palette.paper)
            .border_r_1()
            .border_color(palette.rule)
            .shadow(vec![
                BoxShadow::new(px(4.), px(0.), palette.shadow.into()).blur_radius(px(8.)),
            ])
            .occlude()
            .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
            .on_scroll(|_, _, cx| cx.stop_propagation())
            .child(self.scrubber(reader, palette, editing, window, cx))
            .child(list)
            .child(uniform_scrollbar(
                "thumbnail-scrollbar",
                &reader.thumb_scroll,
                palette,
            ))
            // uniform_list also invokes the renderer to measure one row. Only
            // its final, prepainted range represents the visible viewport.
            .on_children_prepainted(cx.processor(|shell, _, window, cx| {
                if let Some(reader) = &mut shell.reader
                    && reader.drawer_open
                {
                    let visible = reader.thumb_range.take();
                    if !reader.request_thumbnails(&visible, shell.media.pipeline_gen) {
                        return;
                    }
                    let overscan = reader.thumbnail_window(&visible);
                    // Request on-screen rows before either margin.
                    let locations = visible
                        .clone()
                        .chain(overscan.filter(|i| !visible.contains(i)))
                        .map(|i| (&reader.pages[i].location, visible.contains(&i)))
                        .collect::<Vec<_>>();
                    shell
                        .media
                        .reader_thumbnails(reader.remote_context(), &locations, window, cx);
                }
            }))
    }

    fn edit_zoom(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(reader) = &self.reader else { return };
        let text = format!("{:.0}", reader.state.zoom() * 100.);
        self.zoom_input.update(cx, |field, cx| {
            field.set_text(text, cx);
            field.focus_and_select_all(window, cx);
        });
        cx.notify();
    }

    fn submit_zoom(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        window.focus(&self.focus_handle(), cx);
        if let Some(zoom) = parse_zoom_percent(&self.zoom_input.read(cx).text) {
            self.reader_command(Command::SetZoom(zoom), window, cx);
        }
        cx.notify();
    }

    pub(super) fn reader_hud(
        &self,
        palette: ThemePalette,
        window: Option<&Window>,
        cx: &Context<Self>,
    ) -> Div {
        let neighbors = self.reader_neighbors();
        let bar = div()
            .flex()
            .flex_1()
            .min_w_0()
            .h_full()
            .items_center()
            .gap(px(4.))
            .mr(px(6.))
            .text_size(rems(TEXT_CONTROL))
            .child(
                button(
                    "reader-back",
                    "返回",
                    palette,
                    true,
                    cx.listener(|shell, _, window, cx| shell.back(window, cx)),
                )
                .h(CONTROL_HEIGHT)
                .px(px(10.))
                .child("← 返回"),
            )
            .when_some(self.reader.as_ref(), |bar, reader| {
                bar.child(
                    button(
                        "reader-pages",
                        if reader.drawer_open {
                            "关闭页面预览".to_owned()
                        } else {
                            format!("页面预览 {}", reader.page_label())
                        },
                        palette,
                        true,
                        cx.listener(|shell, _, window, cx| shell.toggle_drawer(window, cx)),
                    )
                    .aria_selected(reader.drawer_open)
                    .h(CONTROL_HEIGHT)
                    .px(px(10.))
                    .when(reader.drawer_open, |el| el.bg(palette.hover))
                    .child(if reader.drawer_open {
                        div().child("关闭")
                    } else {
                        pages::mono(&self.settings).child(reader.page_label())
                    }),
                )
                .children(
                    ["上一章", "下一章"].into_iter().zip(neighbors).filter_map(
                        |(label, chapter)| {
                            let chapter = chapter?.clone();
                            Some(
                                button(
                                    label,
                                    label,
                                    palette,
                                    true,
                                    cx.listener(move |shell, _, window, cx| {
                                        if shell.history.replace_chapter(chapter.clone()) {
                                            shell.activate(window, cx);
                                        }
                                    }),
                                )
                                .debug_selector(move || label.into())
                                .h(CONTROL_HEIGHT)
                                .px(px(10.))
                                .child(label),
                            )
                        },
                    ),
                )
            })
            .child(
                div()
                    .flex_1()
                    .h_full()
                    .window_control_area(WindowControlArea::Drag),
            );
        let Some(reader) = &self.reader else {
            return bar;
        };
        let state = &reader.state;
        let mode = reader.mode();
        let picker = self.mode_picker(super::mode_picker::Target::Reader, mode, palette, cx);
        let zoom = |label: &'static str, command| {
            button(
                label,
                label,
                palette,
                true,
                cx.listener(move |shell, _, window, cx| {
                    shell.reader_command(command, window, cx);
                }),
            )
            .h_full()
            .justify_center()
        };
        let editing_zoom = window.is_some_and(|w| self.zoom_input.read(cx).is_focused(w));
        let zoom_width = px(52.);
        let zoom_value = if editing_zoom {
            input::field(&self.zoom_input, "", palette, window, cx, Self::submit_zoom)
                .flex_none()
                .min_w_0()
                .w(zoom_width)
                .justify_center()
                .h_full()
                .px(px(4.))
                .text_size(rems(TEXT_CONTROL))
                .on_mouse_down_out(cx.listener(|shell, _, window, cx| {
                    window.focus(&shell.focus_handle(), cx);
                }))
                .into_any_element()
        } else {
            let percent = format!("{:.0}%", state.zoom() * 100.);
            button(
                "edit-zoom",
                format!("编辑缩放比例，{percent}"),
                palette,
                true,
                cx.listener(|shell, _, window, cx| shell.edit_zoom(window, cx)),
            )
            .h_full()
            .min_w(zoom_width)
            .justify_center()
            .child(pages::mono(&self.settings).child(percent))
            .into_any_element()
        };
        let path = match reader.direction {
            ReadingDirection::Ltr => "M4 4v16 M8 12h13 M15 6l6 6-6 6",
            ReadingDirection::Rtl => "M20 4v16 M16 12H3 M9 6l-6 6 6 6",
        };
        let flip = button(
            "toggle-reading-direction",
            format!("阅读方向：{}", reader.direction.label()),
            palette,
            true,
            cx.listener(|shell, _, window, cx| {
                window.focus(&shell.focus_handle(), cx);
                shell.toggle_direction(cx);
            }),
        )
        .h(CONTROL_HEIGHT)
        .w(CONTROL_HEIGHT)
        .justify_center()
        .debug_selector(|| "direction".into())
        .child(crate::ui::icon(path, palette.ink, 18.));
        bar.child(picker).child(flip).child(
            pages::track()
                .child(zoom("缩小", Command::Out).w(CONTROL_HEIGHT).child("−"))
                .child(zoom_value)
                .child(zoom("放大", Command::In).w(CONTROL_HEIGHT).child("+")),
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use koma_core::{PageLocation, SourceId};

    fn page(index: usize) -> PageRef {
        PageRef {
            index,
            location: PageLocation::LocalFile {
                path: format!("{index}.jpg"),
            },
            width: Some(400),
            height: Some(800),
        }
    }

    fn reader(count: usize, mode: ReadingMode) -> ReaderView {
        reader_at(count, mode, (0, 0.))
    }

    fn reader_at(count: usize, mode: ReadingMode, position: (usize, f32)) -> ReaderView {
        ReaderView::new(
            ComicId {
                source_id: SourceId::local(),
                raw_id: "demo".into(),
            },
            ChapterId("volume".into()),
            (0..count).map(page).collect(),
            mode,
            position,
        )
    }

    #[test]
    fn neighbors_follow_source_order_without_crossing_groups() {
        let mut chapters = ["a", "b", "c", "d", "e"].map(|id| Chapter {
            id: ChapterId(id.into()),
            title: id.into(),
            group: None,
            order: 0,
            page_count: None,
            is_downloaded: false,
        });
        let [first, second, third, fourth, last] = chapters.each_ref().map(|ch| ch.id.clone());
        assert_eq!(adjacent_chapters(&chapters, &first), [None, Some(&second)]);
        assert_eq!(
            adjacent_chapters(&chapters, &third),
            [Some(&second), Some(&fourth)]
        );
        assert_eq!(adjacent_chapters(&chapters, &last), [Some(&fourth), None]);
        chapters[1].group = Some("extra".into());
        chapters[3].group = Some("extra".into());
        assert_eq!(adjacent_chapters(&chapters, &second), [None, Some(&fourth)]);
        assert_eq!(adjacent_chapters(&chapters, &fourth), [Some(&second), None]);
        assert_eq!(
            adjacent_chapters(&chapters, &third),
            [Some(&first), Some(&last)]
        );
        assert_eq!(adjacent_chapters(&chapters[..1], &first), [None, None]);
        assert_eq!(adjacent_chapters(&chapters[..1], &second), [None, None]);
    }

    #[test]
    fn comic_navigation_leaves_the_drawer_at_its_own_scroll_position() {
        let mut reader = reader(100, ReadingMode::VerticalContinuous);
        reader.toggle_drawer();
        reader.thumb_scroll.0.borrow_mut().deferred_scroll_to_item = None;
        reader.command(Command::Last);
        reader.jump_to(22);
        reader.strip = Strip::layout(&reader.pages, 400., false);
        reader.follow_offset(reader.strip.edges[42]);
        assert_eq!(reader.state.current_page(), 42);
        assert!(
            reader
                .thumb_scroll
                .0
                .borrow()
                .deferred_scroll_to_item
                .is_none()
        );
        reader.toggle_drawer();
        reader.toggle_drawer();
        let target = reader.thumb_scroll.0.borrow().deferred_scroll_to_item;
        assert!(target.is_some_and(|item| item.item_index == 42
            && item.strategy == ScrollStrategy::Center
            && item.scroll_strict));
    }

    #[test]
    fn page_input_accepts_positive_numbers_and_clamps_to_last_page() {
        assert_eq!(page_index("1", 24), Some(0));
        assert_eq!(page_index(" 008 ", 24), Some(7));
        assert_eq!(page_index("999", 24), Some(23));
        assert_eq!(page_index("8", 0), None);
        for invalid in ["", "0", " -1", "八", "1.5", "25a"] {
            assert_eq!(page_index(invalid, 24), None);
        }
    }

    #[test]
    fn scrubber_clamps_to_valid_pages_and_rounds_to_nearest() {
        for fraction in [-2., 0., 0.5, 1., 3.] {
            assert_eq!(page_from_fraction(fraction, 0), 0);
            assert_eq!(page_from_fraction(fraction, 1), 0);
        }
        for (fraction, page) in [
            (-1., 0),
            (0., 0),
            (0.24, 0),
            (0.25, 1),
            (0.5, 1),
            (1., 2),
            (1.2, 2),
        ] {
            assert_eq!(page_from_fraction(fraction, 3), page);
        }
    }

    #[test]
    fn paged_click_has_inclusive_dead_middle_in_both_directions() {
        for left in [0., DRAWER_WIDTH] {
            for dir in [ReadingDirection::Ltr, ReadingDirection::Rtl] {
                for x in [300., 450., 600.] {
                    assert_eq!(page_turn(left + x, left, 900., dir), None);
                }
                let (prev, next) = if dir == ReadingDirection::Ltr {
                    (Command::Previous, Command::Next)
                } else {
                    (Command::Next, Command::Previous)
                };
                assert_eq!(page_turn(left + 299., left, 900., dir), Some(prev));
                assert_eq!(page_turn(left + 601., left, 900., dir), Some(next));
            }
        }
    }

    #[cfg(debug_assertions)]
    #[gpui::test]
    fn reader_hud_only_renders_available_chapter_buttons(cx: &mut gpui::TestAppContext) {
        use koma_core::{ComicDetail, ComicSummary};
        use koma_storage::{AppPaths, ConfigStore};

        let Ok(root) = tempfile::tempdir() else {
            panic!("temp dir")
        };
        let paths = AppPaths::under_root(root.path());
        let (shell, cx) = cx.add_window_view(|_, cx| {
            let mut shell = AppShell::new(
                koma_core::AppConfig::default(),
                ConfigStore::new(paths.config_file()),
                &paths,
                cx,
            );
            shell.persistence.pending = None;
            shell
        });
        for (count, current, expected) in [
            (3, 0, [false, true]),
            (3, 1, [true, true]),
            (3, 2, [true, false]),
            (1, 0, [false, false]),
        ] {
            shell.update(cx, |s, cx| {
                let id = ComicId {
                    source_id: SourceId::local(),
                    raw_id: "book".into(),
                };
                let chapter_id = ChapterId(current.to_string());
                s.reader = Some(ReaderView::new(
                    id.clone(),
                    chapter_id.clone(),
                    vec![page(0)],
                    ReadingMode::HorizontalPaged,
                    (0, 0.),
                ));
                s.history.navigate(Route::Reader {
                    comic_id: id.clone(),
                    chapter_id,
                });
                s.detail = Some(ComicDetail {
                    summary: ComicSummary {
                        id,
                        title: "Book".into(),
                        subtitle: None,
                        cover: None,
                        tags: vec![],
                    },
                    description: None,
                    authors: vec![],
                    chapters: (0..count)
                        .map(|order| Chapter {
                            id: ChapterId(order.to_string()),
                            title: order.to_string(),
                            order,
                            group: None,
                            page_count: Some(1),
                            is_downloaded: true,
                        })
                        .collect(),
                });
                assert_eq!(s.reader_neighbors().map(|id| id.is_some()), expected);
                cx.notify();
            });
            cx.run_until_parked();
            assert_eq!(
                ["上一章", "下一章"].map(|label| cx.debug_bounds(label).is_some()),
                expected
            );
        }
    }

    #[cfg(debug_assertions)]
    #[gpui::test]
    fn mode_menu_blocks_reader_shortcuts(cx: &mut gpui::TestAppContext) {
        use koma_storage::{AppPaths, ConfigStore};
        let Ok(root) = tempfile::tempdir() else {
            panic!("temp dir")
        };
        let paths = AppPaths::under_root(root.path());
        let (shell, cx) = cx.add_window_view(|window, cx| {
            let mut shell = AppShell::new(
                koma_core::AppConfig::default(),
                ConfigStore::new(paths.config_file()),
                &paths,
                cx,
            );
            shell.persistence.pending = None;
            let view = reader(5, ReadingMode::HorizontalPaged);
            let page = view.page_id();
            shell.history.navigate(Route::Reader {
                comic_id: page.comic_id,
                chapter_id: page.chapter_id,
            });
            shell.reader = Some(view);
            window.focus(&shell.focus_handle(), cx);
            shell
        });
        let Some(button) = cx.debug_bounds("reading-mode") else {
            panic!("mode trigger")
        };
        cx.simulate_click(button.center(), gpui::Modifiers::none());
        for key in ["right", "space", "=", "-"] {
            cx.simulate_keystrokes(key);
            shell.read_with(cx, |s, _| {
                assert!(s.mode_menu != crate::views::mode_picker::ModeMenu::Closed);
                let Some(view) = &s.reader else {
                    panic!("reader")
                };
                assert_eq!(view.state.current_page(), 0);
                assert!((view.state.zoom() - 1.).abs() < f32::EPSILON);
            });
        }
        cx.simulate_keystrokes("escape right");
        assert!(shell.read_with(cx, |s, _| {
            s.reader
                .as_ref()
                .is_some_and(|v| v.state.current_page() == 1)
        }));
    }

    #[test]
    fn fractional_rtl_jump_stays_exact_across_renders_resize_and_zoom() {
        let mut view = reader(10, ReadingMode::HorizontalContinuous);
        for page in &mut view.pages {
            page.width = Some(800);
            page.height = Some(1120);
        }
        view.set_direction(ReadingDirection::Rtl);
        view.jump_to(2);
        for (width, height, zoom) in [(1280., 684., 1.), (1024., 717., 1.), (1024., 717., 1.3)] {
            view.command(Command::SetZoom(zoom));
            for _ in 0..5 {
                view.layout_strip(size(width, height), false);
                assert_eq!(view.strip.page_at(view.strip.edges[2] - 0.01), 2);
                view.scroll_strip(view.scroll.offset());
                assert_eq!(view.state.current_page(), 2);
                assert_eq!(view.fraction.to_bits(), 0);
            }
        }
    }

    #[test]
    fn horizontal_rtl_mirrors_offsets_but_preserves_logical_ranges_and_fraction() {
        let mut r = reader(30, ReadingMode::HorizontalContinuous);
        r.set_direction(ReadingDirection::Rtl);
        let view = size(500., 200.);
        assert_eq!(r.layout_strip(view, false), 0..7);
        assert_eq!(r.scroll.offset().x, px(-2500.));
        r.command(horizontal_turn(false, r.direction));
        r.layout_strip(view, false);
        assert_eq!(r.scroll.offset().x, px(-2400.));
        r.scroll_strip(point(px(-1950.), px(0.)));
        assert_eq!(r.state.current_page(), 5);
        assert!((r.fraction - 0.5).abs() < 0.001);
        r.pages[5].width = Some(800);
        assert_eq!(r.layout_strip(view, true), 3..12);
        assert_eq!(r.scroll.offset().x, px(-2000.));
        r.layout_strip(size(600., 200.), false);
        assert_eq!(r.scroll.offset().x, px(-1900.));
        r.jump_to(10);
        r.layout_strip(view, false);
        assert_eq!(r.scroll.offset().x, px(-1500.));
        r.set_direction(ReadingDirection::Ltr);
        r.layout_strip(view, false);
        assert_eq!(r.scroll.offset().x, px(-1100.));
        assert_eq!(r.state.current_page(), 10);
    }

    #[test]
    fn paged_wheel_only_mirrors_the_horizontal_axis() {
        for mode in [ReadingMode::HorizontalPaged, ReadingMode::VerticalPaged] {
            let mut r = reader(4, mode);
            r.set_direction(ReadingDirection::Rtl);
            for (x, y, index) in [(0., -1., 1), (1., 0., 2), (-1., 0., 1), (0., 1., 0)] {
                r.wheel(&ScrollEvent {
                    delta: ScrollDelta::Lines(point(x, y)),
                    ..ScrollEvent::default()
                });
                assert_eq!(r.state.current_page(), index);
            }
        }
    }

    #[test]
    fn stationary_drawer_reissues_requests_after_pipeline_changes() {
        gpui_platform::headless().run(move |cx| {
            let mut media = crate::media::MediaWindow::new(16, None, None);
            let mut view = reader_at(20, ReadingMode::VerticalContinuous, (1, 0.0));
            view.toggle_drawer();
            let visible = 0..5;
            assert!(view.request_thumbnails(&visible, media.pipeline_gen));
            assert!(!view.request_thumbnails(&visible, media.pipeline_gen));
            media.reset(16, cx);
            assert!(view.request_thumbnails(&visible, media.pipeline_gen));
            media.set_sources(None, None, 32, cx);
            assert!(view.request_thumbnails(&visible, media.pipeline_gen));
            media.invalidate_source(&koma_core::SourceId("demo".into()), cx);
            assert!(view.request_thumbnails(&visible, media.pipeline_gen));
            cx.quit();
        });
    }

    #[test]
    fn drawer_centers_current_page_and_limits_overscan() {
        let mut reader = reader_at(100, ReadingMode::VerticalContinuous, (77, 0.4));
        assert!(!reader.drawer_open);
        reader.toggle_drawer();
        assert!(reader.drawer_open);
        assert!(reader.request_thumbnails(&(0..5), 0));
        assert!(!reader.request_thumbnails(&(0..5), 0));
        assert!(reader.request_thumbnails(&(0..5), 1));
        assert!(!reader.request_thumbnails(&(0..5), 1));
        assert!(reader.request_thumbnails(&(1..6), 1));
        let target = reader.thumb_scroll.0.borrow().deferred_scroll_to_item;
        assert!(target.is_some_and(|item| {
            item.item_index == 77 && item.strategy == ScrollStrategy::Center && item.scroll_strict
        }));
        for (visible, expected) in [
            (0..0, 0..0),
            (0..3, 0..5),
            (75..79, 73..81),
            (98..100, 96..100),
        ] {
            assert_eq!(reader.thumbnail_window(&visible), expected);
        }
        reader.jump_to(96);
        assert_eq!(reader.pending_target, Some(96));
        assert!(reader.fraction.abs() < f32::EPSILON);
        reader.scrubber_dragging = true;
        reader.toggle_drawer();
        assert!(!reader.drawer_open && !reader.scrubber_dragging);
        assert!(reader.requested_thumbs.is_none());
    }

    #[test]
    fn headless_page_menu_targets_the_clicked_page_and_checks_its_hash() -> anyhow::Result<()> {
        use koma_core::AppConfig;
        use koma_storage::{AppPaths, ConfigStore};

        let root = std::env::temp_dir().join(format!("koma-page-menu-{}", std::process::id()));
        let paths = AppPaths::under_root(&root);
        paths.ensure_all()?;
        let path = root.join("target.png");
        image::RgbaImage::new(3, 2).save(&path)?;
        let location = PageLocation::LocalFile {
            path: path.to_string_lossy().into_owned(),
        };
        let mut view = reader(3, ReadingMode::VerticalContinuous);
        view.pages[1].location = location.clone();
        let target = view.page_id_at(1);
        assert_ne!(target, view.page_id());
        gpui_platform::headless().run(move |cx| {
            let store = ConfigStore::new(paths.config_file());
            let shell = cx.new(|cx| AppShell::new(AppConfig::default(), store, &paths, cx));
            cx.spawn(async move |cx| {
                if let Some(startup) = shell.update(cx, |s, _| s.persistence.pending.take()) {
                    startup.await;
                }
                let save = shell.update(cx, |s, cx| {
                    s.reader = Some(view);
                    s.media.mount_local_page(location.clone());
                    assert_eq!(s.page_menu(1, Point::default()).labels(), ["收藏此页"]);
                    s.update_reader_page(1, PageFavoriteAction::Save, cx);
                    s.update_reader_page(1, PageFavoriteAction::Save, cx);
                    assert!(s.persistence.saving.contains(&target));
                    s.persistence.pending.take()
                });
                if let Some(save) = save {
                    save.await;
                }
                let remove = shell.update(cx, |s, cx| {
                    assert_eq!(s.favorite_images.len(), 1);
                    assert!(matches_page(&s.favorite_images[0], &target));
                    assert_eq!(s.page_menu(0, Point::default()).labels(), ["收藏此页"]);
                    assert_eq!(s.page_menu(1, Point::default()).labels(), ["取消收藏此页"]);
                    let original = s.favorite_images[0].id.clone();
                    s.favorite_images[0].id = FavoriteImageId("old-content".into());
                    assert!(s.page_favorite_status(&target, &location).0.is_none());
                    s.favorite_images[0].id.clone_from(&original);
                    assert!(
                        s.reader
                            .as_ref()
                            .is_some_and(|r| r.page_id().index == 0 && r.hint.is_some())
                    );
                    s.update_reader_page(1, PageFavoriteAction::Remove(original), cx);
                    s.persistence.pending.take()
                });
                if let Some(remove) = remove {
                    remove.await;
                }
                shell.update(cx, |s, _| assert_eq!(s.favorite_images, []));
                shell.update(cx, AppShell::close_services).await;
                cx.update(|cx| cx.quit());
            })
            .detach();
        });
        std::fs::remove_dir_all(root)?;
        Ok(())
    }

    #[test]
    fn headless_reader_toolbar_and_open_drawer_render_in_every_mode() -> anyhow::Result<()> {
        use koma_core::{AppConfig, ThemeMode};
        use koma_storage::{AppPaths, ConfigStore};

        let root = std::env::temp_dir().join(format!("koma-reader-render-{}", std::process::id()));
        let paths = AppPaths::under_root(&root);
        paths.ensure_all()?;
        gpui_platform::headless().run(move |cx| {
            let store = ConfigStore::new(paths.config_file());
            let shell = cx.new(|cx| AppShell::new(AppConfig::default(), store, &paths, cx));
            shell.update(cx, |shell, cx| {
                for palette in [ThemeMode::Light, ThemeMode::Dark].map(ThemePalette::from) {
                    for mode in ReadingMode::ALL {
                        let view = reader_at(24, mode, (7, 0.));
                        assert_eq!(view.page_label(), "08 / 24");
                        shell.reader = Some(view);
                        for menu in crate::views::mode_picker::ModeMenu::STATES {
                            shell.mode_menu = menu;
                            let _ = shell.reader_hud(palette, None, cx);
                        }
                        shell.dismiss_overlays();
                        assert!(shell.mode_menu == crate::views::mode_picker::ModeMenu::Closed);
                        let Some(view) = &mut shell.reader else {
                            panic!("missing reader")
                        };
                        view.toggle_drawer();
                        view.scrubber_dragging = true;
                        let _ = shell.reader_hud(palette, None, cx);
                        let _ = shell.reader_drawer(palette, false, None, cx);
                        let _ = shell.reader_drawer(palette, true, None, cx);
                        // Windows headless has no native window to drive uniform_list.
                        // Build both selected and unselected rows just as the list does.
                        let Some(view) = &shell.reader else {
                            panic!("missing reader")
                        };
                        let _ = shell.thumbnail(view, 7, palette, cx);
                        let _ = shell.thumbnail(view, 8, palette, cx);
                        view.scrubber_bounds
                            .set(Bounds::new(point(px(18.), px(0.)), size(px(180.), px(24.))));
                        shell.scrub(px(250.), cx);
                        assert_eq!(
                            shell.reader.as_ref().map(ReaderView::page_label).as_deref(),
                            Some("24 / 24")
                        );
                        shell.scrub(px(-10.), cx);
                        assert_eq!(
                            shell.reader.as_ref().map(ReaderView::page_label).as_deref(),
                            Some("01 / 24")
                        );
                    }
                }
            });
            cx.spawn(async move |cx| {
                shell.update(cx, AppShell::take_pending_saves).await;
                shell.update(cx, AppShell::close_services).await;
                cx.update(|cx| cx.quit());
            })
            .detach();
        });
        std::fs::remove_dir_all(root)?;
        Ok(())
    }

    #[test]
    fn progress_survives_estimated_dimensions_on_both_axes() {
        let view = size(200., 200.);
        for mode in [
            ReadingMode::HorizontalContinuous,
            ReadingMode::VerticalContinuous,
        ] {
            let mut reader = reader_at(20, mode, (5, 0.375));
            reader.pages[3].width = None;
            reader.pages[5].width = None;
            reader.layout_strip(view, false);
            let saved = reader.progress();
            assert_eq!(saved.page_index, 5);
            assert!((saved.scroll_fraction - 0.375).abs() < f32::EPSILON);
            reader.pages[5].width = Some(800);
            reader.layout_strip(view, true);
            reader.pages[3].width = Some(400);
            reader.layout_strip(view, true);
            let (distance, moved) = if mode == ReadingMode::HorizontalContinuous {
                (-reader.scroll.offset().x, point(px(-650.), px(0.)))
            } else {
                (-reader.scroll.offset().y, point(px(0.), px(-2150.)))
            };
            assert_eq!(distance, px(reader.strip.edges[5] + 75.));
            reader.scroll_strip(moved);
            assert!((reader.progress().scroll_fraction - 0.75).abs() < f32::EPSILON);
            reader.command(Command::Next);
            assert_eq!(reader.progress().page_index, 6);
            assert!(reader.progress().scroll_fraction.abs() < f32::EPSILON);
        }
    }

    #[test]
    fn shorter_chapter_clamps_resume_and_discards_invalid_fraction() {
        let reader = reader_at(4, ReadingMode::VerticalContinuous, (9, 0.5));
        assert_eq!(reader.progress().page_index, 3);
        assert!(reader.progress().scroll_fraction.abs() < f32::EPSILON);
        let reader = reader_at(4, ReadingMode::VerticalContinuous, (1, f32::NAN));
        assert!(reader.progress().scroll_fraction.abs() < f32::EPSILON);
    }

    #[test]
    fn changed_page_preserves_original_favorite_and_removes_only_matching_bytes()
    -> anyhow::Result<()> {
        let root =
            std::env::temp_dir().join(format!("koma-page-{}-{}", std::process::id(), timestamp()));
        std::fs::create_dir(&root)?;
        let db = LibraryDb::open(root.join("library.sqlite"), root.join("gallery"))?;
        let path = root.join("page.png");
        let location = PageLocation::LocalFile {
            path: path.to_string_lossy().into_owned(),
        };
        let local = PageReader::default();
        let page = reader(1, ReadingMode::HorizontalPaged).page_id();
        let apply = |action: PageFavoriteAction| {
            action.apply(
                &db,
                &local,
                &location,
                None,
                None,
                FavoriteImageMeta {
                    source_comic_id: Some(page.comic_id.clone()),
                    source_chapter_id: Some(page.chapter_id.clone()),
                    source_page_index: Some(page.index),
                    ..FavoriteImageMeta::default()
                },
            )
        };

        image::RgbaImage::new(2, 2).save(&path)?;
        let original_bytes = std::fs::read(&path)?;
        let original = FavoriteImageId(content_hash_hex(&original_bytes));
        apply(PageFavoriteAction::Save)?;
        image::RgbaImage::new(3, 2).save(&path)?;
        let current = FavoriteImageId(content_hash_hex(&std::fs::read(&path)?));
        assert!(matches!(
            apply(PageFavoriteAction::Remove(original.clone()))?,
            PageFavoriteOutcome::ContentChanged
        ));
        assert!(matches!(
            apply(PageFavoriteAction::Save)?,
            PageFavoriteOutcome::Saved(image) if image.id == current
        ));
        // Repeated saves must keep the same favorite.
        apply(PageFavoriteAction::Save)?;
        let images = db.list_favorite_images()?;
        assert_eq!(images.len(), 2);
        assert!(images.iter().all(|image| matches_page(image, &page)));
        assert!(images.iter().any(|image| image.id == current));
        assert!(matches!(
            apply(PageFavoriteAction::Remove(current.clone()))?,
            PageFavoriteOutcome::Removed(id) if id == current
        ));
        let remaining = db.list_favorite_images()?;
        assert_eq!(remaining.len(), 1);
        assert_eq!(remaining[0].id, original);
        assert_eq!(
            std::fs::read(&remaining[0].local_file_path)?,
            original_bytes
        );
        drop(db);
        std::fs::remove_dir_all(root)?;
        Ok(())
    }

    #[test]
    fn remote_favorites_hash_and_save_the_displayed_bytes_offline() -> anyhow::Result<()> {
        let root = std::env::temp_dir().join(format!("koma-remote-page-{}", std::process::id()));
        let db = LibraryDb::open(root.join("db"), root.join("gallery"))?;
        let location = PageLocation::RemoteUrl {
            source_id: SourceId("demo".into()),
            url: "https://demo/page".into(),
        };
        let mut encoded = std::io::Cursor::new(Vec::new());
        image::RgbaImage::new(3, 2).write_to(&mut encoded, image::ImageFormat::Png)?;
        let bytes = encoded.into_inner();
        let id = FavoriteImageId(content_hash_hex(&bytes));
        // No manager is installed. Any attempt to re-fetch the page fails.
        let apply = |action: PageFavoriteAction| {
            action.apply(
                &db,
                &PageReader::default(),
                &location,
                Some((3, 2)),
                Some(&bytes),
                FavoriteImageMeta {
                    source_comic_id: Some(ComicId {
                        source_id: SourceId("demo".into()),
                        raw_id: "book".into(),
                    }),
                    source_chapter_id: Some(ChapterId("chapter".into())),
                    ..FavoriteImageMeta::default()
                },
            )
        };
        apply(PageFavoriteAction::Save)?;
        let saved = db.list_favorite_images()?.remove(0);
        assert_eq!(saved.id, id);
        assert_eq!(std::fs::read(saved.local_file_path)?, bytes);
        assert!(
            matches!(apply(PageFavoriteAction::Remove(id.clone()))?, PageFavoriteOutcome::Removed(removed) if removed == id)
        );
        assert_eq!(db.list_favorite_images()?, []);
        drop(db);
        std::fs::remove_dir_all(root)?;
        Ok(())
    }

    #[test]
    fn archive_image_uses_entry_extension() {
        assert_eq!(
            extension(&PageLocation::ArchiveEntry {
                archive_path: "book.cbz".into(),
                entry_name: "02/001.WebP".into()
            }),
            Some("WebP")
        );
    }

    #[test]
    fn mode_changes_keep_the_selected_page() {
        let mut reader = reader(150, ReadingMode::HorizontalPaged);
        reader.command(Command::Last);
        for mode in ReadingMode::ALL {
            reader.set_mode(mode);
            assert_eq!(reader.state.current_page(), 149);
            assert_eq!(reader.pending_target, Some(149));
        }
        reader.command(Command::First);
        assert_eq!(reader.state.current_page(), 0);
    }

    #[test]
    fn remaps_fractional_scroll_when_dimensions_arrive_or_zoom_changes() {
        let mut pages = [page(0), page(1), page(2)];
        let original = Strip::layout(&pages, 100., false);
        assert_eq!(original.page_at(199.), 0);
        assert_eq!(original.page_at(200.), 1);
        assert_eq!(original.page_at(600.), 2);
        pages[0].height = Some(400);
        let new = Strip::layout(&pages, 200., false);
        assert!((original.remap(&new, 250.) - 300.).abs() < 0.001);
        let horizontal = Strip::layout(&pages, 200., true);
        assert_eq!(horizontal.page_at(299.), 1);
        assert_eq!(horizontal.page_at(300.), 2);
        assert!((horizontal.total() - 400.).abs() < 0.001);
    }

    #[test]
    fn mounts_all_intersecting_pages_plus_two_on_either_side() {
        let pages = (0..150).map(page).collect::<Vec<_>>();
        let strip = Strip::layout(&pages, 140., true);
        assert_eq!(strip.window(0., 1120.), 0..18);
        assert_eq!(strip.window(700., 1120.), 8..28);
        assert_eq!(strip.window(701., 1120.), 8..29);
        assert_eq!(strip.window(0., strip.total()), 0..150);
    }

    #[test]
    fn last_page_stays_aligned_when_landscape_dimensions_arrive() {
        let mut reader = reader(3, ReadingMode::HorizontalContinuous);
        let view = size(1120., 700.);
        reader.pages[1].width = None;
        reader.pages[2].width = None;
        reader.command(Command::Last);
        reader.layout_strip(view, false);
        assert_eq!(reader.pending_target, Some(2));
        assert!(-reader.scroll.offset().x < px(reader.strip.edges[2]));
        reader.pages[2].width = Some(1600);
        reader.layout_strip(view, true);
        assert_eq!(-reader.scroll.offset().x, px(850.));
        assert_eq!(reader.pending_target, Some(2));
        reader.pages[1].width = Some(1200);
        reader.layout_strip(view, true);
        assert_eq!(-reader.scroll.offset().x, px(1400.));
        assert_eq!(reader.pending_target, None);
    }

    #[test]
    fn manual_scroll_cancels_pending_jump_and_keys_follow_the_leading_edge() {
        let mut reader = reader(30, ReadingMode::HorizontalContinuous);
        reader.pages[29].height = None;
        let view = size(1000., 200.);
        reader.command(Command::Last);
        reader.layout_strip(view, false);
        assert_eq!(reader.pending_target, Some(29));
        for (command, expected) in [(Command::Previous, 400.), (Command::Next, 600.)] {
            reader.scroll_strip(point(px(-550.), px(0.)));
            assert_eq!(reader.pending_target, None);
            assert_eq!(reader.state.current_page(), 5);
            reader.command(command);
            reader.layout_strip(view, false);
            assert_eq!(-reader.scroll.offset().x, px(expected));
        }
    }

    #[test]
    fn previous_after_resize_follows_the_new_leading_edge() {
        let mut reader = reader(30, ReadingMode::HorizontalContinuous);
        reader.command(Command::Last);
        reader.layout_strip(size(1000., 200.), false);
        assert_eq!(-reader.scroll.offset().x, px(2000.));
        let smaller = size(500., 200.);
        reader.layout_strip(smaller, false);
        reader.command(Command::Previous);
        reader.layout_strip(smaller, false);
        assert_eq!(-reader.scroll.offset().x, px(1900.));
    }

    #[test]
    fn precision_scroll_accumulates_turns_and_resets_on_reversal_or_jump() {
        let mut reader = reader(6, ReadingMode::VerticalPaged);
        let pixels = |dy| ScrollEvent {
            delta: ScrollDelta::Pixels(point(px(0.), px(dy))),
            ..ScrollEvent::default()
        };
        for _ in 0..5 {
            reader.wheel(&pixels(-8.));
            assert_eq!(reader.state.current_page(), 0);
        }
        reader.wheel(&pixels(-8.));
        assert_eq!(reader.state.current_page(), 1);
        reader.wheel(&pixels(-40.));
        reader.wheel(&pixels(16.));
        reader.wheel(&pixels(-8.));
        assert_eq!(reader.state.current_page(), 1);
        reader.command(Command::Next);
        reader.wheel(&pixels(-40.));
        assert_eq!(reader.state.current_page(), 2);
        reader.wheel(&pixels(-180.));
        reader.wheel(&pixels(-1.));
        assert_eq!(reader.state.current_page(), 3);
        reader.wheel(&ScrollEvent {
            delta: ScrollDelta::Lines(point(0., 1.)),
            ..ScrollEvent::default()
        });
        assert_eq!(reader.state.current_page(), 2);
    }

    #[test]
    fn zoom_percent_parses_clamps_and_rejects_invalid_values() {
        assert_eq!(parse_zoom_percent("125"), Some(1.25));
        assert_eq!(parse_zoom_percent(" 75% "), Some(0.75));
        assert_eq!(parse_zoom_percent("10"), Some(ReaderState::MIN_ZOOM));
        assert_eq!(parse_zoom_percent("900%"), Some(ReaderState::MAX_ZOOM));
        assert_eq!(parse_zoom_percent("0"), None);
        assert_eq!(parse_zoom_percent("-50"), None);
        assert_eq!(parse_zoom_percent("abc"), None);
    }

    #[test]
    fn fit_preserves_aspect_before_zoom() {
        let viewport = size(1000., 600.);
        assert_eq!(fitted(viewport, 0.5, 1.), size(300., 600.));
        assert_eq!(fitted(viewport, 2., 1.5), size(1500., 750.));
    }

    #[test]
    fn horizontal_shortcuts_follow_direction_and_vertical_keys_follow_axis() {
        for mode in ReadingMode::ALL {
            assert_eq!(
                shortcut("left", mode, ReadingDirection::Rtl),
                Some(Command::Next)
            );
            assert_eq!(
                shortcut("right", mode, ReadingDirection::Rtl),
                Some(Command::Previous)
            );
            let vertical = mode != ReadingMode::HorizontalContinuous;
            for key in ["left", "a"] {
                assert_eq!(
                    shortcut(key, mode, ReadingDirection::Ltr),
                    Some(Command::Previous)
                );
            }
            for key in ["right", "d"] {
                assert_eq!(
                    shortcut(key, mode, ReadingDirection::Ltr),
                    Some(Command::Next)
                );
            }
            for key in ["up", "w", "pageup"] {
                assert_eq!(
                    shortcut(key, mode, ReadingDirection::Ltr),
                    vertical.then_some(Command::Previous)
                );
            }
            for key in ["down", "s", "pagedown"] {
                assert_eq!(
                    shortcut(key, mode, ReadingDirection::Ltr),
                    vertical.then_some(Command::Next)
                );
            }
            assert_eq!(
                shortcut("space", mode, ReadingDirection::Ltr),
                Some(Command::Next)
            );
            assert_eq!(shortcut("h", mode, ReadingDirection::Ltr), None);
            assert_eq!(
                shortcut("=", mode, ReadingDirection::Ltr),
                Some(Command::In)
            );
            assert_eq!(
                shortcut("0", mode, ReadingDirection::Ltr),
                Some(Command::Reset)
            );
        }
    }
}
