use super::chapter_groups;
use crate::{
    router::Route,
    views::{AppShell, reader::ReaderView},
};
use gpui::{Window, prelude::*};
use koma_core::{ChapterId, ComicDetail, ComicId, DownloadStatus, ReadingProgress, SourceId};
use koma_storage::{load_chapter_pages, load_comic_detail};

#[derive(Clone, PartialEq, Eq)]
pub(in crate::views) enum OpenTarget {
    Browse,
    Detail,
    FirstChapter,
    Page(ChapterId, usize),
    History,
    Refresh,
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

pub(in crate::views) fn reveal_path(raw: &str) {
    let path = explorer_path(raw);
    if let Err(error) = std::process::Command::new("explorer.exe")
        .arg("/select,")
        .arg(&path)
        .status()
    {
        eprintln!("Could not show {path} in Explorer: {error}");
    }
}

impl AppShell {
    pub(in crate::views) fn open_status(&self) -> Option<String> {
        (self.opening.is_some() || self.waiting_for_source.is_some())
            .then(|| "正在加载…".to_owned())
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

    pub(in crate::views) fn cancel_open(&mut self) {
        self.opening_gen += 1;
        self.opening = None;
        self.opening_comic = None;
        self.waiting_for_source = None;
    }

    fn begin_open(&mut self, comic: &ComicId) -> u64 {
        self.cancel_open();
        self.opening_comic = Some(comic.clone());
        self.opening_gen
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
        let generation = self.begin_open(&comic);
        let requested = match (&target, self.history.current()) {
            (OpenTarget::Page(chapter, _), _)
            | (
                OpenTarget::History,
                Route::Reader {
                    chapter_id: chapter,
                    ..
                },
            ) => Some(chapter),
            (OpenTarget::Browse, _) => self.reading_progress.get(&comic).map(|p| &p.chapter_id),
            _ => None,
        };
        if self.explore.restoring.contains(&comic.source_id)
            && fallback.as_ref().is_none_or(|detail| {
                requested.is_some_and(|id| !detail.chapters.iter().any(|c| &c.id == id))
            })
        {
            self.waiting_for_source = Some((comic, target));
            return;
        }
        self.opening = Some(cx.spawn(async move |shell, cx| {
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
                if shell.opening_gen != generation {
                    return;
                }
                shell.opening = None;
                shell.opening_comic = None;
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
        }));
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
        let comic_id = comic.clone();
        let chapter_id = chapter.clone();
        let generation = self.begin_open(&comic);
        self.opening = Some(cx.spawn(async move |shell, cx| {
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
                if shell.opening_gen != generation {
                    return;
                }
                shell.opening = None;
                shell.opening_comic = None;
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
                            && (shell.sources.is_none()
                                || shell.explore.restoring.contains(&comic_id.source_id))
                        {
                            let target = OpenTarget::Page(
                                chapter_id.clone(),
                                start.unwrap_or_else(|| {
                                    shell
                                        .reading_progress
                                        .get(&comic_id)
                                        .filter(|p| p.chapter_id == chapter_id)
                                        .map_or(0, |p| p.page_index)
                                }),
                            );
                            shell.waiting_for_source = Some((comic_id.clone(), target));
                        } else {
                            shell.toast.show(format!("无法打开章节。{error}"), cx);
                        }
                    }
                }
                cx.notify();
            }) {
                eprintln!("Updating chapter: {error}");
            }
        }));
    }
}
