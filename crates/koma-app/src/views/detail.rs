use gpui::{Window, div, prelude::*, px, rems};
use koma_core::{
    Chapter, ChapterId, ComicDetail, ComicId, ComicSummary, DownloadStatus, ReadingProgress,
    SourceId,
};
use koma_storage::{load_chapter_pages, load_comic_detail};

use super::{AppShell, pages, reader::ReaderView};
use crate::{
    router::Route,
    theme::{TEXT_BODY, TEXT_CONTROL, ThemePalette},
    ui::{ContextMenu, ContextMenuExt, button, primary_button},
};

#[derive(Clone, PartialEq, Eq)]
pub(super) enum OpenTarget {
    Browse,
    Detail,
    FirstChapter,
    Page(ChapterId, usize),
    History,
}

fn chapter_route(comic: &ComicId, chapter: &ChapterId) -> Route {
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

fn destination(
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
        OpenTarget::History | OpenTarget::Detail => {}
    }
    (Route::ComicDetail(id.clone()), None)
}

// Local IDs come from fs::canonicalize. Explorer expects ordinary drive and UNC paths.
fn explorer_path(path: &str) -> String {
    if let Some(network) = path.strip_prefix(r"\\?\UNC\") {
        format!(r"\\{network}")
    } else {
        path.strip_prefix(r"\\?\").unwrap_or(path).to_owned()
    }
}

pub(super) fn reveal_path(raw: &str) {
    let path = explorer_path(raw);
    if let Err(error) = std::process::Command::new("explorer.exe")
        .arg("/select,")
        .arg(&path)
        .status()
    {
        eprintln!("Could not show {path} in Explorer: {error}");
    }
}

impl ContextMenu {
    pub(super) fn favorite_comic(self, shell: &AppShell, summary: ComicSummary) -> Self {
        let label = if shell.favorite_comic_ids.contains(&summary.id) {
            "取消收藏"
        } else {
            "收藏漫画"
        };
        self.item(label, move |shell, _, cx| {
            shell.toggle_comic(summary.clone(), cx);
        })
    }

    pub(super) fn reveal_comic(self, comic: ComicId) -> Self {
        if comic.source_id != koma_core::SourceId::local() {
            return self;
        }
        self.reveal_file(comic.raw_id)
    }

    pub(super) fn reveal_file(self, raw: String) -> Self {
        self.item("在资源管理器中显示", move |_, _, cx| {
            let path = raw.clone();
            cx.background_spawn(async move {
                reveal_path(&path);
            })
            .detach();
        })
    }
}

fn chapter_groups(chapters: &[Chapter]) -> Vec<Option<&str>> {
    let mut groups = Vec::new();
    let mut seen = std::collections::HashSet::new();
    for chapter in chapters {
        let group = chapter.group.as_deref();
        if seen.insert(group) {
            groups.push(group);
        }
    }
    groups
}

impl AppShell {
    pub(super) fn open_status(&self) -> Option<String> {
        self.open_error.clone().or_else(|| {
            (self.opening.is_some() || self.waiting_for_source.is_some())
                .then(|| "正在加载…".to_owned())
        })
    }

    fn refresh_detail(&mut self, cx: &mut Context<Self>) {
        if let Route::ComicDetail(id) = self.history.current() {
            self.load_detail(id.clone(), OpenTarget::History, cx);
        }
    }

    pub(super) fn open_comic(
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

    // The shell owns a single navigation task. Replacing or dropping it
    // cancels delivery of results from a previous click or history entry.
    pub(super) fn load_detail(
        &mut self,
        comic: ComicId,
        target: OpenTarget,
        cx: &mut Context<Self>,
    ) {
        let sources = self.sources.clone();
        let fallback = self.downloaded_detail(&comic);
        self.open_error = None;
        cx.notify();
        self.waiting_for_source = None;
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
            self.opening = None;
            self.waiting_for_source = Some((comic, target));
            return;
        }
        self.opening = Some(cx.spawn(async move |shell, cx| {
            let result = cx
                .background_spawn(async move {
                    if comic.source_id.0 == SourceId::LOCAL {
                        Ok(load_comic_detail(&comic)?)
                    } else {
                        sources
                            .ok_or_else(|| anyhow::anyhow!("漫画源尚未加载。"))?
                            .detail(&comic)
                    }
                })
                .await;
            if let Err(error) = shell.update(cx, |shell, cx| {
                shell.opening = None;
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
                        if target != OpenTarget::History {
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
                        shell.detail = Some(detail);
                        if let Route::Reader {
                            comic_id,
                            chapter_id,
                        } = shell.history.current()
                        {
                            shell.load_pages(comic_id.clone(), chapter_id.clone(), start, cx);
                        }
                    }
                    Err(error) => shell.open_error = Some(format!("无法打开漫画。{error}")),
                }
                cx.notify();
            }) {
                eprintln!("Updating comic: {error}");
            }
        }));
    }

    pub(super) fn load_pages(
        &mut self,
        comic: ComicId,
        chapter: ChapterId,
        start: Option<usize>,
        cx: &mut Context<Self>,
    ) {
        let sources = self.sources.clone();
        let downloads = self.downloads.clone();
        self.open_error = None;
        self.opening = Some(cx.spawn(async move |shell, cx| {
            let result = cx
                .background_spawn(async move {
                    let pages = if comic.source_id.0 == SourceId::LOCAL {
                        load_chapter_pages(&comic, &chapter)?
                    } else if let Some(pages) = downloads
                        .as_ref()
                        .and_then(|manager| manager.offline_chapter_pages(&comic, &chapter))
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
                shell.opening = None;
                match result {
                    Ok((comic, chapter, pages)) if !pages.is_empty() => {
                        let title = shell
                            .detail
                            .as_ref()
                            .map_or_else(String::new, |detail| reader_title(detail, &chapter));
                        let saved = shell
                            .reading_progress
                            .get(&comic)
                            .filter(|p| p.chapter_id == chapter);
                        let position = start.map_or_else(
                            || saved.map_or((0, 0.), |p| (p.page_index, p.scroll_fraction)),
                            |index| (index, 0.),
                        );
                        if start.is_some_and(|i| i >= pages.len()) {
                            shell.open_error = Some("原漫画中已找不到这一页。".into());
                            cx.notify();
                            return;
                        }
                        shell.reader = Some(ReaderView::new(
                            comic,
                            chapter,
                            title,
                            pages,
                            shell.config.default_reading_mode,
                            position,
                        ));
                        shell.schedule_progress(cx);
                    }
                    Ok(_) => shell.open_error = Some("本话没有可阅读的页面。".into()),
                    Err(error) => shell.open_error = Some(format!("无法打开章节。{error}")),
                }
                cx.notify();
            }) {
                eprintln!("Updating chapter: {error}");
            }
        }));
    }

    pub(super) fn detail_view(
        &mut self,
        palette: ThemePalette,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        if let Some(detail) = &mut self.detail
            && detail.summary.id.source_id.0 != SourceId::LOCAL
        {
            let completed = self
                .downloads
                .iter()
                .flat_map(crate::downloads::DownloadManager::tasks)
                .filter(|t| {
                    t.comic_id == detail.summary.id && t.status == DownloadStatus::Completed
                })
                .map(|t| &t.chapter_id)
                .collect::<std::collections::HashSet<_>>();
            for chapter in &mut detail.chapters {
                chapter.is_downloaded = completed.contains(&chapter.id);
            }
        }
        let detail = self.detail.as_ref();
        let cover = detail.and_then(|d| d.summary.cover.as_ref());
        self.media
            .thumbnails(&cover.into_iter().collect::<Vec<_>>(), window, cx);
        let viewport = div()
            .id("detail")
            .flex_1()
            .min_h_0()
            .overflow_y_scroll()
            .flex()
            .flex_col()
            .items_center()
            .px(px(36.))
            .py(px(40.));
        let Some(detail) = detail else {
            return viewport
                .context_menu(cx, |_, position| {
                    ContextMenu::new(position)
                        .item("刷新详情", |shell, _, cx| shell.refresh_detail(cx))
                })
                .child(
                    self.open_error
                        .clone()
                        .unwrap_or_else(|| "正在加载…".into()),
                );
        };
        let id = &detail.summary.id;
        let groups = chapter_groups(&detail.chapters);
        let selected = groups.get(self.chapter_group).copied().flatten();
        let chapters = detail
            .chapters
            .iter()
            .filter(|c| c.group.as_deref() == selected);
        let progress = valid_progress(detail, self.reading_progress.get(id))
            .filter(|p| chapters.clone().any(|c| c.id == p.chapter_id));
        let favorite = self.favorite_comic_ids.contains(id);
        let label = if progress.is_some() {
            "继续阅读"
        } else {
            "开始阅读"
        };
        let route = progress
            .map(|p| &p.chapter_id)
            .or_else(|| chapters.clone().next().map(|c| &c.id))
            .map(|chapter| chapter_route(id, chapter));
        let primary = route.clone();
        let viewport = viewport.context_menu(cx, move |shell, position| {
            let mut menu = ContextMenu::new(position);
            if let Some(detail) = &shell.detail {
                let id = &detail.summary.id;
                if let Some(route) = primary.clone() {
                    menu = menu.item(label, move |shell, window, cx| {
                        shell.navigate(route.clone(), window, cx);
                    });
                }
                menu = menu.favorite_comic(shell, detail.summary.clone());
                if id.source_id.0 != SourceId::LOCAL {
                    return menu
                        .item("刷新详情", |shell, _, cx| shell.refresh_detail(cx))
                        .item("下载全部章节", |shell, _, _| {
                            if let (Some(manager), Some(detail)) = (&shell.downloads, &shell.detail)
                            {
                                let groups = chapter_groups(&detail.chapters);
                                let selected = groups.get(shell.chapter_group).copied().flatten();
                                manager.enqueue_chapters(
                                    &detail.summary,
                                    detail
                                        .chapters
                                        .iter()
                                        .filter(|c| c.group.as_deref() == selected),
                                );
                            }
                        });
                }
                menu = menu
                    .item("返回书架", |shell, window, cx| {
                        shell.navigate(Route::Library, window, cx);
                    })
                    .separator()
                    .reveal_comic(id.clone());
            }
            menu
        });
        let toggle = detail.summary.clone();
        let favorite_label = if favorite { "已收藏" } else { "收藏" };
        let actions = div()
            .flex()
            .gap(px(8.))
            .text_size(rems(TEXT_CONTROL))
            .child(
                primary_button(
                    "read",
                    label,
                    palette,
                    route.is_some(),
                    cx.listener(move |shell, _, window, cx| {
                        if let Some(route) = route.clone() {
                            shell.navigate(route, window, cx);
                        }
                    }),
                )
                .h(px(28.))
                .px(px(14.))
                .child(label),
            )
            .child(
                button(
                    "favorite",
                    favorite_label,
                    palette,
                    true,
                    cx.listener(move |shell, _, _, cx| {
                        shell.toggle_comic(toggle.clone(), cx);
                    }),
                )
                .h(px(28.))
                .px(px(12.))
                .bg(palette.surface)
                .aria_selected(favorite)
                .child(favorite_label),
            );
        let summary = div()
            .flex()
            .items_center()
            .gap(px(28.))
            .child(self.cover(cover, 120., palette))
            .child(
                div()
                    .flex()
                    .flex_1()
                    .min_w_0()
                    .flex_col()
                    .items_start()
                    .gap(px(10.))
                    .child(pages::heading(self, detail.summary.title.clone()).w_full())
                    .when(!detail.authors.is_empty(), |el| {
                        el.child(
                            div()
                                .text_size(rems(TEXT_BODY))
                                .child(detail.authors.join(" · ")),
                        )
                    })
                    .child(
                        div()
                            .text_color(palette.muted)
                            .text_size(rems(TEXT_CONTROL))
                            .child(format!("{} 话", detail.chapters.len()))
                            .children(progress.map(|p| {
                                format!(" · 上次读到第 {} 页", p.page_index.saturating_add(1))
                            })),
                    )
                    .child(actions),
            );
        let contents = div()
            .flex()
            .flex_col()
            .border_t_1()
            .border_b_1()
            .border_color(palette.rule)
            .py(px(6.))
            .children(chapters.enumerate().map(|(i, chapter)| {
                let route = chapter_route(&detail.summary.id, &chapter.id);
                let chapter_id = chapter.id.clone();
                button(
                    ("chapter", i),
                    chapter.title.clone(),
                    palette,
                    true,
                    cx.listener(move |shell, _, window, cx| {
                        shell.navigate(route.clone(), window, cx);
                    }),
                )
                .context_menu(cx, move |shell, position| {
                    let Some(detail) = &shell.detail else {
                        return ContextMenu::new(position);
                    };
                    let comic = &detail.summary.id;
                    let route = chapter_route(comic, &chapter_id);
                    let menu = ContextMenu::new(position).item(
                        "阅读此话",
                        move |shell, window, cx| {
                            shell.navigate(route.clone(), window, cx);
                        },
                    );
                    if comic.source_id.0 == SourceId::LOCAL {
                        return menu;
                    }
                    if let Some(task) = shell
                        .downloads
                        .as_ref()
                        .and_then(|m| m.task(comic, &chapter_id))
                    {
                        return menu.download_actions(task, false);
                    }
                    let id = chapter_id.clone();
                    menu.item("下载此话", move |shell, _, _| {
                        if let (Some(manager), Some(detail)) = (&shell.downloads, &shell.detail)
                            && let Some(chapter) = detail.chapters.iter().find(|c| c.id == id)
                        {
                            manager.enqueue_chapter(&detail.summary, chapter);
                        }
                    })
                })
                .rounded(px(6.))
                .h(px(42.))
                .px(px(8.))
                .gap(px(20.))
                .child(
                    pages::mono(&self.settings)
                        .text_color(palette.muted)
                        .child(format!("{:03}", i + 1)),
                )
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .truncate()
                        .text_size(rems(TEXT_BODY))
                        .child(chapter.title.clone()),
                )
                .child(
                    pages::mono(&self.settings)
                        .text_color(palette.muted)
                        .children(
                            if let Some(p) = progress.filter(|p| p.chapter_id == chapter.id) {
                                Some(format!("上次读到 · p. {}", p.page_index.saturating_add(1)))
                            } else {
                                chapter.page_count.map(|n| format!("{n}p"))
                            },
                        ),
                )
                .when(
                    id.source_id.0 != SourceId::LOCAL && chapter.is_downloaded,
                    |el| {
                        el.child(
                            div()
                                .flex_none()
                                .text_size(rems(TEXT_CONTROL))
                                .text_color(palette.muted)
                                .child("已下载"),
                        )
                    },
                )
            }));
        viewport.child(
            div()
                .flex()
                .flex_col()
                .flex_none()
                .w_full()
                .max_w(px(680.))
                .gap(px(32.))
                .child(summary)
                .children(self.open_status())
                .when_some(
                    detail
                        .description
                        .as_ref()
                        .filter(|text| !text.trim().is_empty()),
                    |el, text| {
                        el.child(
                            div()
                                .text_color(palette.muted)
                                .text_size(rems(TEXT_BODY))
                                .child(text.clone()),
                        )
                    },
                )
                .when(groups.len() > 1, |el| {
                    el.child(div().flex().flex_wrap().gap(px(6.)).children(
                        groups.iter().enumerate().map(|(i, name)| {
                            pages::pill(
                                ("chapter-group", i),
                                name.unwrap_or("其他").to_owned(),
                                self.chapter_group == i,
                                palette,
                                cx.listener(move |shell, _, _, cx| {
                                    shell.chapter_group = i;
                                    cx.notify();
                                }),
                            )
                        }),
                    ))
                })
                .child(contents),
        )
    }
}

fn reader_title(detail: &ComicDetail, chapter: &ChapterId) -> String {
    let title = &detail.summary.title;
    if let Some(part) = detail.chapters.iter().find(|c| &c.id == chapter)
        && &part.title != title
    {
        return format!("{title} / {}", part.title);
    }
    title.clone()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn groups_preserve_first_appearance_and_ungrouped_chapters() {
        let chapter = |name: Option<&str>| Chapter {
            id: ChapterId("1".into()),
            title: String::new(),
            group: name.map(str::to_owned),
            order: 0,
            page_count: None,
            is_downloaded: false,
        };
        let mut chapters = vec![chapter(None), chapter(None)];
        assert_eq!(chapter_groups(&chapters), [None]);
        chapters.extend([
            chapter(Some("默认")),
            chapter(Some("番外")),
            chapter(Some("默认")),
        ]);
        assert_eq!(
            chapter_groups(&chapters),
            [None, Some("默认"), Some("番外")]
        );
        assert_eq!(chapter_groups(&chapters[2..3]), [Some("默认")]);
    }

    #[test]
    fn explicit_destinations_override_progress_and_missing_chapters_fall_back() {
        let id = ComicId {
            source_id: SourceId::local(),
            raw_id: "book".into(),
        };
        let mut detail = ComicDetail {
            summary: ComicSummary {
                id: id.clone(),
                title: "Book".into(),
                subtitle: None,
                cover: None,
                tags: vec![],
            },
            description: None,
            authors: vec![],
            chapters: (0..2)
                .map(|order| Chapter {
                    id: ChapterId(order.to_string()),
                    title: order.to_string(),
                    order,
                    page_count: Some(30),
                    group: None,
                    is_downloaded: true,
                })
                .collect(),
        };
        let first = chapter_route(&id, &detail.chapters[0].id);
        let second = detail.chapters[1].id.clone();
        let progress = ReadingProgress {
            comic_id: id.clone(),
            chapter_id: second.clone(),
            page_index: 13,
            scroll_fraction: 0.3,
            updated_at_unix: 1,
        };
        let saved = Some(&progress);
        let contents = (Route::ComicDetail(id.clone()), None);
        assert_eq!(
            destination(&detail, &OpenTarget::Browse, None, false),
            contents
        );
        assert_eq!(
            destination(&detail, &OpenTarget::Detail, saved, false),
            contents
        );
        assert_eq!(
            destination(&detail, &OpenTarget::Browse, saved, false),
            (chapter_route(&id, &second), None)
        );
        assert_eq!(
            destination(&detail, &OpenTarget::FirstChapter, saved, false),
            (first.clone(), Some(0))
        );
        assert_eq!(
            destination(&detail, &OpenTarget::Page(second.clone(), 8), saved, false),
            (chapter_route(&id, &second), Some(8))
        );
        detail.chapters[1].id = ChapterId("replacement".into());
        assert_eq!(
            destination(&detail, &OpenTarget::Browse, saved, false),
            contents
        );
        detail.chapters.truncate(1);
        assert_eq!(
            destination(&detail, &OpenTarget::Browse, saved, false),
            (first, None)
        );
    }

    #[test]
    fn explorer_accepts_canonical_drive_and_network_paths() {
        assert_eq!(explorer_path(r"\\?\D:\漫画\A B.cbz"), r"D:\漫画\A B.cbz");
        assert_eq!(
            explorer_path(r"\\?\UNC\server\share\book"),
            r"\\server\share\book"
        );
        assert_eq!(explorer_path(r"C:\Books"), r"C:\Books");
    }

    #[test]
    fn detail_view_renders_populated_comic_without_panicking() -> anyhow::Result<()> {
        use gpui::{WindowOptions, prelude::*};
        use koma_core::AppConfig;
        use koma_storage::{AppPaths, ConfigStore};

        let root = std::env::temp_dir().join(format!("koma-detail-render-{}", std::process::id()));
        std::fs::create_dir_all(&root)?;
        let paths = AppPaths::under_root(&root);
        paths.ensure_all()?;
        let id = ComicId {
            source_id: SourceId("demo".into()),
            raw_id: "book".into(),
        };
        let detail = ComicDetail {
            summary: ComicSummary {
                id: id.clone(),
                title: "Book".into(),
                subtitle: Some("Author".into()),
                cover: None,
                tags: vec!["tag".into()],
            },
            description: Some("Summary".into()),
            authors: vec!["Author".into()],
            chapters: vec![
                Chapter {
                    id: ChapterId("ch1".into()),
                    title: "Chapter 1".into(),
                    group: Some("默认".into()),
                    order: 0,
                    page_count: Some(12),
                    is_downloaded: false,
                },
                Chapter {
                    id: ChapterId("ch2".into()),
                    title: "Extra 1".into(),
                    group: Some("番外".into()),
                    order: 1,
                    page_count: None,
                    is_downloaded: true,
                },
            ],
        };
        gpui_platform::headless().run(move |cx| {
            let store = ConfigStore::new(paths.config_file());
            let opening = cx.open_window(WindowOptions::default(), move |window, cx| {
                let shell = cx.new(|cx| {
                    let mut shell = AppShell::new(AppConfig::default(), store, &paths, cx);
                    shell.history.navigate(Route::ComicDetail(id));
                    shell.detail = Some(detail);
                    shell
                });
                let preview = shell.clone();
                let handle = window.window_handle();
                cx.spawn(async move |cx| {
                    let _ = handle.update(cx, |_, window, cx| {
                        preview.update(cx, |shell, cx| {
                            let _ = shell.detail_view(
                                ThemePalette::from(shell.config.theme),
                                window,
                                cx,
                            );
                        });
                    });
                    let pending = preview.update(cx, AppShell::take_pending_saves);
                    for task in pending.into_iter().flatten() {
                        task.await;
                    }
                    let cleanup = preview.update(cx, AppShell::close_services);
                    cleanup.await;
                    cx.update(|cx| cx.quit());
                })
                .detach();
                shell
            });
            cx.spawn(async move |cx| {
                if let Err(error) = opening.await {
                    eprintln!("Opening headless detail window: {error}");
                    cx.update(|cx| cx.quit());
                }
            })
            .detach();
        });
        let _ = std::fs::remove_dir_all(root);
        Ok(())
    }
}
