use super::chapter_groups;
use crate::{
    router::Route,
    views::{AppShell, persistence::SnapshotState, reader::ReaderView},
};
use gpui::{Window, prelude::*};
use koma_core::{ChapterId, ComicDetail, ComicId, DownloadStatus, ReadingProgress, SourceId};
use koma_storage::{load_chapter_pages, load_comic_detail};

#[derive(Debug, Clone, PartialEq, Eq)]
pub(in crate::views) enum OpenTarget {
    Browse,
    Detail,
    FirstChapter,
    Page(ChapterId, usize),
    History,
    Refresh,
}

#[derive(Default)]
pub(in crate::views) struct OpenSession {
    generation: u64,
    pub(in crate::views) state: OpenState,
}

#[derive(Default)]
pub(in crate::views) enum OpenState {
    #[default]
    Idle,
    Loading {
        comic: ComicId,
        task: gpui::Task<()>,
    },
    WaitingForSource {
        comic: ComicId,
        target: OpenTarget,
    },
    WaitingForSnapshot {
        comic: ComicId,
        pending: PendingSnapshotOpen,
    },
}

pub(in crate::views) enum PendingSnapshotOpen {
    Detail(OpenTarget),
    Pages(ChapterId),
}

impl OpenSession {
    pub(in crate::views) fn comic(&self) -> Option<&ComicId> {
        match &self.state {
            OpenState::Idle => None,
            OpenState::Loading { comic, .. }
            | OpenState::WaitingForSource { comic, .. }
            | OpenState::WaitingForSnapshot { comic, .. } => Some(comic),
        }
    }

    pub(in crate::views) fn cancel(&mut self) -> u64 {
        self.generation += 1;
        if let OpenState::Loading { task, .. } = std::mem::take(&mut self.state) {
            drop(task);
        }
        self.generation
    }

    fn finish(&mut self, generation: u64) -> bool {
        if self.generation != generation {
            return false;
        }
        self.state = OpenState::Idle;
        true
    }

    #[cfg(test)]
    pub(in crate::views) fn take_task(&mut self) -> Option<gpui::Task<()>> {
        if let OpenState::Loading { task, .. } = &mut self.state {
            Some(std::mem::replace(task, gpui::Task::ready(())))
        } else {
            None
        }
    }
}

pub(super) fn chapter_route(comic: &ComicId, chapter: &ChapterId) -> Route {
    Route::Reader {
        comic_id: comic.clone(),
        chapter_id: chapter.clone(),
    }
}

fn valid_progress<'a>(
    detail: &ComicDetail,
    progress: Option<&'a ReadingProgress>,
) -> Option<&'a ReadingProgress> {
    progress.filter(|p| {
        p.comic_id == detail.summary.id && detail.chapters.iter().any(|c| c.id == p.chapter_id)
    })
}

pub(super) fn destination(
    detail: &ComicDetail,
    target: &OpenTarget,
    progress: Option<&ReadingProgress>,
    partial: bool,
) -> (Route, Option<usize>) {
    let id = &detail.summary.id;
    match target {
        OpenTarget::Page(chapter, index) => return (chapter_route(id, chapter), Some(*index)),
        OpenTarget::FirstChapter => {
            if let Some(first) = detail.chapters.first() {
                return (chapter_route(id, &first.id), Some(0));
            }
        }
        OpenTarget::Browse => {
            if let Some(saved) = valid_progress(detail, progress) {
                return (chapter_route(id, &saved.chapter_id), None);
            }
            if let [only] = detail.chapters.as_slice()
                && !(partial && progress.is_some_and(|p| &p.comic_id == id))
            {
                return (chapter_route(id, &only.id), None);
            }
        }
        OpenTarget::History | OpenTarget::Refresh | OpenTarget::Detail => {}
    }
    (Route::ComicDetail(id.clone()), None)
}

// Local IDs come from fs::canonicalize. Explorer expects ordinary drive and UNC paths.
pub(super) fn explorer_path(path: &str) -> String {
    if let Some(network) = path.strip_prefix(r"\\?\UNC\") {
        format!(r"\\{network}")
    } else {
        path.strip_prefix(r"\\?\").unwrap_or(path).to_owned()
    }
}

impl AppShell {
    pub(in crate::views) fn open_in_explorer(
        path: impl FnOnce() -> anyhow::Result<std::path::PathBuf> + Send + 'static,
        select: bool,
        cx: &mut Context<Self>,
    ) {
        cx.spawn(async move |shell, cx| {
            let result = cx
                .background_spawn(async move {
                    let path = path()?;
                    let mut command = std::process::Command::new("explorer.exe");
                    if select {
                        std::fs::metadata(&path)?;
                    } else {
                        std::fs::create_dir_all(&path)?;
                    }
                    let path = path
                        .to_str()
                        .ok_or_else(|| anyhow::anyhow!("路径无法转换为文本。"))?;
                    let mut normalized = explorer_path(path);
                    while normalized.len() > 3 && normalized.ends_with('\\') {
                        normalized.pop();
                    }
                    anyhow::ensure!(!normalized.contains('"'), "路径包含无效字符。");
                    #[cfg(windows)]
                    {
                        use std::os::windows::process::CommandExt;
                        let quoted = if normalized.ends_with('\\')
                            && !normalized.contains([',', ' ', '\t'])
                        {
                            normalized
                        } else {
                            let trailing =
                                normalized.chars().rev().take_while(|&c| c == '\\').count();
                            let pad = "\\".repeat(trailing);
                            format!("\"{normalized}{pad}\"")
                        };
                        if select {
                            command.raw_arg(format!("/select,{quoted}"));
                        } else {
                            command.raw_arg(quoted);
                        }
                    }
                    #[cfg(not(windows))]
                    {
                        if select {
                            command.arg("/select,");
                        }
                        command.arg(normalized);
                    }
                    command.spawn()?;
                    Ok::<_, anyhow::Error>(())
                })
                .await;
            if let Err(error) = result {
                let _ = shell.update(cx, |shell, cx| {
                    shell
                        .toast
                        .show(format!("无法在资源管理器中打开。{error}"), cx);
                });
            }
        })
        .detach();
    }

    pub(in crate::views) fn open_status(&self) -> Option<String> {
        self.open.comic().is_some().then(|| "正在加载…".to_owned())
    }

    pub(in crate::views) fn refresh_detail(&mut self, cx: &mut Context<Self>) {
        if let Route::ComicDetail(id) = self.history.current().clone() {
            if id.source_id.0 == SourceId::LOCAL {
                self.media.reset(self.config.decode_cache_mib, cx);
            }
            self.load_detail(id, OpenTarget::Refresh, cx);
        }
    }

    pub(in crate::views) fn open_comic(
        &mut self,
        comic: ComicId,
        target: OpenTarget,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        window.focus(&self.focus_handle(), cx);
        if comic.source_id.0 != SourceId::LOCAL && target == OpenTarget::Detail {
            self.navigate(Route::ComicDetail(comic), window, cx);
        } else {
            self.load_detail(comic, target, cx);
        }
    }

    pub(in crate::views) fn resume_snapshot_open(&mut self, cx: &mut Context<Self>) {
        if let OpenState::WaitingForSnapshot { comic, pending } = &self.open.state {
            match pending {
                PendingSnapshotOpen::Detail(target) => {
                    self.load_detail(comic.clone(), target.clone(), cx);
                }
                PendingSnapshotOpen::Pages(chapter) => {
                    self.load_pages(comic.clone(), chapter.clone(), None, cx);
                }
            }
        }
    }

    fn awaiting_source(&self, id: &SourceId) -> bool {
        self.explore.restoring.contains(id)
            || (id.0 != SourceId::LOCAL
                && self.sources.is_none()
                && self.persistence.snapshot_state == SnapshotState::Loading)
    }

    fn required_chapter<'a>(&'a self, target: &'a OpenTarget) -> Option<&'a ChapterId> {
        match (target, self.history.current()) {
            (OpenTarget::Page(chapter, _), _)
            | (
                OpenTarget::History,
                Route::Reader {
                    chapter_id: chapter,
                    ..
                },
            ) => Some(chapter),
            _ => None,
        }
    }

    pub(in crate::views) fn settle_source_open(&mut self, cx: &mut Context<Self>) {
        let OpenState::WaitingForSource { comic, target } = &self.open.state else {
            return;
        };
        let id = &comic.source_id;
        if self.explore.restoring.contains(id) {
            return;
        }
        if self.explore.loaded.contains_key(id)
            || self.downloaded_detail(comic).is_some_and(|detail| {
                self.required_chapter(target)
                    .is_none_or(|chapter| detail.chapters.iter().any(|c| &c.id == chapter))
            })
        {
            self.load_detail(comic.clone(), target.clone(), cx);
        } else {
            // A failed restore has already shown the more specific source error.
            if !self.explore.broken.contains_key(id) {
                self.toast
                    .show("无法打开漫画。漫画源不可用或已禁用。".into(), cx);
            }
            self.open.cancel();
            cx.notify();
        }
    }

    // The shell owns a single navigation task. Replacing or dropping it
    // cancels delivery of results from a previous click or history entry.
    pub(in crate::views) fn load_detail(
        &mut self,
        comic: ComicId,
        target: OpenTarget,
        cx: &mut Context<Self>,
    ) {
        let force_refresh = target == OpenTarget::Refresh;
        let sources = self.sources.clone();
        let fallback = self.downloaded_detail(&comic);
        cx.notify();
        let generation = self.open.cancel();
        if target == OpenTarget::Browse
            && self.persistence.snapshot_state == SnapshotState::Loading
            && !self.reading_progress.contains_key(&comic)
        {
            self.open.state = OpenState::WaitingForSnapshot {
                comic,
                pending: PendingSnapshotOpen::Detail(target),
            };
            return;
        }
        let requested = if target == OpenTarget::Browse {
            self.reading_progress.get(&comic).map(|p| &p.chapter_id)
        } else {
            self.required_chapter(&target)
        };
        if self.awaiting_source(&comic.source_id)
            && fallback.as_ref().is_none_or(|detail| {
                requested.is_some_and(|id| !detail.chapters.iter().any(|c| &c.id == id))
            })
        {
            self.open.state = OpenState::WaitingForSource { comic, target };
            return;
        }
        let pending_comic = comic.clone();
        let task = cx.spawn(async move |shell, cx| {
            let result = cx
                .background_spawn(async move {
                    if comic.source_id.0 == SourceId::LOCAL {
                        Ok(load_comic_detail(&comic)?)
                    } else {
                        let manager = sources.ok_or_else(|| anyhow::anyhow!("漫画源尚未加载。"))?;
                        if force_refresh {
                            manager.invalidate_comic_metadata(&comic);
                            manager.detail_with_refresh(&comic, true)
                        } else {
                            manager.detail(&comic)
                        }
                    }
                })
                .await;
            if let Err(error) = shell.update(cx, |shell, cx| {
                if !shell.open.finish(generation) {
                    return;
                }
                let partial = result.is_err();
                let result = result.or_else(|error| {
                    if fallback.is_some() {
                        eprintln!("Using downloaded chapters after detail failure: {error}");
                    }
                    fallback.ok_or(error)
                });
                match result {
                    Ok(detail) => {
                        let mut start = None;
                        if !matches!(target, OpenTarget::History | OpenTarget::Refresh) {
                            let progress = shell.reading_progress.get(&detail.summary.id);
                            let (route, page) = destination(&detail, &target, progress, partial);
                            start = page;
                            shell.dismiss_overlays();
                            shell.history.navigate(route);
                        }
                        let groups = chapter_groups(&detail.chapters);
                        shell.chapter_group = shell
                            .reading_progress
                            .get(&detail.summary.id)
                            .and_then(|p| detail.chapters.iter().find(|c| c.id == p.chapter_id))
                            .and_then(|c| groups.iter().position(|g| *g == c.group.as_deref()))
                            .unwrap_or_default();
                        shell.set_detail(Some(detail));
                        shell.restore_chapter_scroll(cx);
                        if let Route::Reader {
                            comic_id,
                            chapter_id,
                        } = shell.history.current()
                        {
                            shell.load_pages(comic_id.clone(), chapter_id.clone(), start, cx);
                        }
                    }
                    Err(error) => shell.toast.show(format!("无法打开漫画。{error}"), cx),
                }
                cx.notify();
            }) {
                eprintln!("Updating comic: {error}");
            }
        });
        self.open.state = OpenState::Loading {
            comic: pending_comic,
            task,
        };
    }

    fn wait_for_chapter(&mut self, comic: ComicId, chapter: ChapterId, start: Option<usize>) {
        let index = start.unwrap_or_else(|| {
            self.reading_progress
                .get(&comic)
                .filter(|p| p.chapter_id == chapter)
                .map_or(0, |p| p.page_index)
        });
        self.open.state = OpenState::WaitingForSource {
            comic,
            target: OpenTarget::Page(chapter, index),
        };
    }

    pub(in crate::views) fn load_pages(
        &mut self,
        comic: ComicId,
        chapter: ChapterId,
        start: Option<usize>,
        cx: &mut Context<Self>,
    ) {
        let sources = self.sources.clone();
        let offline = self.downloads.as_ref().and_then(|manager| {
            let task = manager
                .task(&comic, &chapter)
                .filter(|t| t.status == DownloadStatus::Completed)?
                .clone();
            Some((manager.reader(), task))
        });
        let generation = self.open.cancel();
        if start.is_none()
            && self.persistence.snapshot_state == SnapshotState::Loading
            && !self.reading_progress.contains_key(&comic)
        {
            self.open.state = OpenState::WaitingForSnapshot {
                comic,
                pending: PendingSnapshotOpen::Pages(chapter),
            };
            return;
        }
        if offline.is_none() && self.awaiting_source(&comic.source_id) {
            self.wait_for_chapter(comic, chapter, start);
            return;
        }
        let comic_id = comic.clone();
        let chapter_id = chapter.clone();
        let pending_comic = comic.clone();
        let task = cx.spawn(async move |shell, cx| {
            let result = cx
                .background_spawn(async move {
                    let pages = if comic.source_id.0 == SourceId::LOCAL {
                        load_chapter_pages(&comic, &chapter)?
                    } else if let Some(pages) = offline
                        .as_ref()
                        .and_then(|(reader, task)| reader.offline_chapter_pages(task))
                    {
                        pages
                    } else {
                        let manager = sources.ok_or_else(|| anyhow::anyhow!("漫画源尚未加载。"))?;
                        manager
                            .runtime
                            .block_on(manager.load_chapter_pages(&comic, &chapter))?
                    };
                    Ok::<_, anyhow::Error>((comic, chapter, pages))
                })
                .await;
            if let Err(error) = shell.update(cx, |shell, cx| {
                if !shell.open.finish(generation) {
                    return;
                }
                match result {
                    Ok((comic, chapter, pages)) if !pages.is_empty() => {
                        let saved = shell
                            .reading_progress
                            .get(&comic)
                            .filter(|p| p.chapter_id == chapter);
                        let position = start.map_or_else(
                            || saved.map_or((0, 0.), |p| (p.page_index, p.scroll_fraction)),
                            |index| (index, 0.),
                        );
                        if start.is_some_and(|i| i >= pages.len()) {
                            shell.toast.show("原漫画中已找不到这一页。".into(), cx);
                            cx.notify();
                            return;
                        }
                        let mode = shell
                            .comic_reading_modes
                            .get(&comic)
                            .copied()
                            .unwrap_or(shell.config.default_reading_mode);
                        let direction = shell
                            .comic_reading_directions
                            .get(&comic)
                            .copied()
                            .unwrap_or(shell.config.default_reading_direction);
                        let mut reader = ReaderView::new(comic, chapter, pages, mode, position);
                        reader.set_direction(direction);
                        shell.reader = Some(reader);
                        shell.begin_progress(cx);
                    }
                    Ok(_) => shell.toast.show("本话没有可阅读的页面。".into(), cx),
                    Err(error) => {
                        if comic_id.source_id.0 != SourceId::LOCAL
                            && shell.explore.restoring.contains(&comic_id.source_id)
                        {
                            shell.wait_for_chapter(comic_id, chapter_id, start);
                        } else {
                            shell.toast.show(format!("无法打开章节。{error}"), cx);
                        }
                    }
                }
                cx.notify();
            }) {
                eprintln!("Updating chapter: {error}");
            }
        });
        self.open.state = OpenState::Loading {
            comic: pending_comic,
            task,
        };
    }
}
