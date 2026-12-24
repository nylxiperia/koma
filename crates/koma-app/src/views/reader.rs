use std::{ops::Range, path::Path, time::Duration};

use gpui::{
    Div, KeyDownEvent, MouseButton, Pixels, Point, ScrollDelta, ScrollEvent, ScrollHandle, Size,
    Task, Window, WindowControlArea, div, point, prelude::*, px, rems, size,
};
use koma_core::{
    ChapterId, ComicId, FavoriteImage, FavoriteImageId, PageLocation, PageRef, ReaderState,
    ReadingAxis, ReadingMode, ReadingProgress, model::PageId,
};
use koma_storage::{FavoriteImageMeta, LibraryDb, content_hash_hex};

use super::{AppShell, pages, persistence::timestamp};
use crate::{
    media::{MediaWindow, PageReader},
    theme::{TEXT_CONTROL, ThemePalette},
    ui::{ContextMenu, ContextMenuExt, button},
};

pub(super) struct ReaderView {
    state: ReaderState,
    title: String,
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
            .partition_point(|&edge| edge <= position)
            .saturating_sub(1)
            .min(self.edges.len().saturating_sub(2))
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
        let index = self.page_at(position);
        let fraction = (position - self.edges[index]) / self.extent(index);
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

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Command {
    Next,
    Previous,
    First,
    Last,
    In,
    Out,
    Reset,
    Hud,
}

fn shortcut(key: &str, axis: ReadingAxis) -> Option<Command> {
    use ReadingAxis::{Horizontal, Vertical};
    Some(match (key, axis) {
        ("space", _) | ("right" | "d", Horizontal) | ("down" | "s" | "pagedown", Vertical) => {
            Command::Next
        }
        ("left" | "a", Horizontal) | ("up" | "w" | "pageup", Vertical) => Command::Previous,
        ("home", _) => Command::First,
        ("end", _) => Command::Last,
        ("+" | "=", _) => Command::In,
        ("-", _) => Command::Out,
        ("0", _) => Command::Reset,
        ("h", _) => Command::Hud,
        _ => return None,
    })
}

impl ReaderView {
    pub(super) fn new(
        comic: ComicId,
        chapter: ChapterId,
        title: String,
        pages: Vec<PageRef>,
        mode: ReadingMode,
        (index, fraction): (usize, f32),
    ) -> Self {
        let state = ReaderState::new(comic, chapter, pages.len(), index, mode);
        let current = state.current_page();
        Self {
            state,
            title,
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
        let snapshot = self.state.snapshot();
        PageId {
            comic_id: snapshot.comic_id,
            chapter_id: snapshot.chapter_id,
            index: snapshot.current_page,
        }
    }

    pub(super) fn progress(&self) -> ReadingProgress {
        let id = self.page_id();
        ReadingProgress {
            comic_id: id.comic_id,
            chapter_id: id.chapter_id,
            page_index: id.index,
            scroll_fraction: self.fraction,
            updated_at_unix: timestamp(),
        }
    }

    pub(super) fn hud_visible(&self) -> bool {
        self.state.hud_visible()
    }

    pub(super) fn set_mode(&mut self, mode: ReadingMode) {
        if mode != self.state.mode() {
            self.state.set_mode(mode);
            self.anchor_current();
            self.strip = Strip::default();
        }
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
            Command::Hud => self.state.toggle_hud(),
        }
        if before != self.state.current_page() || matches!(command, Command::First | Command::Last)
        {
            self.anchor_current();
        }
    }

    fn scroll_strip(&mut self, offset: Point<Pixels>) {
        self.scroll.set_offset(offset);
        self.pending_target = None;
        let distance = match self.state.mode().axis() {
            ReadingAxis::Horizontal => -offset.x,
            ReadingAxis::Vertical => -offset.y,
        };
        if !self.strip.edges.is_empty() {
            self.follow_offset(f32::from(distance));
        }
    }

    fn follow_offset(&mut self, distance: f32) {
        let page = self.strip.page_at(distance);
        if page != self.state.current_page() {
            self.hint = None;
        }
        self.set_current(page);
        self.fraction =
            ((distance - self.strip.edges[page]) / self.strip.extent(page)).clamp(0., 1.);
    }

    fn wheel(&mut self, event: &ScrollEvent) {
        let delta = event.delta.pixel_delta(px(36.));
        let mut offset = self.scroll.offset();
        let max = self.scroll.max_offset();
        let horizontal = self.state.mode().axis() == ReadingAxis::Horizontal;
        let amount = if delta.y.abs() >= delta.x.abs() {
            delta.y
        } else {
            delta.x
        };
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

        if self.state.mode().is_continuous() {
            let (dx, dy) = if horizontal {
                if event.modifiers.shift {
                    (px(0.), amount)
                } else {
                    (amount, px(0.))
                }
            } else if event.modifiers.shift {
                (amount, px(0.))
            } else {
                (delta.x, delta.y)
            };
            offset.x = (offset.x + dx).clamp(-max.x, px(0.));
            offset.y = (offset.y + dy).clamp(-max.y, px(0.));
            self.scroll_strip(offset);
        } else {
            // When zoomed, let wheel motion pan the image until its edge.
            let pan_x = event.modifiers.shift || delta.x.abs() > delta.y.abs() || max.y == px(0.);
            let old = offset;
            if pan_x {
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
            let amount = f32::from(amount);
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
        let page = self.page_id();
        let context = matches!(location(current), PageLocation::RemoteUrl { .. })
            .then_some((page.comic_id, page.chapter_id));
        media.pages(context, &mounted, &prefetch, window, cx);
    }

    fn page(
        &self,
        index: usize,
        dimensions: Size<Pixels>,
        media: &MediaWindow,
        palette: ThemePalette,
    ) -> Div {
        let page = div()
            .flex_none()
            .w(dimensions.width)
            .h(dimensions.height)
            .overflow_hidden();
        match media.get(&self.pages[index].location) {
            Some(Ok(image)) => image.paint(page, dimensions.height),
            Some(Err(error)) => page
                .flex()
                .items_center()
                .justify_center()
                .bg(palette.surface)
                .text_color(palette.muted)
                .child(format!("第 {} 页加载失败。{error}", index + 1)),
            None => page.bg(palette.surface),
        }
    }

    fn paged(&mut self, view: Size<f32>, media: &MediaWindow, palette: ThemePalette) -> Div {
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
            .child(self.page(current, dimensions.map(px), media, palette))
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
        let (primary, secondary) = if horizontal {
            (-offset.x, -offset.y)
        } else {
            (-offset.y, -offset.x)
        };
        let mut distance = f32::from(primary);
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
        let scroll = axis_size(horizontal, -distance, -pan);
        self.scroll.set_offset(point(scroll.width, scroll.height));

        self.strip.window(distance, span)
    }

    fn continuous(&self, view: Size<f32>, media: &MediaWindow, palette: ThemePalette) -> Div {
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
    Toggle(Vec<FavoriteImageId>),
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
        // A page index can point to different bytes after a chapter is edited.
        let actual_id = || FavoriteImageId(content_hash_hex(bytes));
        let removal = match self {
            Self::Save => None,
            Self::Toggle(candidates) => {
                let id = actual_id();
                candidates.contains(&id).then_some(id)
            }
            Self::Remove(candidate) => {
                if candidate != actual_id() {
                    return Ok(PageFavoriteOutcome::ContentChanged);
                }
                Some(candidate)
            }
        };
        if let Some(id) = removal {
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
    fn saved_page(&self, page: &PageId) -> Option<&FavoriteImage> {
        self.favorite_images
            .iter()
            .find(|image| matches_page(image, page))
    }

    pub(super) fn page_hint(&mut self, page: &PageId, text: &'static str, cx: &mut Context<Self>) {
        let Some(reader) = &mut self.reader else {
            return;
        };
        if reader.page_id() != *page {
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

    fn toggle_page(&mut self, cx: &mut Context<Self>) {
        let Some(reader) = &self.reader else { return };
        let page = reader.page_id();
        let location = reader.pages[page.index].location.clone();
        let candidate_ids = self
            .favorite_images
            .iter()
            .filter(|image| matches_page(image, &page))
            .map(|image| image.id.clone())
            .collect();
        self.update_reader_page(
            page,
            location,
            PageFavoriteAction::Toggle(candidate_ids),
            cx,
        );
    }

    fn save_reader_page(&mut self, page: PageId, location: PageLocation, cx: &mut Context<Self>) {
        self.update_reader_page(page, location, PageFavoriteAction::Save, cx);
    }

    fn remove_reader_page(
        &mut self,
        page: PageId,
        location: PageLocation,
        candidate_id: FavoriteImageId,
        cx: &mut Context<Self>,
    ) {
        self.update_reader_page(page, location, PageFavoriteAction::Remove(candidate_id), cx);
    }

    fn update_reader_page(
        &mut self,
        page: PageId,
        location: PageLocation,
        action: PageFavoriteAction,
        cx: &mut Context<Self>,
    ) {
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
        if !self.persistence.saving.insert(page.clone()) {
            return;
        }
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
                            "已收藏当前页"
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

    fn reader_menu(&self, position: Point<Pixels>) -> ContextMenu {
        let mut menu = ContextMenu::new(position);
        if let Some(reader) = &self.reader {
            let mode = reader.state.mode();
            let (axis_label, axis) = match mode.axis() {
                ReadingAxis::Horizontal => ("切换为纵向", ReadingAxis::Vertical),
                ReadingAxis::Vertical => ("切换为横向", ReadingAxis::Horizontal),
            };
            let continuous = !mode.is_continuous();
            let layout_label = if continuous {
                "切换为连续"
            } else {
                "切换为分页"
            };
            let bar_label = if reader.hud_visible() {
                "隐藏顶栏"
            } else {
                "显示顶栏"
            };
            let page = reader.page_id();
            let location = reader.pages[page.index].location.clone();
            let candidate = self.saved_page(&page);
            menu = if self.persistence.saving.contains(&page)
                || candidate.is_some_and(|image| self.persistence.removing.contains(&image.id))
            {
                menu.disabled_item("正在更新收藏…")
            } else if let Some(candidate) = candidate {
                let id = candidate.id.clone();
                menu.item("取消收藏当前页", move |shell, _, cx| {
                    shell.remove_reader_page(page.clone(), location.clone(), id.clone(), cx);
                })
            } else {
                menu.item("收藏当前页", move |shell, _, cx| {
                    shell.save_reader_page(page.clone(), location.clone(), cx);
                })
            };
            menu = menu
                .separator()
                .item(axis_label, move |shell, _, cx| {
                    shell.change_config(cx, |config| {
                        config.default_reading_mode = mode.with_axis(axis);
                    });
                })
                .item(layout_label, move |shell, _, cx| {
                    shell.change_config(cx, |config| {
                        config.default_reading_mode = mode.with_continuous(continuous);
                    });
                })
                .separator()
                .item("重置缩放 (100%)", |shell, window, cx| {
                    shell.reader_command(Command::Reset, window, cx);
                })
                .item(bar_label, |shell, window, cx| {
                    shell.reader_command(Command::Hud, window, cx);
                })
                .separator();
        }
        menu.item("退出阅读", Self::back)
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
        let key = event.keystroke.key.as_str();
        if key == "escape" {
            self.back(window, cx);
        } else if key.eq_ignore_ascii_case("f")
            && !event.keystroke.modifiers.control
            && !event.keystroke.modifiers.alt
        {
            if !event.is_held {
                self.toggle_page(cx);
            }
        } else if let Some(reader) = &self.reader
            && let Some(command) = shortcut(key, reader.state.mode().axis())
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
        let canvas = div().size_full().context_menu(cx, Self::reader_menu);
        let Some(reader) = &mut self.reader else {
            self.media.pages(None, &[], &[], window, cx);
            return canvas
                .flex()
                .items_center()
                .justify_center()
                .text_color(palette.muted)
                .child(
                    self.open_error
                        .clone()
                        .unwrap_or_else(|| "正在加载…".into()),
                );
        };
        let mut view = window.viewport_size().map(f32::from);
        if reader.hud_visible() {
            view.height -= 36.;
        }
        let before = (reader.state.current_page(), reader.fraction);
        reader.prepare(view, &mut self.media, window, cx);
        let continuous = reader.state.mode().is_continuous();
        let content = if continuous {
            reader.continuous(view, &self.media, palette)
        } else {
            reader.paged(view, &self.media, palette)
        };
        let content = content
            .on_scroll(cx.listener(|shell, event: &ScrollEvent, _, cx| {
                if let Some(reader) = &mut shell.reader {
                    reader.wheel(event);
                    shell.schedule_progress(cx);
                    cx.stop_propagation();
                    cx.notify();
                }
            }))
            .when(!continuous, |el| {
                el.on_mouse_down(
                    MouseButton::Left,
                    cx.listener(move |shell, event: &gpui::MouseDownEvent, window, cx| {
                        let x = f32::from(event.position.x) / view.width;
                        let command = if x < 1. / 3. {
                            Command::Previous
                        } else if x > 2. / 3. {
                            Command::Next
                        } else {
                            Command::Hud
                        };
                        shell.reader_command(command, window, cx);
                    }),
                )
            });
        let scroll = reader.scroll.clone();
        let hint = reader.hint.as_ref().map(|(text, _)| *text);
        if before.0 != reader.state.current_page()
            || (before.1 - reader.fraction).abs() > f32::EPSILON
        {
            self.schedule_progress(cx);
        }
        canvas
            .child(
                div()
                    .id("reader")
                    .size_full()
                    .overflow_x_scroll()
                    .overflow_y_scroll()
                    .track_scroll(&scroll)
                    .child(content),
            )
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
            })
    }

    pub(super) fn reader_hud(&self, palette: ThemePalette, cx: &Context<Self>) -> Div {
        let bar = div()
            .flex()
            .flex_1()
            .min_w_0()
            .h_full()
            .items_center()
            .gap(px(8.))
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
                .h(px(26.))
                .px(px(8.))
                .child("← 返回"),
            )
            .child(
                div()
                    .flex()
                    .items_center()
                    .flex_1()
                    .min_w_0()
                    .h_full()
                    .window_control_area(WindowControlArea::Drag)
                    .child(
                        div()
                            .min_w_0()
                            .truncate()
                            .text_color(palette.muted)
                            .children(self.reader.as_ref().map(|r| r.title.clone())),
                    ),
            );
        let Some(reader) = &self.reader else {
            return bar;
        };
        let state = &reader.state;
        let mode = state.mode();
        let direction = pages::segmented(
            [
                ("横", ReadingAxis::Horizontal),
                ("纵", ReadingAxis::Vertical),
            ],
            mode.axis(),
            palette,
            cx,
            |config, axis| {
                config.default_reading_mode = config.default_reading_mode.with_axis(axis);
            },
        );
        let layout = pages::segmented(
            [("分页", false), ("连续", true)],
            mode.is_continuous(),
            palette,
            cx,
            |config, continuous| {
                config.default_reading_mode =
                    config.default_reading_mode.with_continuous(continuous);
            },
        );
        let zoom = |label: &'static str, command| {
            button(
                label,
                label,
                palette,
                true,
                cx.listener(move |shell, _, window, cx| shell.reader_command(command, window, cx)),
            )
            .h_full()
            .justify_center()
        };
        bar.child(
            pages::mono(&self.settings)
                .flex_none()
                .text_color(palette.muted)
                .child(format!(
                    "{:02} / {:02}",
                    state.current_page() + 1,
                    state.total_pages()
                )),
        )
        .child(direction)
        .child(layout)
        .child(
            pages::track(palette)
                .child(zoom("缩小", Command::Out).w(px(22.)).child("−"))
                .child(zoom("重置缩放", Command::Reset).min_w(px(44.)).child(
                    pages::mono(&self.settings).child(format!("{:.0}%", state.zoom() * 100.)),
                ))
                .child(zoom("放大", Command::In).w(px(22.)).child("+")),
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
            String::new(),
            (0..count).map(page).collect(),
            mode,
            position,
        )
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
    fn changed_page_preserves_original_favorite_and_toggles_only_matching_bytes()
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
            apply(PageFavoriteAction::Toggle(vec![original.clone()]))?,
            PageFavoriteOutcome::Saved(image) if image.id == current
        ));
        // A save requested before the toggle completed must stay a save.
        apply(PageFavoriteAction::Save)?;
        let images = db.list_favorite_images()?;
        assert_eq!(images.len(), 2);
        assert!(images.iter().all(|image| matches_page(image, &page)));
        assert!(images.iter().any(|image| image.id == current));
        assert!(matches!(
            apply(PageFavoriteAction::Toggle(vec![original.clone(), current.clone()]))?,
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
        apply(PageFavoriteAction::Toggle(vec![]))?;
        assert!(
            matches!(apply(PageFavoriteAction::Toggle(vec![id.clone()]))?, PageFavoriteOutcome::Removed(removed) if removed == id)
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
    fn fit_preserves_aspect_before_zoom() {
        let viewport = size(1000., 600.);
        assert_eq!(fitted(viewport, 0.5, 1.), size(300., 600.));
        assert_eq!(fitted(viewport, 2., 1.5), size(1500., 750.));
    }

    #[test]
    fn shortcuts_follow_axis() {
        use ReadingAxis::{Horizontal, Vertical};
        assert_eq!(shortcut("right", Horizontal), Some(Command::Next));
        assert_eq!(shortcut("right", Vertical), None);
        assert_eq!(shortcut("pageup", Vertical), Some(Command::Previous));
        assert_eq!(shortcut("s", Vertical), Some(Command::Next));
        for axis in [Horizontal, Vertical] {
            assert_eq!(shortcut("space", axis), Some(Command::Next));
            assert_eq!(shortcut("h", axis), Some(Command::Hud));
            assert_eq!(shortcut("=", axis), Some(Command::In));
            assert_eq!(shortcut("0", axis), Some(Command::Reset));
        }
    }
}
