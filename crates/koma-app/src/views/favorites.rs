use gpui::{
    Div, KeyDownEvent, Pixels, Point, Task, Window, div, point, prelude::*, px, rems, size,
};
use koma_core::{
    ComicId, ComicSummary, FavoriteFolder, FavoriteImage, FavoriteImageId, PageLocation, SourceId,
    SourcePageResult, model::PageId,
};
use std::collections::{HashMap, HashSet};

use super::{
    AppShell,
    detail::OpenTarget,
    dialogs::Dialog,
    grid::{CARD_WIDTH, Grid},
    pages,
    reader::fitted,
};
use crate::{
    router::Route,
    theme::{TEXT_BODY, TEXT_CONTROL, ThemePalette},
    ui::{CONTROL_HEIGHT, ContextMenu, ContextMenuExt, button, icon, primary_button, scrollbar},
};

#[derive(Clone, Copy, Default, PartialEq, Eq)]
enum FavoritesTab {
    #[default]
    Comics,
    Images,
}

type FolderKey = (SourceId, Option<String>);

#[derive(Default)]
pub(super) struct Gallery {
    tab: FavoritesTab,
    comics: Grid,
    grid: Grid,
    pub(super) lightbox: Option<usize>,
    pub(super) remote_folders: Vec<FavoriteFolder>,
    active_folder: Option<String>,
    remote_page: Option<SourcePageResult<ComicSummary>>,
    /// Remote membership tracked per `(source_id, folder_id)` so multi-folder
    /// sources never conflate folders and refresh replaces stale snapshots.
    remote_folder_ids: HashMap<FolderKey, HashSet<ComicId>>,
    remote_pending: Option<Task<()>>,
    remote_started: bool,
    remote_error: Option<String>,
    remote_gen: u64,
}

impl Gallery {
    pub(super) fn has_remote_favorite(&self, id: &ComicId) -> bool {
        self.remote_folder_ids
            .iter()
            .any(|((src, _), set)| src == &id.source_id && set.contains(id))
    }

    fn reconcile_memberships(&mut self, comic: &ComicId, folders: &[String]) {
        for ((source, _), ids) in &mut self.remote_folder_ids {
            if source == &comic.source_id {
                ids.remove(comic);
            }
        }
        for folder in folders {
            self.remote_folder_ids
                .entry((comic.source_id.clone(), Some(folder.clone())))
                .or_default()
                .insert(comic.clone());
        }
    }

    pub(super) fn clear_source_remote_ids(&mut self, id: &SourceId) {
        self.remote_folder_ids.retain(|(src, _), _| src != id);
    }

    pub(super) fn reset_remote(&mut self) {
        self.remote_gen = self.remote_gen.wrapping_add(1);
        self.remote_pending = None;
        self.remote_folders.clear();
        self.active_folder = None;
        self.remote_page = None;
        self.remote_started = false;
        self.remote_error = None;
        self.comics.scroll.set_offset(point(px(0.), px(0.)));
    }
}

const STARTUP_503_RETRY_DELAY: std::time::Duration = std::time::Duration::from_millis(800);

fn is_transient_503(message: &str) -> bool {
    let bytes = message.as_bytes();
    bytes.windows(3).enumerate().any(|(i, window)| {
        window == b"503"
            && (i == 0 || !bytes[i - 1].is_ascii_digit())
            && (i + 3 == bytes.len() || !bytes[i + 3].is_ascii_digit())
    })
}

fn has_more(page: &SourcePageResult<ComicSummary>) -> bool {
    page.next_cursor.is_some() || page.max_page.is_some_and(|max| page.page < max)
}

pub(super) fn source_page(image: &FavoriteImage) -> Option<PageId> {
    Some(PageId {
        comic_id: image.source_comic_id.clone()?,
        chapter_id: image.source_chapter_id.clone()?,
        index: image.source_page_index?,
    })
}

fn location(image: &FavoriteImage) -> PageLocation {
    PageLocation::LocalFile {
        path: image.local_file_path.clone(),
    }
}

fn plate_menu(image: &FavoriteImage, position: Point<Pixels>) -> ContextMenu {
    let mut menu = ContextMenu::new(position);
    if let Some(page) = source_page(image) {
        menu = menu.item("跳回原漫画此页", move |shell, window, cx| {
            shell.preview(None, cx);
            shell.open_comic(
                page.comic_id.clone(),
                OpenTarget::Page(page.chapter_id.clone(), page.index),
                window,
                cx,
            );
        });
    }
    let id = image.id.clone();
    menu.reveal_file(image.local_file_path.clone())
        .separator()
        .item("移出收藏", move |shell, _, cx| {
            shell.remove_image(id.clone(), cx);
        })
}

struct RemoteFavoritesPayload {
    folders: Option<Vec<FavoriteFolder>>,
    active_folder: Option<String>,
    comics: Result<Option<SourcePageResult<ComicSummary>>, String>,
}

impl AppShell {
    pub(super) fn can_sync_source_favorites(&self, id: &SourceId) -> bool {
        id != &SourceId::local()
            && self.explore.loaded.get(id).is_some_and(|info| {
                let caps = info.descriptor.capabilities;
                let needs_login =
                    caps.account_login || caps.account_cookies || caps.account_webview;
                caps.favorites && (!needs_login || info.account_status.logged_in)
            })
    }

    pub(super) fn can_modify_remote_favorites(&self, id: &SourceId) -> bool {
        self.can_sync_source_favorites(id)
            && self
                .explore
                .loaded
                .get(id)
                .is_some_and(|info| info.descriptor.capabilities.favorites_modifiable)
    }

    fn can_refresh_favorites(&self) -> bool {
        if self.gallery.tab != FavoritesTab::Comics {
            return false;
        }
        self.explore
            .active
            .as_ref()
            .is_some_and(|id| self.can_sync_source_favorites(id))
    }

    pub(super) fn start_favorites(&mut self, cx: &mut Context<Self>) {
        if self.history.current() != &Route::Favorites || self.gallery.tab != FavoritesTab::Comics {
            return;
        }
        let Some(id) = self.explore.active.clone() else {
            return;
        };
        if !self.can_sync_source_favorites(&id) {
            return;
        }
        if !self.gallery.remote_started {
            self.fetch_remote_favorites(id, false, true, cx);
        }
    }

    fn refresh_favorites(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.dropdown.open = None;
        window.focus(&self.focus_handle(), cx);
        let Some(id) = self.explore.active.clone() else {
            return;
        };
        if !self.can_sync_source_favorites(&id) {
            return;
        }
        self.media.reset(self.config.decode_cache_mib, cx);
        self.fetch_remote_favorites(id, false, true, cx);
    }

    fn fetch_remote_favorites(
        &mut self,
        id: SourceId,
        append: bool,
        load_folders: bool,
        cx: &mut Context<Self>,
    ) {
        self.fetch_remote_favorites_attempt(id, append, load_folders, !append, cx);
    }

    fn fetch_remote_favorites_attempt(
        &mut self,
        id: SourceId,
        append: bool,
        load_folders: bool,
        allow_503_retry: bool,
        cx: &mut Context<Self>,
    ) {
        let multi_folder = self
            .explore
            .loaded
            .get(&id)
            .is_some_and(|info| info.descriptor.capabilities.favorites_multi_folder);
        let (page, cursor) = if append {
            if self.gallery.remote_pending.is_some() {
                return;
            }
            let Some(current) = &self.gallery.remote_page else {
                return;
            };
            (current.page.saturating_add(1), current.next_cursor.clone())
        } else {
            self.gallery.remote_gen = self.gallery.remote_gen.wrapping_add(1);
            self.gallery.remote_pending = None;
            self.gallery.remote_page = None;
            self.gallery.comics.scroll.set_offset(point(px(0.), px(0.)));
            (1, None)
        };
        let generation = self.gallery.remote_gen;
        let requested_folder = self.gallery.active_folder.clone();
        self.gallery.remote_started = true;
        cx.notify();
        let source_for_apply = id.clone();
        self.gallery.remote_pending = Some(self.source_job(
            cx,
            move |manager| {
                let (folders, active_folder) = if multi_folder && load_folders {
                    let result = manager.favorite_folders(&id, None)?;
                    let chosen = requested_folder
                        .filter(|cur| result.folders.iter().any(|f| &f.id == cur))
                        .or_else(|| result.folders.first().map(|f| f.id.clone()));
                    (Some(result.folders), chosen)
                } else {
                    (None, requested_folder)
                };
                // Keep discovered folders even if loading the first folder's comics fails.
                let comics = if multi_folder && active_folder.is_none() {
                    Ok(None)
                } else {
                    manager
                        .favorite_comics(&id, active_folder.as_deref(), page, cursor)
                        .map(Some)
                        .map_err(|e| e.to_string())
                };
                Ok(RemoteFavoritesPayload {
                    folders,
                    active_folder,
                    comics,
                })
            },
            move |shell, result, cx| {
                if shell.explore.active.as_ref() != Some(&source_for_apply)
                    || shell.gallery.remote_gen != generation
                {
                    return;
                }
                shell.gallery.remote_pending = None;
                shell.gallery.remote_error = None;
                let transient_503 = match &result {
                    Ok(payload) => payload
                        .comics
                        .as_ref()
                        .err()
                        .is_some_and(|err| is_transient_503(err)),
                    Err(e) => is_transient_503(&e.to_string()),
                };
                if allow_503_retry && transient_503 {
                    let retry_source = source_for_apply.clone();
                    shell.gallery.remote_pending = Some(cx.spawn(async move |shell, cx| {
                        cx.background_executor().timer(STARTUP_503_RETRY_DELAY).await;
                        if let Err(error) = shell.update(cx, |shell, cx| {
                            if shell.explore.active.as_ref() == Some(&retry_source)
                                && shell.gallery.remote_gen == generation
                            {
                                shell.fetch_remote_favorites_attempt(
                                    retry_source,
                                    false,
                                    load_folders,
                                    false,
                                    cx,
                                );
                            }
                        }) {
                            eprintln!("Retrying favorites sync: {error}");
                        }
                    }));
                    return;
                }
                match result {
                    Ok(payload) => {
                        if let Some(folders) = payload.folders {
                            shell.gallery.remote_folder_ids.retain(|(src, folder), _| {
                                src != &source_for_apply
                                    || folders.iter().any(|f| Some(&f.id) == folder.as_ref())
                            });
                            shell.gallery.remote_folders = folders;
                        }
                        shell
                            .gallery
                            .active_folder
                            .clone_from(&payload.active_folder);
                        let key = (source_for_apply.clone(), payload.active_folder);
                        match payload.comics {
                            Ok(Some(mut next_page)) => {
                                if append {
                                    let ids =
                                        shell.gallery.remote_folder_ids.entry(key).or_default();
                                    let mut seen: HashSet<ComicId> =
                                        shell.gallery.remote_page.as_ref().map_or_default(|old| {
                                            old.items.iter().map(|c| c.id.clone()).collect()
                                        });
                                    next_page.items.retain(|c| seen.insert(c.id.clone()));
                                    for comic in &next_page.items {
                                        ids.insert(comic.id.clone());
                                    }
                                    if let Some(old) = &mut shell.gallery.remote_page {
                                        old.items.append(&mut next_page.items);
                                        std::mem::swap(&mut old.items, &mut next_page.items);
                                    }
                                } else {
                                    let fresh: HashSet<_> =
                                        next_page.items.iter().map(|c| c.id.clone()).collect();
                                    shell.gallery.remote_folder_ids.insert(key, fresh);
                                }
                                shell.gallery.remote_page = Some(next_page);
                            }
                            Ok(None) => {
                                shell.gallery.remote_folder_ids.insert(key, HashSet::new());
                                shell.gallery.remote_page = Some(SourcePageResult {
                                    items: Vec::new(),
                                    page: 1,
                                    max_page: Some(1),
                                    next_cursor: None,
                                });
                            }
                            Err(err) => {
                                shell.toast.show(format!("同步收藏失败。{err}"), cx);
                                shell.gallery.remote_error = Some(err);
                            }
                        }
                    }
                    Err(e) => {
                        shell.gallery.remote_error = Some(e.to_string());
                        shell.toast.show(format!("同步收藏失败。{e}"), cx);
                    }
                }
            },
        ));
    }

    pub(super) fn toggle_remote_favorite(
        &mut self,
        summary: &ComicSummary,
        cx: &mut Context<Self>,
    ) {
        let comic = summary.id.clone();
        let source = comic.source_id.clone();
        if self.explore.mutation.is_some() || !self.can_modify_remote_favorites(&source) {
            return;
        }
        let caps = self.explore.loaded[&source].descriptor.capabilities;
        let add = !self.gallery.has_remote_favorite(&comic);
        if !caps.favorites_multi_folder {
            self.commit_favorite(comic, None, add, cx);
        } else if !add {
            let folder = (self.history.current() == &Route::Favorites
                && self.explore.active.as_ref() == Some(&source))
            .then(|| self.gallery.active_folder.clone())
            .flatten();
            self.commit_favorite(comic, folder, false, cx);
        } else {
            let target = comic.clone();
            let route = self.history.current().clone();
            let generation = self.gallery.remote_gen;
            let dialog_gen = self.dialog_gen;
            let epoch = self
                .sources
                .as_ref()
                .map(|manager| manager.cache_generation(&source));
            self.mutate_source(
                cx,
                move |m| m.favorite_folders(&target.source_id, Some(&target.raw_id)),
                move |shell, result, cx| {
                    if generation != shell.gallery.remote_gen
                        || shell.dialog_gen != dialog_gen
                        || shell
                            .sources
                            .as_ref()
                            .is_none_or(|m| Some(m.cache_generation(&source)) != epoch)
                        || shell.history.current() != &route
                        || shell.dialog.is_some()
                    {
                        return;
                    }
                    match result {
                        Ok(result) if !result.favorited.is_empty() => {
                            shell
                                .gallery
                                .reconcile_memberships(&comic, &result.favorited);
                            shell.toast.show("这部漫画已在云端收藏。".into(), cx);
                        }
                        Ok(result) => match result.folders.as_slice() {
                            [] if caps.favorites_can_add_folder => {
                                shell.create_folder_dialog(source, Some(comic), cx);
                            }
                            [] => shell.toast.show("此漫画源没有可用的收藏夹。".into(), cx),
                            [folder] => {
                                shell.commit_favorite(comic, Some(folder.id.clone()), true, cx);
                            }
                            _ => shell.open_dialog(
                                Dialog::Choose {
                                    comic,
                                    folders: result.folders,
                                    can_create: caps.favorites_can_add_folder,
                                },
                                cx,
                            ),
                        },
                        Err(e) => shell.toast.show(format!("读取收藏夹失败。{e}"), cx),
                    }
                },
            );
        }
    }

    pub(super) fn commit_favorite(
        &mut self,
        comic: ComicId,
        folder: Option<String>,
        add: bool,
        cx: &mut Context<Self>,
    ) {
        let target = comic.clone();
        let multi = self
            .explore
            .loaded
            .get(&comic.source_id)
            .is_some_and(|info| info.descriptor.capabilities.favorites_multi_folder);
        self.mutate_source(
            cx,
            move |manager| {
                let source = &target.source_id;
                let memberships = if multi && !add && folder.is_none() {
                    Some(
                        manager
                            .favorite_folders(source, Some(&target.raw_id))?
                            .favorited,
                    )
                } else {
                    None
                };
                let folders = match &memberships {
                    Some(ids) => ids.iter().cloned().map(Some).collect(),
                    None => vec![folder],
                };
                let mut completed = Vec::new();
                for folder in folders {
                    if let Err(error) =
                        manager.add_or_del_favorite(source, &target.raw_id, folder.as_deref(), add)
                    {
                        return Ok((memberships, completed, Some(error)));
                    }
                    completed.push(folder);
                }
                Ok((memberships, completed, None))
            },
            move |shell, result, cx| match result {
                Ok((memberships, completed, error)) => {
                    if let Some(ids) = memberships {
                        shell.gallery.reconcile_memberships(&comic, &ids);
                    }
                    for folder in completed {
                        let set = shell
                            .gallery
                            .remote_folder_ids
                            .entry((comic.source_id.clone(), folder))
                            .or_default();
                        if add {
                            set.insert(comic.clone());
                        } else {
                            set.remove(&comic);
                        }
                    }
                    shell.reload_favorites(&comic.source_id, cx);
                    if let Some(error) = error {
                        shell.toast.show(format!("更新云端收藏失败。{error}"), cx);
                        return;
                    }
                    shell
                        .toast
                        .show(if add { "已收藏" } else { "已取消收藏" }.into(), cx);
                }
                Err(e) => shell.toast.show(format!("更新云端收藏失败。{e}"), cx),
            },
        );
    }

    fn reload_favorites(&mut self, source: &SourceId, cx: &mut Context<Self>) {
        if self.explore.active.as_ref() == Some(source) {
            self.gallery.remote_started = false;
            self.gallery.remote_pending = None;
            self.gallery.remote_page = None;
            self.start_favorites(cx);
        }
    }

    pub(super) fn create_folder(
        &mut self,
        source: SourceId,
        name: String,
        pending: Option<ComicId>,
        cx: &mut Context<Self>,
    ) {
        let id = source.clone();
        self.mutate_source(
            cx,
            move |manager| {
                // The Venera method need not return an ID. Resolve the new ID from the refreshed list.
                let before = manager.favorite_folders(&id, None)?.folders;
                manager.add_favorite_folder(&id, &name)?;
                let after = manager.favorite_folders(&id, None)?.folders;
                let mut added = after
                    .iter()
                    .filter(|f| !before.iter().any(|old| old.id == f.id));
                let folder = added
                    .clone()
                    .find(|f| f.name == name)
                    .or_else(|| {
                        let first = added.next()?;
                        added.next().is_none().then_some(first)
                    })
                    .ok_or_else(|| anyhow::anyhow!("已创建收藏夹，请刷新后确认新收藏夹。"))?;
                let add_error = pending.as_ref().and_then(|comic| {
                    manager
                        .add_or_del_favorite(&id, &comic.raw_id, Some(&folder.id), true)
                        .err()
                        .map(|e| format!("收藏夹已创建，但收藏漫画失败。{e}"))
                });
                Ok((folder.id.clone(), after, pending, add_error))
            },
            move |shell, result, cx| {
                match result {
                    Ok((folder, after, pending, add_error)) => {
                        if shell.explore.active.as_ref() == Some(&source) {
                            shell.gallery.remote_folders = after;
                            shell.gallery.active_folder = Some(folder.clone());
                        }
                        if let Some(error) = add_error {
                            shell.toast.show(error, cx);
                        } else if let Some(comic) = pending {
                            shell
                                .gallery
                                .remote_folder_ids
                                .entry((source.clone(), Some(folder)))
                                .or_default()
                                .insert(comic);
                            shell.toast.show("已创建收藏夹并收藏漫画".into(), cx);
                        } else {
                            shell.toast.show("已创建收藏夹".into(), cx);
                        }
                    }
                    Err(e) => shell.toast.show(format!("新建收藏夹。{e}"), cx),
                }
                shell.reload_favorites(&source, cx);
            },
        );
    }

    pub(super) fn delete_folder(
        &mut self,
        source: SourceId,
        folder: String,
        cx: &mut Context<Self>,
    ) {
        let id = source.clone();
        let deleted = folder.clone();
        self.mutate_source(
            cx,
            move |m| m.delete_favorite_folder(&id, &folder),
            move |shell, result, cx| match result {
                Ok(()) => {
                    shell
                        .gallery
                        .remote_folder_ids
                        .remove(&(source.clone(), Some(deleted.clone())));
                    if shell.explore.active.as_ref() == Some(&source) {
                        shell.gallery.remote_folders.retain(|f| f.id != deleted);
                        if shell.gallery.active_folder.as_deref() == Some(deleted.as_str()) {
                            shell.gallery.active_folder =
                                shell.gallery.remote_folders.first().map(|f| f.id.clone());
                            shell.reload_favorites(&source, cx);
                        }
                    }
                    shell.toast.show("已删除收藏夹".into(), cx);
                }
                Err(e) => shell.toast.show(format!("删除收藏夹失败。{e}"), cx),
            },
        );
    }

    fn remove_image(&mut self, id: FavoriteImageId, cx: &mut Context<Self>) {
        if !self.persistence.removing.insert(id.clone()) {
            return;
        }
        let target = id.clone();
        self.write_db(
            cx,
            "移出收藏",
            move |db| {
                db.remove_favorite_image(&target)?;
                Ok(())
            },
            move |shell, result, cx| {
                shell.persistence.removing.remove(&id);
                if result.is_some()
                    && let Some(image) = shell.forget_image(&id)
                    && let Some(page) = source_page(&image)
                {
                    shell.page_hint(&page, "已取消收藏", cx);
                }
            },
        );
    }

    pub(super) fn forget_image(&mut self, id: &FavoriteImageId) -> Option<FavoriteImage> {
        let index = self
            .favorite_images
            .iter()
            .position(|image| &image.id == id)?;
        self.gallery.lightbox =
            self.gallery
                .lightbox
                .and_then(|current| match current.cmp(&index) {
                    std::cmp::Ordering::Equal => None,
                    std::cmp::Ordering::Greater => Some(current - 1),
                    std::cmp::Ordering::Less => Some(current),
                });
        Some(self.favorite_images.remove(index))
    }

    fn preview(&mut self, index: Option<usize>, cx: &mut Context<Self>) {
        self.gallery.lightbox = index.filter(|&i| i < self.favorite_images.len());
        cx.notify();
    }

    pub(super) fn gallery_key(&mut self, event: &KeyDownEvent, cx: &mut Context<Self>) {
        let Some(index) = self.gallery.lightbox else {
            return;
        };
        let next = match event.keystroke.key.as_str() {
            "escape" => None,
            "left" => Some(index.saturating_sub(1)),
            "right" => Some((index + 1).min(self.favorite_images.len().saturating_sub(1))),
            _ => return,
        };
        cx.stop_propagation();
        self.preview(next, cx);
    }

    pub(super) fn select_folder(
        &mut self,
        source: SourceId,
        folder: String,
        cx: &mut Context<Self>,
    ) {
        self.gallery.active_folder = Some(folder);
        self.fetch_remote_favorites(source, false, false, cx);
    }

    fn sync_button(&self, palette: ThemePalette, cx: &Context<Self>) -> gpui::Stateful<Div> {
        let busy = self.gallery.remote_pending.is_some();
        let failed = !busy && self.gallery.remote_error.is_some();
        let status = if busy {
            "正在同步…"
        } else if failed {
            "同步失败"
        } else if self.gallery.remote_page.is_some() {
            "已同步"
        } else {
            "等待同步"
        };
        button(
            "sync-favorites",
            status,
            palette,
            !busy,
            cx.listener(|shell, _, window, cx| shell.refresh_favorites(window, cx)),
        )
        .h(CONTROL_HEIGHT)
        .px(px(11.))
        .text_size(rems(TEXT_CONTROL))
        .text_color(palette.muted)
        .when(failed, |el| el.bg(palette.surface))
        .child(status)
    }

    fn open_image_directory(&mut self, cx: &mut Context<Self>) {
        if let Err(e) = std::fs::create_dir_all(&self.images_dir).and_then(|()| {
            std::process::Command::new("explorer.exe")
                .arg(&self.images_dir)
                .spawn()
        }) {
            self.toast.show(format!("无法打开图片目录。{e}"), cx);
        }
    }

    pub(super) fn favorites_view(
        &mut self,
        palette: ThemePalette,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Div {
        if let Some(image) = self
            .gallery
            .lightbox
            .and_then(|i| self.favorite_images.get(i))
        {
            let key = location(image);
            self.media.pages(None, &[&key], &[], window, cx);
            return self.lightbox(image, &key, palette, window, cx);
        }
        let tabs = pages::segmented(
            [
                ("漫画", FavoritesTab::Comics),
                ("图片", FavoritesTab::Images),
            ],
            self.gallery.tab,
            palette,
            cx,
            |shell, tab, cx| {
                shell.dropdown.open = None;
                shell.gallery.tab = tab;
                if tab == FavoritesTab::Comics {
                    shell.start_favorites(cx);
                }
                cx.notify();
            },
        );
        let mut header_row = pages::header_row()
            .flex_nowrap()
            .h(CONTROL_HEIGHT)
            .child(tabs);
        let mut top_block = div()
            .flex()
            .flex_col()
            .flex_none()
            .w_full()
            .pl(pages::PAGE_PAD_LEFT)
            .pr(pages::PAGE_PAD_RIGHT)
            .gap(pages::HEADER_GAP);
        if self.gallery.tab == FavoritesTab::Images {
            header_row = header_row.child(pages::pill(
                "open-images",
                "打开图片目录",
                false,
                palette,
                cx.listener(|shell, _, _, cx| shell.open_image_directory(cx)),
            ));
            top_block = top_block.child(header_row);
        } else if let Some(info) = self.explore.info() {
            let id = &info.descriptor.id;
            let caps = info.descriptor.capabilities;
            header_row = header_row.child(self.source_picker(palette, cx));
            if self.can_sync_source_favorites(id) {
                if caps.favorites_multi_folder {
                    let folders = &self.gallery.remote_folders;
                    let current = folders
                        .iter()
                        .find(|f| Some(&f.id) == self.gallery.active_folder.as_ref())
                        .or_else(|| folders.first());
                    header_row = if let Some(folder) = current {
                        header_row.child(self.folder_picker(info, folder, palette, cx))
                    } else if caps.favorites_can_add_folder {
                        header_row.child(self.create_folder_button(id.clone(), palette, cx))
                    } else {
                        header_row.child(
                            div()
                                .text_color(palette.muted)
                                .text_size(rems(TEXT_CONTROL))
                                .child("暂无收藏夹"),
                        )
                    };
                }
                top_block = top_block.child(header_row.child(self.sync_button(palette, cx)));
            } else if caps.favorites {
                let source = id.clone();
                top_block = top_block.child(header_row).child(
                    div()
                        .w_full()
                        .flex()
                        .flex_wrap()
                        .items_center()
                        .gap(px(12.))
                        .p(px(16.))
                        .rounded(px(12.))
                        .bg(palette.surface)
                        .child("登录后可同步云端收藏")
                        .child(
                            primary_button(
                                "login-settings",
                                "前往设置登录",
                                palette,
                                true,
                                cx.listener(move |shell, _, window, cx| {
                                    shell.navigate(Route::Settings, window, cx);
                                    shell.open_source_settings(source.clone(), cx);
                                }),
                            )
                            .h(CONTROL_HEIGHT)
                            .px(px(12.))
                            .text_size(rems(TEXT_CONTROL))
                            .child("前往设置登录"),
                        ),
                );
            } else {
                top_block = top_block
                    .child(header_row)
                    .child("此漫画源不支持云端收藏。");
            }
        } else if !self.explore.loaded.is_empty() {
            top_block = top_block.child(header_row.child(self.source_picker(palette, cx)));
        } else if !self.explore.restoring.is_empty() {
            top_block = top_block.child(header_row.child("加载中…"));
        } else {
            top_block = top_block.child(header_row).child(
                div()
                    .flex()
                    .items_center()
                    .gap(px(12.))
                    .child("暂无可用的在线漫画源")
                    .child(
                        primary_button(
                            "setup-favorites",
                            "前往设置",
                            palette,
                            true,
                            cx.listener(|shell, _, window, cx| shell.manage_sources(window, cx)),
                        )
                        .h(CONTROL_HEIGHT)
                        .px(px(12.))
                        .text_size(rems(TEXT_CONTROL))
                        .child("前往设置"),
                    ),
            );
        }

        let body = div()
            .flex()
            .flex_col()
            .items_start()
            .flex_1()
            .min_h_0()
            .pt(pages::PAGE_PAD_TOP)
            .child(top_block);
        match self.gallery.tab {
            FavoritesTab::Comics => body
                .child(self.favorite_comics_grid(palette, window, cx))
                .child(scrollbar(
                    "favorite-comics-scrollbar",
                    &self.gallery.comics.scroll,
                    palette,
                )),
            FavoritesTab::Images => body.child(self.image_grid(palette, window, cx)),
        }
    }

    fn favorite_comics_grid(
        &mut self,
        palette: ThemePalette,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> gpui::Stateful<Div> {
        let is_remote = self.can_refresh_favorites();
        let items = self
            .gallery
            .remote_page
            .as_ref()
            .filter(|_| is_remote)
            .map_or(&[][..], |p| p.items.as_slice());

        let line = (self.config.font.base_size_px * 1.4).ceil();
        let card_height = (CARD_WIDTH * 1.4).ceil() + 12. + 2. * line;
        let layout = &self.gallery.comics;
        let grid = layout.visible(items.len(), card_height);
        let locations = grid
            .cards
            .clone()
            .filter(|&i| !self.explore.restoring.contains(&items[i].id.source_id))
            .filter_map(|i| items[i].cover.as_ref())
            .collect::<Vec<_>>();
        self.media.thumbnails(&locations, window, cx);

        let content = grid.rows(card_height, |i| {
            let comic = &items[i];
            let subtitle = comic.subtitle.clone().unwrap_or_default();
            let id = comic.id.clone();
            let target = comic.clone();
            button(
                ("fav-comic", i),
                comic.title.clone(),
                palette,
                true,
                cx.listener(move |shell, _, window, cx| {
                    shell.open_comic(id.clone(), OpenTarget::Detail, window, cx);
                }),
            )
            .context_menu(cx, move |shell, position| {
                let id = &target.id;
                let browse = id.clone();
                let mut menu =
                    ContextMenu::new(position).item("查看章节", move |shell, window, cx| {
                        shell.open_comic(browse.clone(), OpenTarget::Detail, window, cx);
                    });
                if shell.reading_progress.contains_key(id) {
                    let start = id.clone();
                    menu = menu.item("从头阅读", move |shell, window, cx| {
                        shell.open_comic(start.clone(), OpenTarget::FirstChapter, window, cx);
                    });
                }
                menu.favorite_comic(shell, target.clone())
            })
            .flex_col()
            .items_start()
            .rounded(px(10.))
            .w(px(CARD_WIDTH))
            .h(px(card_height))
            .line_height(px(line))
            .gap(px(4.))
            .child(self.cover(comic.cover.as_ref(), CARD_WIDTH, palette))
            .child(
                div()
                    .mt(px(4.))
                    .w_full()
                    .truncate()
                    .text_size(rems(TEXT_BODY))
                    .child(comic.title.clone()),
            )
            .when(!subtitle.is_empty(), |el| {
                el.child(
                    div()
                        .w_full()
                        .truncate()
                        .text_color(palette.muted)
                        .text_size(rems(TEXT_CONTROL))
                        .child(subtitle),
                )
            })
            .into_any_element()
        });

        let can_load_more = is_remote
            && self.gallery.remote_pending.is_none()
            && self.gallery.remote_page.as_ref().is_some_and(has_more);
        let active_online = self.explore.active.clone();
        let mut column = div().flex().flex_col().flex_none().w_full().gap(px(16.));
        if is_remote && self.gallery.remote_pending.is_some() && items.is_empty() {
            column = column.child(
                div()
                    .text_size(rems(TEXT_CONTROL))
                    .text_color(palette.muted)
                    .child("正在同步收藏…"),
            );
        }
        if is_remote
            && self.gallery.remote_pending.is_none()
            && items.is_empty()
            && self.gallery.remote_page.is_some()
        {
            column = column.child(
                div()
                    .text_size(rems(TEXT_CONTROL))
                    .text_color(palette.muted)
                    .child("暂无收藏漫画"),
            );
        }
        column = column.child(content);

        let mut footer = None;
        if is_remote && self.gallery.remote_pending.is_some() && !items.is_empty() {
            footer = Some(
                div()
                    .mt(px(16.))
                    .text_size(rems(TEXT_CONTROL))
                    .text_color(palette.muted)
                    .child("正在加载更多…")
                    .into_any_element(),
            );
        } else if can_load_more && let Some(load_id) = active_online {
            footer = Some(
                div()
                    .mt(px(16.))
                    .flex()
                    .justify_start()
                    .child(pages::pill(
                        "fav-more",
                        "加载更多",
                        false,
                        palette,
                        cx.listener(move |shell, _, _, cx| {
                            shell.fetch_remote_favorites(load_id.clone(), true, false, cx);
                        }),
                    ))
                    .into_any_element(),
            );
        }

        div()
            .id("favorite-comics")
            .flex()
            .flex_col()
            .items_start()
            .w_full()
            .flex_1()
            .min_h_0()
            .overflow_y_scroll()
            .track_scroll(&layout.scroll)
            .pl(pages::PAGE_PAD_LEFT)
            .pr(pages::PAGE_PAD_RIGHT)
            .pb(px(36.))
            .pt(px(18.))
            .child(layout.measure(column, cx, |shell| &mut shell.gallery.comics))
            .children(footer)
    }

    fn image_grid(
        &mut self,
        palette: ThemePalette,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Div {
        if self.favorite_images.is_empty() {
            self.media.thumbnails(&[], window, cx);
            return div()
                .w_full()
                .pl(pages::PAGE_PAD_LEFT)
                .pr(pages::PAGE_PAD_RIGHT)
                .pt(pages::PAGE_PAD_TOP)
                .text_color(palette.muted)
                .child("在阅读器中右键选择「收藏此页」，图片会保存在本地。");
        }
        let line = (self.config.font.base_size_px * 1.4).ceil();
        let height = (CARD_WIDTH * 1.4).ceil() + 10. + line;
        let grid = &self.gallery.grid;
        let visible = grid.visible(self.favorite_images.len(), height);
        let locations: Vec<_> = self.favorite_images[visible.cards.clone()]
            .iter()
            .map(location)
            .collect();
        self.media
            .thumbnails(&locations.iter().collect::<Vec<_>>(), window, cx);
        let rows = visible.rows(height, |i| {
            let image = &self.favorite_images[i];
            let target = image.clone();
            let title = image
                .source_comic_title
                .as_ref()
                .map(|title| format!("《{title}》"));
            let reference = image
                .source_page_index
                .filter(|_| title.is_some())
                .map_or_else(
                    || format!("{} × {}", image.width, image.height),
                    |page| format!("p. {:02}", page.saturating_add(1)),
                );
            let key = &locations[i - visible.cards.start];
            let label = format!("{} {reference}", title.as_deref().unwrap_or("收藏画页"));
            button(
                ("plate", i),
                label,
                palette,
                true,
                cx.listener(move |shell, _, window, cx| {
                    window.focus(&shell.focus_handle(), cx);
                    shell.preview(Some(i), cx);
                }),
            )
            .context_menu(cx, move |_, position| plate_menu(&target, position))
            .flex_col()
            .rounded(px(10.))
            .w(px(CARD_WIDTH))
            .h(px(height))
            .gap(px(10.))
            .child(self.cover(Some(key), CARD_WIDTH, palette))
            .child(
                div()
                    .flex()
                    .items_center()
                    .justify_center()
                    .w_full()
                    .gap(px(4.))
                    .text_color(palette.muted)
                    .text_size(rems(TEXT_CONTROL))
                    .line_height(px(line))
                    .when_some(title, |el, title| {
                        el.child(div().min_w_0().truncate().child(title)).child("·")
                    })
                    .child(pages::mono(&self.settings).flex_none().child(reference)),
            )
            .into_any_element()
        });
        let column = div()
            .flex()
            .flex_none()
            .flex_col()
            .w_full()
            .gap(px(20.))
            .child(rows);
        div()
            .w_full()
            .min_h_0()
            .flex_1()
            .flex()
            .child(
                div()
                    .id("plates")
                    .flex()
                    .flex_col()
                    .items_start()
                    .flex_1()
                    .min_h_0()
                    .overflow_y_scroll()
                    .track_scroll(&grid.scroll)
                    .pl(pages::PAGE_PAD_LEFT)
                    .pr(pages::PAGE_PAD_RIGHT)
                    .pt(px(18.))
                    .pb(px(36.))
                    .child(grid.measure(column, cx, |shell| &mut shell.gallery.grid)),
            )
            .child(scrollbar("plates-scrollbar", &grid.scroll, palette))
    }

    fn lightbox(
        &self,
        image: &FavoriteImage,
        key: &PageLocation,
        palette: ThemePalette,
        window: &Window,
        cx: &Context<Self>,
    ) -> Div {
        let target = image.clone();
        let overlay = div()
            .absolute()
            .inset_0()
            .occlude()
            .bg(palette.paper)
            .flex()
            .justify_center()
            .items_center()
            .context_menu(cx, move |_, position| plate_menu(&target, position))
            .child(
                div()
                    .absolute()
                    .inset_0()
                    .id("close-backdrop")
                    .on_click(cx.listener(|shell, _, _, cx| shell.preview(None, cx))),
            );
        let content = match self.media.get(key) {
            Some(Ok(page)) => {
                let sidebar = if self.config.sidebar_collapsed {
                    48.
                } else {
                    self.sidebar_drag
                        .as_ref()
                        .map_or(self.config.sidebar_width_px, crate::ui::SidebarDrag::width)
                };
                let viewport = window.viewport_size().map(f32::from);
                let area = size(
                    (viewport.width - sidebar - 72.).max(1.),
                    (viewport.height - 36. - 72.).max(1.),
                );
                let fit = fitted(area, page.width as f32 / page.height as f32, 1.);
                let target = image.clone();
                page.paint(
                    div()
                        .occlude()
                        .context_menu(cx, move |_, position| plate_menu(&target, position))
                        .flex_none()
                        .w(px(fit.width))
                        .h(px(fit.height)),
                    px(fit.height),
                )
            }
            Some(Err(_)) => div().child(Self::retry_image(key.clone(), 0, palette, cx)),
            None => div().text_color(palette.muted).child("正在加载…"),
        };
        div().size_full().child(
            overlay.child(content).child(
                button(
                    "close-lightbox",
                    "关闭预览",
                    palette,
                    true,
                    cx.listener(|shell, _, _, cx| {
                        shell.preview(None, cx);
                    }),
                )
                .absolute()
                .top(px(8.))
                .right(px(12.))
                .size(CONTROL_HEIGHT)
                .justify_center()
                .child(icon("M6 6l12 12M6 18L18 6", palette.muted, 15.)),
            ),
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use koma_core::{ChapterId, ComicId, SourceId};

    #[test]
    fn shared_source_switch_and_cloud_folder_workflow() -> anyhow::Result<()> {
        use crate::sources::Change;
        use koma_storage::{AppPaths, ConfigStore};
        let dir = tempfile::tempdir()?;
        let paths = AppPaths::under_root(dir.path());
        paths.ensure_all()?;
        let mut scripts = Vec::new();
        for source in ["alpha", "beta"] {
            let path = dir.path().join(format!("{source}.js"));
            let script = r#"class Demo extends ComicSource {
                key="SOURCE"
                name="SOURCE"
                version="1"
                latest={loadNext:()=>({comics:[]})}
                favorites={
                    multiFolder:true,
                    loadFolders:id=>({folders:this.loadData("folders")??{},
                        favorited:id==="existing"?["first","second"]:[]}),
                    addFolder:name=>this.saveData("folders",{...this.loadData("folders"),[name]:name}),
                    deleteFolder:id=>{let folders=this.loadData("folders");delete folders[id];this.saveData("folders",folders)},
                    addOrDelFavorite:(id,folder,add)=>{
                        if (id==="existing") {
                            if (add || folder==="second") throw "blocked";
                            return;
                        }
                        this.saveData("books_"+folder,add?[{id,title:"Demo"}]:[]);
                    },
                    loadComics:(page,folder)=>({comics:this.loadData("books_"+folder)??[],maxPage:1})
                }
            }"#;
            std::fs::write(&path, script.replace("SOURCE", source))?;
            scripts.push(path);
        }
        gpui_platform::headless().run(move |cx| {
            let store = ConfigStore::new(paths.config_file());
            let shell =
                cx.new(|cx| AppShell::new(koma_core::AppConfig::default(), store, &paths, cx));
            cx.spawn(async move |cx| {
                if let Some(job) = shell.update(cx, |s, _| s.persistence.pending.take()) {
                    job.await;
                }
                for script in scripts {
                    if let Some(job) = shell.update(cx, |s, cx| {
                        s.change_source(Change::Import(script), cx);
                        s.explore.mutation.take()
                    }) {
                        job.await;
                    }
                }
                let alpha = SourceId("alpha".into());
                let beta = SourceId("beta".into());
                let mut book = ComicSummary {
                    id: ComicId {
                        source_id: alpha.clone(),
                        raw_id: "one".into(),
                    },
                    title: "Demo".into(),
                    subtitle: None,
                    tags: vec![],
                    cover: None,
                };
                shell.update(cx, |s, cx| {
                    assert_eq!(s.explore.loaded.len(), 2, "{:?}", s.toast.message);
                    s.history.navigate(Route::Explore);
                    s.select_source(Some(alpha.clone()), cx);
                    assert!(!s.gallery.remote_started);
                    s.history.navigate(Route::Favorites);
                    s.start_favorites(cx);
                    assert!(s.gallery.remote_started);
                    assert!(s.can_refresh_favorites());
                    assert_eq!(s.refresh_generation(), None);
                    s.select_source(Some(beta.clone()), cx);
                    assert_eq!(s.explore.info().map(|i| &i.descriptor.id), Some(&beta));
                    assert!(s.gallery.remote_pending.is_some());
                    s.history.navigate(Route::Explore);
                    s.select_source(Some(alpha.clone()), cx);
                    assert!(s.gallery.remote_pending.is_none());
                    s.toggle_remote_favorite(&book, cx);
                });
                if let Some(job) = shell.update(cx, |s, _| s.explore.mutation.take()) {
                    job.await;
                }
                shell.update(cx, |s, cx| {
                    let Some(Dialog::Create { name, pending, .. }) = &s.dialog else {
                        panic!("expected create dialog: {:?}", s.toast.message);
                    };
                    assert_eq!(pending.as_ref(), Some(&book.id));
                    name.update(cx, |input, cx| input.set_text("first".into(), cx));
                    s.submit_dialog(cx);
                });
                if let Some(job) = shell.update(cx, |s, _| s.explore.mutation.take()) {
                    job.await;
                }
                shell.update(cx, |s, cx| {
                    assert!(
                        s.gallery.has_remote_favorite(&book.id),
                        "{:?}",
                        s.toast.message
                    );
                    book.id.raw_id = "two".into();
                    s.toggle_remote_favorite(&book, cx);
                });
                while let Some(job) = shell.update(cx, |s, _| s.explore.mutation.take()) {
                    job.await;
                }
                shell.update(cx, |s, cx| {
                    assert!(s.gallery.has_remote_favorite(&book.id));
                    assert!(s.dialog.is_none());
                    s.create_folder(alpha.clone(), "second".into(), None, cx);
                });
                if let Some(job) = shell.update(cx, |s, _| s.explore.mutation.take()) {
                    job.await;
                }
                shell.update(cx, |s, cx| {
                    // Still on Explore, so no Favorites fetch can mask a discarded creation result.
                    assert_eq!(s.gallery.remote_folders.len(), 2);
                    assert_eq!(s.gallery.active_folder.as_deref(), Some("second"));
                    assert!(s.gallery.remote_folders.iter().any(|f| f.id == "first"));
                    // An uncached comic is already in two folders. First click
                    // learns that state without sending a duplicate add.
                    book.id.raw_id = "existing".into();
                    s.toggle_remote_favorite(&book, cx);
                });
                if let Some(job) = shell.update(cx, |s, _| s.explore.mutation.take()) {
                    job.await;
                }
                shell.update(cx, |s, cx| {
                    assert!(s.dialog.is_none());
                    assert!(s.gallery.has_remote_favorite(&book.id));
                    s.toggle_remote_favorite(&book, cx);
                });
                if let Some(job) = shell.update(cx, |s, _| s.explore.mutation.take()) {
                    job.await;
                }
                shell.update(cx, |s, cx| {
                    let member = |folder: &str| {
                        s.gallery.remote_folder_ids[&(alpha.clone(), Some(folder.into()))]
                            .contains(&book.id)
                    };
                    assert!(!member("first"));
                    assert!(member("second"));
                    assert!(
                        s.toast
                            .message
                            .as_deref()
                            .is_some_and(|m| m.contains("blocked"))
                    );
                    book.id.raw_id = "three".into();
                    s.toggle_remote_favorite(&book, cx);
                });
                if let Some(job) = shell.update(cx, |s, _| s.explore.mutation.take()) {
                    job.await;
                }
                shell.update(cx, |s, cx| {
                    let Some(Dialog::Choose {
                        folders,
                        can_create,
                        ..
                    }) = &s.dialog
                    else {
                        panic!("expected a choice of folders")
                    };
                    assert!(*can_create);
                    assert_eq!(folders.len(), 2);
                    s.dismiss_overlays();
                    assert!(!s.gallery.has_remote_favorite(&book.id));
                    s.history.navigate(Route::Favorites);
                    // Simulate a stale, non-empty folder cache before a forced reload.
                    s.gallery.remote_folders.retain(|f| f.id == "first");
                    s.reload_favorites(&alpha, cx);
                });
                if let Some(job) = shell.update(cx, |s, _| s.gallery.remote_pending.take()) {
                    job.await;
                }
                shell.update(cx, |s, cx| {
                    assert_eq!(s.gallery.remote_folders.len(), 2);
                    assert_eq!(s.gallery.active_folder.as_deref(), Some("second"));
                    let palette = ThemePalette::from(s.config.theme);
                    assert!(s.sync_button(palette, cx).style().background.is_none());
                    s.gallery.remote_error = Some("offline".into());
                    assert_eq!(
                        s.sync_button(palette, cx).style().background,
                        Some(palette.surface.into())
                    );
                    s.delete_folder(alpha, "second".into(), cx);
                });
                if let Some(job) = shell.update(cx, |s, _| s.explore.mutation.take()) {
                    job.await;
                }
                if let Some(job) = shell.update(cx, |s, _| s.gallery.remote_pending.take()) {
                    job.await;
                }
                shell.update(cx, |s, _| {
                    assert_eq!(s.gallery.remote_folders.len(), 1);
                    assert_eq!(s.gallery.active_folder.as_deref(), Some("first"));
                    assert_eq!(
                        s.gallery.remote_page.as_ref().map(|p| p.items.len()),
                        Some(1)
                    );
                });
                shell.update(cx, AppShell::close_services).await;
                cx.update(|cx| cx.quit());
            })
            .detach();
        });
        Ok(())
    }

    #[test]
    fn jump_requires_a_complete_source_and_preserves_page_zero() {
        let page = PageId {
            comic_id: ComicId {
                source_id: SourceId::local(),
                raw_id: "book".into(),
            },
            chapter_id: ChapterId("part".into()),
            index: 0,
        };
        let mut image = FavoriteImage {
            id: FavoriteImageId("hash".into()),
            local_file_path: "plate.png".into(),
            source_comic_id: Some(page.comic_id.clone()),
            source_chapter_id: Some(page.chapter_id.clone()),
            source_comic_title: None,
            source_page_index: Some(0),
            width: 500,
            height: 800,
            added_at_unix: 0,
        };
        assert_eq!(source_page(&image), Some(page));
        image.source_page_index = None;
        assert_eq!(source_page(&image), None);
        image.source_page_index = Some(5);
        image.source_chapter_id = None;
        assert_eq!(source_page(&image), None);
    }

    #[test]
    fn transient_503_matches_standalone_status_code_only() {
        assert!(is_transient_503("Invalid status code: 503"));
        assert!(is_transient_503("Invalid Status Code 503"));
        assert!(is_transient_503("HTTP 503 Service Unavailable"));
        assert!(!is_transient_503("Invalid status code: 210"));
        assert!(!is_transient_503("Login expired"));
        assert!(!is_transient_503("comic 15032 not found"));
    }
}
