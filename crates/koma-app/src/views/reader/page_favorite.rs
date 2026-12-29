use crate::{
    media::PageReader,
    ui::ContextMenu,
    views::{AppShell, persistence::timestamp},
};
use gpui::{Pixels, Point, prelude::*};
use koma_core::{FavoriteImage, FavoriteImageId, PageLocation, model::PageId};
use koma_storage::{FavoriteImageMeta, LibraryDb, content_hash_hex};
use std::{path::Path, time::Duration};

pub(super) fn extension(location: &PageLocation) -> Option<&str> {
    let name = match location {
        PageLocation::LocalFile { path } => path,
        PageLocation::ArchiveEntry { entry_name, .. } => entry_name,
        PageLocation::RemoteUrl { .. } => return None,
    };
    Path::new(name).extension()?.to_str()
}

pub(super) enum PageFavoriteAction {
    Save,
    Remove(FavoriteImageId),
}

pub(super) enum PageFavoriteOutcome {
    Saved(FavoriteImage),
    Removed(FavoriteImageId),
    ContentChanged,
}

#[derive(Clone, Copy, Default)]
pub(super) struct DisplayedPage<'a> {
    pub(super) dimensions: Option<(u32, u32)>,
    pub(super) content_id: Option<&'a FavoriteImageId>,
    pub(super) source_bytes: Option<&'a [u8]>,
}

impl PageFavoriteAction {
    pub(super) fn apply(
        self,
        db: &LibraryDb,
        reader: &PageReader,
        location: &PageLocation,
        displayed: DisplayedPage<'_>,
        mut meta: FavoriteImageMeta,
    ) -> anyhow::Result<PageFavoriteOutcome> {
        let context = meta
            .source_comic_id
            .as_ref()
            .zip(meta.source_chapter_id.as_ref());
        let fetched;
        let bytes = if let Some(bytes) = displayed.source_bytes {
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
        if let Some(expected) = displayed.content_id
            && expected.0 != content_hash_hex(bytes)
        {
            return Ok(PageFavoriteOutcome::ContentChanged);
        }
        (meta.width, meta.height) = if let Some(size) = displayed.dimensions
            && (displayed.source_bytes.is_some() || displayed.content_id.is_some())
        {
            size
        } else {
            let decoded = koma_imaging::decode_bgra8(bytes)?;
            (decoded.width, decoded.height)
        };
        let image = db.save_favorite_image(bytes, extension(location), meta)?;
        Ok(PageFavoriteOutcome::Saved(image))
    }
}

pub(super) fn matches_page(image: &FavoriteImage, page: &PageId) -> bool {
    image.source_page_index == Some(page.index)
        && image.source_chapter_id.as_ref() == Some(&page.chapter_id)
        && image.source_comic_id.as_ref() == Some(&page.comic_id)
}

impl AppShell {
    pub(super) fn page_favorite_status(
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

    pub(in crate::views) fn page_hint(
        &mut self,
        page: &PageId,
        text: &'static str,
        cx: &mut Context<Self>,
    ) {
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

    pub(super) fn page_menu(&self, index: usize, position: Point<Pixels>) -> ContextMenu {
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

    pub(super) fn update_reader_page(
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
        let (dimensions, content_id, source_bytes) =
            if matches!(location, PageLocation::RemoteUrl { .. }) {
                if self
                    .media
                    .mounted_remote(&location, &page.comic_id, &page.chapter_id)
                {
                    let Some(image) = image else {
                        self.page_hint(&page, "当前页尚未加载完成", cx);
                        return;
                    };
                    (
                        Some(image.original_size),
                        image.content_id.clone(),
                        image.source_bytes.clone(),
                    )
                } else {
                    (None, None, None)
                }
            } else {
                match image {
                    Some(image) if image.content_id.is_some() => {
                        (Some(image.original_size), image.content_id.clone(), None)
                    }
                    _ => (None, None, None),
                }
            };
        let is_save = matches!(action, PageFavoriteAction::Save);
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
                    DisplayedPage {
                        dimensions,
                        content_id: content_id.as_ref(),
                        source_bytes: source_bytes.as_deref(),
                    },
                    meta,
                )
            },
            move |shell, outcome, cx| {
                shell.persistence.saving.remove(&page);
                let hint = match outcome {
                    None => return,
                    Some(PageFavoriteOutcome::ContentChanged) => {
                        if is_save {
                            "图片文件已变动，请重新加载页面后再收藏。"
                        } else {
                            "当前页内容已变化，保留原收藏"
                        }
                    }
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
}
