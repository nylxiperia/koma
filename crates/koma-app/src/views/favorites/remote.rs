use super::{FavoritesTab, RemoteSyncState};
use crate::{
    router::Route,
    theme::{TEXT_CONTROL, ThemePalette},
    ui::{CONTROL_HEIGHT, ContextMenu, ContextMenuExt, button},
    views::{AppShell, detail::OpenTarget, dialogs::Dialog, grid::card_metrics, pages},
};
use gpui::{Div, Window, div, prelude::*, px, rems};
use koma_core::{ComicId, ComicSummary, FavoriteFolder, SourceId, SourcePageResult};
use std::collections::HashSet;

const STARTUP_503_RETRY_DELAY: std::time::Duration = std::time::Duration::from_millis(800);

pub(super) fn is_transient_503(message: &str) -> bool {
    let bytes = message.as_bytes();
    bytes.windows(3).enumerate().any(|(i, window)| {
        window == b"503"
            && (i == 0 || !bytes[i - 1].is_ascii_digit())
            && (i + 3 == bytes.len() || !bytes[i + 3].is_ascii_digit())
    })
}

struct RemoteFavoritesPayload {
    folders: Option<Vec<FavoriteFolder>>,
    active_folder: Option<String>,
    comics: Result<Option<SourcePageResult<ComicSummary>>, String>,
}

impl AppShell {
    pub(in crate::views) fn can_sync_source_favorites(&self, id: &SourceId) -> bool {
        id != &SourceId::local()
            && self.explore.loaded.get(id).is_some_and(|info| {
                let caps = info.descriptor.capabilities;
                let needs_login =
                    caps.account_login || caps.account_cookies || caps.account_webview;
                caps.favorites && (!needs_login || info.account_status.logged_in)
            })
    }

    pub(in crate::views) fn can_modify_remote_favorites(&self, id: &SourceId) -> bool {
        self.can_sync_source_favorites(id)
            && self
                .explore
                .loaded
                .get(id)
                .is_some_and(|info| info.descriptor.capabilities.favorites_modifiable)
    }

    pub(super) fn can_refresh_favorites(&self) -> bool {
        if self.gallery.tab != FavoritesTab::Comics {
            return false;
        }
        self.explore
            .active
            .as_ref()
            .is_some_and(|id| self.can_sync_source_favorites(id))
    }

    pub(in crate::views) fn start_favorites(&mut self, cx: &mut Context<Self>) {
        if self.history.current() != &Route::Favorites || self.gallery.tab != FavoritesTab::Comics {
            return;
        }
        let Some(id) = self.explore.active.clone() else {
            return;
        };
        if !self.can_sync_source_favorites(&id) {
            return;
        }
        if matches!(self.gallery.remote, RemoteSyncState::Idle) {
            self.fetch_remote_favorites(id, false, true, cx);
        }
    }

    fn refresh_favorites(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.close_popovers();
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
        if !append && !matches!(self.gallery.remote, RemoteSyncState::Idle) {
            self.gallery.reset_sync();
        }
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
            if self.gallery.remote.busy() {
                return;
            }
            let Some(current) = self.gallery.remote.page() else {
                return;
            };
            (current.page.saturating_add(1), current.next_cursor.clone())
        } else {
            (1, None)
        };
        let generation = self.gallery.remote_gen;
        let requested_folder = self.gallery.active_folder.clone();
        cx.notify();
        let source_for_apply = id.clone();
        let task = self.source_job(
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
                let mut previous = shell.gallery.remote.take_page();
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
                    let task = cx.spawn(async move |shell, cx| {
                        cx.background_executor()
                            .timer(STARTUP_503_RETRY_DELAY)
                            .await;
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
                    });
                    shell.gallery.remote = RemoteSyncState::Loading {
                        _task: task,
                        previous,
                    };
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
                                        previous.as_ref().map_or_default(|old| {
                                            old.items.iter().map(|c| c.id.clone()).collect()
                                        });
                                    next_page.items.retain(|c| seen.insert(c.id.clone()));
                                    for comic in &next_page.items {
                                        ids.insert(comic.id.clone());
                                    }
                                    if let Some(old) = &mut previous {
                                        old.items.append(&mut next_page.items);
                                        std::mem::swap(&mut old.items, &mut next_page.items);
                                    }
                                } else {
                                    let fresh: HashSet<_> =
                                        next_page.items.iter().map(|c| c.id.clone()).collect();
                                    shell.gallery.remote_folder_ids.insert(key, fresh);
                                }
                                shell.gallery.remote = RemoteSyncState::Ready(next_page);
                            }
                            Ok(None) => {
                                shell.gallery.remote_folder_ids.insert(key, HashSet::new());
                                shell.gallery.remote = RemoteSyncState::Ready(SourcePageResult {
                                    items: Vec::new(),
                                    page: 1,
                                    max_page: Some(1),
                                    next_cursor: None,
                                });
                            }
                            Err(err) => {
                                shell.toast.show(format!("同步收藏失败。{err}"), cx);
                                shell.gallery.remote = RemoteSyncState::Failed {
                                    message: err,
                                    previous,
                                };
                            }
                        }
                    }
                    Err(e) => {
                        shell.gallery.remote = RemoteSyncState::Failed {
                            message: e.to_string(),
                            previous,
                        };
                        shell.toast.show(format!("同步收藏失败。{e}"), cx);
                    }
                }
            },
        );
        self.gallery.remote = RemoteSyncState::Loading {
            _task: task,
            previous: self.gallery.remote.take_page(),
        };
    }

    pub(in crate::views) fn toggle_remote_favorite(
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
            let dialog_gen = self.dialog.generation;
            let epoch = self
                .sources
                .as_ref()
                .map(|manager| manager.cache_generation(&source));
            self.mutate_source(
                cx,
                move |m| m.favorite_folders(&target.source_id, Some(&target.raw_id)),
                move |shell, result, cx| {
                    if generation != shell.gallery.remote_gen
                        || shell.dialog.generation != dialog_gen
                        || shell
                            .sources
                            .as_ref()
                            .is_none_or(|m| Some(m.cache_generation(&source)) != epoch)
                        || shell.history.current() != &route
                        || shell.dialog.current().is_some()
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

    pub(in crate::views) fn commit_favorite(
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

    pub(super) fn reload_favorites(&mut self, source: &SourceId, cx: &mut Context<Self>) {
        if self.explore.active.as_ref() == Some(source) {
            self.gallery.reset_sync();
            self.start_favorites(cx);
        }
    }

    pub(in crate::views) fn create_folder(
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

    pub(in crate::views) fn delete_folder(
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

    pub(in crate::views) fn select_folder(
        &mut self,
        source: SourceId,
        folder: String,
        cx: &mut Context<Self>,
    ) {
        self.gallery.active_folder = Some(folder);
        self.fetch_remote_favorites(source, false, false, cx);
    }

    pub(super) fn sync_button(
        &self,
        palette: ThemePalette,
        cx: &Context<Self>,
    ) -> gpui::Stateful<Div> {
        let busy = self.gallery.remote.busy();
        let failed = matches!(self.gallery.remote, RemoteSyncState::Failed { .. });
        let status = match self.gallery.remote {
            RemoteSyncState::Idle => "等待同步",
            RemoteSyncState::Loading { .. } => "正在同步…",
            RemoteSyncState::Ready(_) => "已同步",
            RemoteSyncState::Failed { .. } => "同步失败",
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

    pub(super) fn favorite_comics_grid(
        &mut self,
        palette: ThemePalette,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> gpui::Stateful<Div> {
        let is_remote = self.can_refresh_favorites();
        let local = self
            .explore
            .info()
            .and_then(|info| info.local_favorites.as_ref())
            .and_then(|result| result.as_deref().ok());
        let items = if is_remote {
            self.gallery
                .remote
                .page()
                .map_or(&[][..], |p| p.items.as_slice())
        } else {
            local.unwrap_or_default()
        };

        let (line, card_height) = card_metrics(self.config.font.base_size_px);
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
            let id = comic.id.clone();
            let target = comic.clone();
            let card = button(
                ("fav-comic", i),
                comic.title.clone(),
                palette,
                true,
                cx.listener(move |shell, _, window, cx| {
                    shell.open_comic(id.clone(), OpenTarget::Detail, window, cx);
                }),
            )
            .debug_selector(move || format!("favorite-comic-{i}"))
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
            });
            self.comic_card(
                card,
                comic.cover.as_ref(),
                comic.title.clone(),
                comic.subtitle.clone().filter(|s| !s.is_empty()),
                (line, card_height),
                palette,
            )
        });

        let can_load_more = is_remote
            && !self.gallery.remote.busy()
            && self.gallery.remote.page().is_some_and(pages::has_more);
        let active_online = self.explore.active.clone();
        let mut column = div().flex().flex_col().flex_none().w_full().gap(px(16.));
        if is_remote
            && let RemoteSyncState::Failed {
                message,
                previous: None,
            } = &self.gallery.remote
        {
            column = column.child(
                div()
                    .flex()
                    .flex_col()
                    .items_start()
                    .gap(pages::HEADER_GAP)
                    .text_size(rems(TEXT_CONTROL))
                    .text_color(palette.muted)
                    .child(format!("同步云端收藏失败。{message}"))
                    .child(
                        pages::pill(
                            "retry-favorites",
                            "重试",
                            false,
                            palette,
                            cx.listener(|shell, _, window, cx| shell.refresh_favorites(window, cx)),
                        )
                        .debug_selector(|| "retry-favorites".into()),
                    ),
            );
        }
        if is_remote && self.gallery.remote.busy() && items.is_empty() {
            column = column.child(
                div()
                    .text_size(rems(TEXT_CONTROL))
                    .text_color(palette.muted)
                    .child("正在同步收藏…"),
            );
        }
        if items.is_empty()
            && (local.is_some()
                || (is_remote && matches!(self.gallery.remote, RemoteSyncState::Ready(_))))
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
        if is_remote && self.gallery.remote.busy() && !items.is_empty() {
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
}
