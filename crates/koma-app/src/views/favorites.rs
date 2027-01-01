mod plates;
mod remote;
#[cfg(test)]
mod tests;

use super::{AppShell, grid::Grid, pages};
use crate::{
    router::Route,
    theme::{TEXT_CONTROL, ThemePalette},
    ui::{CONTROL_HEIGHT, primary_button, scrollbar},
};
use gpui::{Div, Task, Window, div, point, prelude::*, px, rems};
use koma_core::{
    ComicId, ComicSummary, FavoriteFolder, FavoriteImage, SourceId, SourcePageResult, model::PageId,
};
use plates::location;
use std::collections::{HashMap, HashSet};

#[derive(Clone, Copy, Default, PartialEq, Eq)]
enum FavoritesTab {
    #[default]
    Comics,
    Images,
}

type FolderKey = (SourceId, Option<String>);

type RemotePage = SourcePageResult<ComicSummary>;

#[derive(Default)]
enum RemoteSyncState {
    #[default]
    Idle,
    Loading {
        _task: Task<()>,
        previous: Option<RemotePage>,
    },
    Ready(RemotePage),
    Failed {
        message: String,
        previous: Option<RemotePage>,
    },
}

impl RemoteSyncState {
    fn page(&self) -> Option<&RemotePage> {
        match self {
            Self::Idle => None,
            Self::Ready(page) => Some(page),
            Self::Loading { previous, .. } | Self::Failed { previous, .. } => previous.as_ref(),
        }
    }

    fn take_page(&mut self) -> Option<RemotePage> {
        match std::mem::take(self) {
            Self::Idle => None,
            Self::Ready(page) => Some(page),
            Self::Loading { previous, .. } | Self::Failed { previous, .. } => previous,
        }
    }

    fn busy(&self) -> bool {
        matches!(self, Self::Loading { .. })
    }

    #[cfg(test)]
    fn take_task(&mut self) -> Option<Task<()>> {
        if let Self::Loading { _task: task, .. } = self {
            Some(std::mem::replace(task, Task::ready(())))
        } else {
            None
        }
    }
}

#[derive(Default)]
pub(super) struct Gallery {
    tab: FavoritesTab,
    comics: Grid,
    grid: Grid,
    pub(super) lightbox: Option<usize>,
    pub(super) remote_folders: Vec<FavoriteFolder>,
    active_folder: Option<String>,
    remote: RemoteSyncState,
    /// Remote membership tracked per `(source_id, folder_id)` so multi-folder
    /// sources never conflate folders and refresh replaces stale snapshots.
    remote_folder_ids: HashMap<FolderKey, HashSet<ComicId>>,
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
        self.remote_folders.clear();
        self.active_folder = None;
        self.reset_sync();
    }

    fn reset_sync(&mut self) {
        self.remote_gen = self.remote_gen.wrapping_add(1);
        self.remote = RemoteSyncState::Idle;
        self.comics.scroll.set_offset(point(px(0.), px(0.)));
    }
}

pub(super) fn source_page(image: &FavoriteImage) -> Option<PageId> {
    Some(PageId {
        comic_id: image.source_comic_id.clone()?,
        chapter_id: image.source_chapter_id.clone()?,
        index: image.source_page_index?,
    })
}

impl AppShell {
    /// None means that the source cannot currently be edited. A login or
    /// network failure must never change which store owns the comic.
    pub(super) fn favorite_state(&self, id: &ComicId) -> Option<bool> {
        let info = self.explore.loaded.get(&id.source_id)?;
        if let Some(local) = &info.local_favorites {
            return Some(local.as_ref().ok()?.iter().any(|book| &book.id == id));
        }
        self.can_modify_remote_favorites(&id.source_id)
            .then(|| self.gallery.has_remote_favorite(id))
    }

    pub(super) fn toggle_favorite(&mut self, summary: &ComicSummary, cx: &mut Context<Self>) {
        if self.explore.mutation.is_some() {
            self.toast.show("漫画源正在保存，请稍后再试。".into(), cx);
            return;
        }
        let source = &summary.id.source_id;
        let Some(info) = self.explore.loaded.get(source) else {
            return;
        };
        let Some(local) = &info.local_favorites else {
            self.toggle_remote_favorite(summary, cx);
            return;
        };
        let Ok(books) = local else { return };
        let add = !books.iter().any(|book| book.id == summary.id);
        let book = summary.clone();
        self.mutate_source(
            cx,
            move |manager| {
                manager.set_local_favorite(book.clone(), add, super::persistence::timestamp())?;
                Ok(book)
            },
            move |shell, result, cx| match result {
                Ok(book) => {
                    let Some(Ok(books)) = shell
                        .explore
                        .loaded
                        .get_mut(&book.id.source_id)
                        .and_then(|info| info.local_favorites.as_mut())
                    else {
                        return;
                    };
                    if add {
                        books.insert(0, book);
                    } else {
                        books.retain(|item| item.id != book.id);
                    }
                    shell
                        .toast
                        .show(if add { "已收藏" } else { "已取消收藏" }.into(), cx);
                }
                Err(error) => shell.toast.show(format!("更新本地收藏失败。{error}"), cx),
            },
        );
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
                shell.close_popovers();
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
            } else if let Some(local) = &info.local_favorites {
                top_block = top_block.child(
                    header_row.child(
                        div()
                            .id("local-favorites")
                            .debug_selector(|| "local-favorites".into())
                            .flex()
                            .items_center()
                            .h(CONTROL_HEIGHT)
                            .px(px(11.))
                            .text_size(rems(TEXT_CONTROL))
                            .text_color(palette.muted)
                            .child("本地收藏"),
                    ),
                );
                if let Err(error) = local {
                    top_block = top_block.child(format!("读取本地收藏失败。{error}"));
                }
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
                    .child(if caps.favorites_unconfirmed {
                        "漫画源初始化未完成，暂时无法确认收藏功能。"
                    } else {
                        "此漫画源不支持云端收藏。"
                    });
            }
        } else if !self.explore.loaded.is_empty() {
            top_block = top_block.child(header_row.child(self.source_picker(palette, cx)));
        } else if !self.explore.restoring.is_empty() {
            top_block = top_block.child(header_row.child("加载中…"));
        } else {
            top_block = top_block
                .child(header_row)
                .child(pages::empty_sources_cta_with_id(
                    "setup-favorites",
                    palette,
                    cx,
                ));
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
}
