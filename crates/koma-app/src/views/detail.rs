use gpui::{Div, ScrollStrategy, Window, div, prelude::*, px, rems, uniform_list};
use koma_core::{
    Chapter, ChapterId, ComicDetail, ComicId, ComicSummary, DownloadStatus, ReadingProgress,
    SourceId,
};
use koma_storage::{load_chapter_pages, load_comic_detail};
use std::ops::Range;

use super::{AppShell, input, pages, reader::ReaderView};
use crate::{
    router::Route,
    theme::{TEXT_BODY, TEXT_CONTROL, ThemePalette},
    ui::{
        CONTROL_HEIGHT, ContextMenu, ContextMenuExt, button, primary_button, scrollbar,
        uniform_scrollbar,
    },
};

#[derive(Clone, PartialEq, Eq)]
pub(super) enum OpenTarget {
    Browse,
    Detail,
    FirstChapter,
    Page(ChapterId, usize),
    History,
    Refresh,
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
        OpenTarget::History | OpenTarget::Refresh | OpenTarget::Detail => {}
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
        if !shell.can_modify_remote_favorites(&summary.id.source_id) {
            return self;
        }
        let label = if shell.gallery.has_remote_favorite(&summary.id) {
            "取消收藏"
        } else {
            "收藏漫画"
        };
        self.item(label, move |shell, _, cx| {
            shell.toggle_remote_favorite(&summary, cx);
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

const CHAPTER_HEIGHT: f32 = 42.;
const VISIBLE_CHAPTERS: usize = 10;

fn find_chapter_jump_target(chapters: &[&Chapter], query: &str) -> Option<usize> {
    let query = query.trim();
    if chapters.is_empty() || query.is_empty() {
        return None;
    }
    let query = query.to_lowercase();
    chapters
        .iter()
        .position(|chapter| chapter.title.to_lowercase().contains(&query))
}

// GPUI clamps even strict Top requests to the end of the scroll range.
// Give a long list just enough trailing space for the requested row to reach the top.
fn chapter_scroll_rows(count: usize, target: usize) -> usize {
    if count > VISIBLE_CHAPTERS {
        count.max(target + VISIBLE_CHAPTERS)
    } else {
        count
    }
}

fn group_indices(detail: &ComicDetail, selected: Option<&str>) -> Vec<usize> {
    detail
        .chapters
        .iter()
        .enumerate()
        .filter_map(|(i, chapter)| (chapter.group.as_deref() == selected).then_some(i))
        .collect()
}

impl AppShell {
    fn last_chapter(&self) -> Option<&Chapter> {
        let detail = self.detail.as_ref()?;
        let progress = self.reading_progress.get(&detail.summary.id)?;
        detail
            .chapters
            .iter()
            .find(|chapter| chapter.id == progress.chapter_id)
    }

    pub(super) fn restore_chapter_scroll(&mut self, cx: &mut Context<Self>) {
        self.highlighted_chapter = None;
        self.chapter_input.update(cx, |input, cx| {
            input.set_text(String::new(), cx);
        });
        let Some(detail) = &self.detail else { return };
        let groups = chapter_groups(&detail.chapters);
        let selected = groups.get(self.chapter_group).copied().flatten();
        let saved = self.reading_progress.get(&detail.summary.id);
        let index = detail
            .chapters
            .iter()
            .filter(|c| c.group.as_deref() == selected)
            .position(|chapter| saved.is_some_and(|p| p.chapter_id == chapter.id));
        self.align_chapter(index.unwrap_or_default());
    }

    fn align_chapter(&mut self, index: usize) {
        self.chapter_top = index;
        self.chapter_scroll
            .scroll_to_item_strict(index, ScrollStrategy::Top);
    }

    fn locate_last_chapter(&mut self, cx: &mut Context<Self>) {
        let (Some(detail), Some(last)) = (&self.detail, self.last_chapter()) else {
            return;
        };
        let id = last.id.clone();
        self.chapter_group = chapter_groups(&detail.chapters)
            .iter()
            .position(|group| *group == last.group.as_deref())
            .unwrap_or_default();
        self.restore_chapter_scroll(cx);
        self.highlighted_chapter = Some(id);
        cx.notify();
    }

    fn jump_to_chapter(&mut self, window: Option<&mut Window>, cx: &mut Context<Self>) {
        let Some(detail) = &self.detail else { return };
        let groups = chapter_groups(&detail.chapters);
        let selected = groups.get(self.chapter_group).copied().flatten();
        let chapters: Vec<_> = detail
            .chapters
            .iter()
            .filter(|c| c.group.as_deref() == selected)
            .collect();
        if let Some(index) = find_chapter_jump_target(&chapters, &self.chapter_input.read(cx).text)
        {
            let chapter_id = chapters[index].id.clone();
            if self.highlighted_chapter.as_ref() == Some(&chapter_id)
                && let Some(window) = window
            {
                let route = chapter_route(&detail.summary.id, &chapter_id);
                self.navigate(route, window, cx);
                return;
            }
            self.highlighted_chapter = Some(chapter_id);
            self.align_chapter(index);
            cx.notify();
        }
    }

    pub(super) fn open_status(&self) -> Option<String> {
        (self.opening.is_some() || self.waiting_for_source.is_some())
            .then(|| "正在加载…".to_owned())
    }

    pub(super) fn refresh_detail(&mut self, cx: &mut Context<Self>) {
        if let Route::ComicDetail(id) = self.history.current().clone() {
            if id.source_id.0 == SourceId::LOCAL {
                self.media.reset(self.config.decode_cache_mib, cx);
            }
            self.load_detail(id, OpenTarget::Refresh, cx);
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

    pub(super) fn cancel_open(&mut self) {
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
    pub(super) fn load_detail(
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
                        shell.detail = Some(detail);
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

    pub(super) fn load_pages(
        &mut self,
        comic: ComicId,
        chapter: ChapterId,
        start: Option<usize>,
        cx: &mut Context<Self>,
    ) {
        let sources = self.sources.clone();
        let downloads = self.downloads.clone();
        let generation = self.begin_open(&comic);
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
                    Err(error) => shell.toast.show(format!("无法打开章节。{error}"), cx),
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
        self.detail_content(palette, Some(window), cx)
    }

    fn detail_content(
        &self,
        palette: ThemePalette,
        window: Option<&Window>,
        cx: &Context<Self>,
    ) -> impl IntoElement {
        let detail = self.detail.as_ref();
        let cover = detail.and_then(|d| d.summary.cover.as_ref());
        let viewport = div()
            .id("detail")
            .track_scroll(&self.detail_scroll)
            .flex_1()
            .min_h_0()
            .overflow_y_scroll()
            .flex()
            .flex_col()
            .items_start()
            .pl(pages::PAGE_PAD_LEFT)
            .pr(pages::PAGE_PAD_RIGHT)
            .pt(pages::PAGE_PAD_TOP)
            .pb(px(20.));
        let with_scrollbar = |content: gpui::Stateful<Div>| {
            div()
                .flex()
                .flex_col()
                .flex_1()
                .min_h_0()
                .child(content)
                .child(scrollbar("detail-scrollbar", &self.detail_scroll, palette))
        };
        let Some(detail) = detail else {
            return with_scrollbar(viewport.gap(px(12.)).children(self.open_status()).when(
                self.open_status().is_none(),
                |el| {
                    el.child(pages::pill(
                        "retry-detail",
                        "重试",
                        false,
                        palette,
                        cx.listener(|s, _, _, cx| s.refresh_detail(cx)),
                    ))
                },
            ));
        };
        let id = &detail.summary.id;
        let groups = chapter_groups(&detail.chapters);
        let selected = groups.get(self.chapter_group).copied().flatten();
        let indices = group_indices(detail, selected);
        let last = self.last_chapter();
        let progress = last.filter(|chapter| chapter.group.as_deref() == selected);
        let favorite = self.gallery.has_remote_favorite(id);
        let label = if progress.is_some() {
            "继续阅读"
        } else {
            "开始阅读"
        };
        let route = progress
            .map(|chapter| &chapter.id)
            .or_else(|| indices.first().map(|&i| &detail.chapters[i].id))
            .map(|chapter| chapter_route(id, chapter));
        let online = id.source_id.0 != SourceId::LOCAL;
        let viewport = viewport.when(!online, |el| {
            let comic = id.clone();
            el.context_menu(cx, move |_, position| {
                ContextMenu::new(position).reveal_comic(comic.clone())
            })
        });
        let toggle = detail.summary.clone();
        let favorite_label = if favorite { "已收藏" } else { "收藏" };
        let actions = pages::header_row()
            .max_w_full()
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
                .debug_selector(|| "detail-read".into())
                .h(CONTROL_HEIGHT)
                .px(px(12.))
                .child(label),
            )
            .when(
                online && self.can_modify_remote_favorites(&id.source_id),
                |el| {
                    el.child(
                        button(
                            "favorite",
                            favorite_label,
                            palette,
                            true,
                            cx.listener(move |shell, _, _, cx| {
                                shell.toggle_remote_favorite(&toggle, cx);
                            }),
                        )
                        .h(CONTROL_HEIGHT)
                        .px(px(12.))
                        .aria_selected(favorite)
                        .child(favorite_label),
                    )
                },
            )
            .when(online, |el| {
                el.child(
                    button(
                        "download-all",
                        "下载全部",
                        palette,
                        self.downloads.is_some() && !indices.is_empty(),
                        cx.listener(|shell, _, _, _| {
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
                        }),
                    )
                    .h(CONTROL_HEIGHT)
                    .px(px(12.))
                    .child("下载全部"),
                )
            });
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
                            .w_full()
                            .truncate()
                            .child(last.map_or_else(
                                || format!("{} 话", detail.chapters.len()),
                                |chapter| {
                                    format!(
                                        "{} 话 · 上次读到 {}",
                                        detail.chapters.len(),
                                        chapter.title
                                    )
                                },
                            )),
                    )
                    .child(actions),
            );
        let contents = div()
            .flex()
            .flex_col()
            .gap(px(12.))
            .when(
                indices.len() > 1 || last.is_some_and(|c| c.group.as_deref() != selected),
                |el| {
                    el.child(
                        div()
                            .flex()
                            .items_center()
                            .gap(px(8.))
                            .child(
                                input::field(
                                    &self.chapter_input,
                                    "跳转章节",
                                    palette,
                                    window,
                                    cx,
                                    |shell, window, cx| shell.jump_to_chapter(Some(window), cx),
                                )
                                .max_w(px(320.)),
                            )
                            .child(div().flex_1())
                            .when(last.is_some(), |el| {
                                el.child(pages::pill(
                                    "locate-progress",
                                    "定位上次读到",
                                    false,
                                    palette,
                                    cx.listener(|shell, _, window, cx| {
                                        window.focus(&shell.focus_handle(), cx);
                                        shell.locate_last_chapter(cx);
                                    }),
                                ))
                            }),
                    )
                },
            )
            .when(!indices.is_empty(), |el| {
                el.child(self.chapter_list(indices, palette, cx))
            });
        let content = viewport.child(
            div()
                .flex()
                .flex_col()
                .flex_none()
                .w_full()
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
                    el.child(pages::header_row().children(groups.iter().enumerate().map(
                        |(i, name)| {
                            pages::pill(
                                ("chapter-group", i),
                                name.unwrap_or("其他").to_owned(),
                                self.chapter_group == i,
                                palette,
                                cx.listener(move |shell, _, window, cx| {
                                    window.focus(&shell.focus_handle(), cx);
                                    shell.chapter_group = i;
                                    shell.restore_chapter_scroll(cx);
                                    cx.notify();
                                }),
                            )
                        },
                    )))
                })
                .child(contents),
        );
        with_scrollbar(content)
    }

    fn chapter_list(&self, indices: Vec<usize>, palette: ThemePalette, cx: &Context<Self>) -> Div {
        let height = CHAPTER_HEIGHT * indices.len().min(VISIBLE_CHAPTERS) as f32;
        let count = chapter_scroll_rows(indices.len(), self.chapter_top);
        let list = uniform_list(
            "chapters",
            count,
            cx.processor(move |shell, range: Range<usize>, _, cx| {
                let Some(detail) = &shell.detail else {
                    return Vec::new();
                };
                range
                    .map(|i| {
                        if let Some(&index) = indices.get(i) {
                            shell
                                .chapter_row(i, detail, &detail.chapters[index], palette, cx)
                                .into_any_element()
                        } else {
                            div().h(px(CHAPTER_HEIGHT)).into_any_element()
                        }
                    })
                    .collect()
            }),
        )
        .track_scroll(&self.chapter_scroll)
        .w_full()
        .h(px(height));
        div()
            .flex_none()
            .w_full()
            .overflow_hidden()
            .border_t_1()
            .border_b_1()
            .border_color(palette.rule)
            .child(list)
            .child(uniform_scrollbar(
                "chapter-scrollbar",
                &self.chapter_scroll,
                palette,
            ))
    }

    fn chapter_row(
        &self,
        i: usize,
        detail: &ComicDetail,
        chapter: &Chapter,
        palette: ThemePalette,
        cx: &Context<Self>,
    ) -> impl IntoElement + use<> {
        let online = detail.summary.id.source_id.0 != SourceId::LOCAL;
        let progress = self.reading_progress.get(&detail.summary.id);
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
            let menu = ContextMenu::new(position);
            if !online {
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
        .h(px(CHAPTER_HEIGHT))
        .w_full()
        .when(
            self.highlighted_chapter.as_ref() == Some(&chapter.id),
            |el| el.bg(palette.hover),
        )
        .px(px(8.))
        .gap(px(20.))
        .child(
            div()
                .flex_1()
                .min_w_0()
                .truncate()
                .text_size(rems(TEXT_BODY))
                .child(chapter.title.clone()),
        )
        .child(
            div()
                .flex_none()
                .text_size(rems(TEXT_CONTROL))
                .text_color(palette.muted)
                .children(
                    if let Some(p) = progress.filter(|p| p.chapter_id == chapter.id) {
                        Some(format!("上次读到第 {} 页", p.page_index.saturating_add(1)))
                    } else {
                        chapter.page_count.map(|n| format!("{n}p"))
                    },
                ),
        )
        .when(online && chapter.is_downloaded, |el| {
            el.child(
                div()
                    .flex_none()
                    .text_size(rems(TEXT_CONTROL))
                    .text_color(palette.muted)
                    .child("已下载"),
            )
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn long_lists_allow_top_alignment_even_for_the_last_chapter() {
        assert_eq!(chapter_scroll_rows(3, 2), 3);
        assert_eq!(chapter_scroll_rows(24, 14), 24);
        assert_eq!(chapter_scroll_rows(24, 15), 25);
        assert_eq!(chapter_scroll_rows(24, 23), 33);
    }

    #[test]
    fn jump_matches_only_the_first_case_insensitive_title_substring() {
        let chapters = [
            "第 145 话",
            "序章",
            "第 045 话",
            "An EXTRA",
            "Extra II",
            "12",
        ]
        .map(|title| Chapter {
            id: ChapterId(title.into()),
            title: title.into(),
            group: None,
            order: 0,
            page_count: None,
            is_downloaded: false,
        });
        let refs = chapters.each_ref();
        for (query, target) in [
            ("45", Some(0)),
            (" 045 ", Some(2)),
            ("12", Some(5)),
            ("1", Some(0)),
            ("2", Some(5)),
            ("3", None),
            ("999", None),
            ("eXtra", Some(3)),
            ("序", Some(1)),
            ("missing", None),
            (" ", None),
        ] {
            assert_eq!(find_chapter_jump_target(&refs, query), target, "{query}");
        }
        assert_eq!(find_chapter_jump_target(&[], "1"), None);
    }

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
            comic_title: None,
            chapter_title: None,
            cover: None,
            total_pages: None,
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

    fn assert_scroll(shell: &AppShell, expected: usize) {
        let state = shell.chapter_scroll.0.borrow();
        let Some(scroll) = state.deferred_scroll_to_item else {
            panic!("missing chapter scroll")
        };
        assert_eq!(scroll.item_index, expected);
        assert!(scroll.scroll_strict);
        assert_eq!(scroll.strategy, ScrollStrategy::Top);
    }

    #[test]
    fn headless_detail_restores_progress_across_groups_and_history() -> anyhow::Result<()> {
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
        let mut detail = detail;
        for i in 2..=25 {
            detail.chapters.push(Chapter {
                id: ChapterId(format!("main-{i}")),
                title: format!("第 {i} 话"),
                ..detail.chapters[0].clone()
            });
        }
        gpui_platform::headless().run(move |cx| {
            let store = ConfigStore::new(paths.config_file());
            let shell = cx.new(|cx| AppShell::new(AppConfig::default(), store, &paths, cx));
            // Headless GPUI cannot create a native window. Build the elements directly
            // so a second hover style on a button actually fails this test.
            shell.update(cx, |s, cx| {
                s.history.navigate(Route::ComicDetail(id.clone()));
                s.reading_progress.insert(
                    id.clone(),
                    ReadingProgress {
                        comic_title: None,
                        chapter_title: None,
                        cover: None,
                        total_pages: None,
                        comic_id: id.clone(),
                        chapter_id: ChapterId("main-12".into()),
                        page_index: 2,
                        scroll_fraction: 0.,
                        updated_at_unix: 1,
                    },
                );
                let palette = ThemePalette::from(s.config.theme);
                s.detail = Some(detail.clone());
                s.restore_chapter_scroll(cx);
                assert_scroll(s, 11);
                let _ = s.detail_content(palette, None, cx);
                let _ = s.chapter_row(11, &detail, &detail.chapters[12], palette, cx);
                s.chapter_input
                    .update(cx, |input, cx| input.set_text("5".into(), cx));
                s.jump_to_chapter(None, cx);
                assert_scroll(s, 4);
                assert_eq!(s.highlighted_chapter, Some(ChapterId("main-5".into())));
                s.chapter_group = 1;
                s.restore_chapter_scroll(cx);
                assert_scroll(s, 0);
                assert!(s.highlighted_chapter.is_none());
                assert_eq!(s.last_chapter().map(|c| c.title.as_str()), Some("第 12 话"));
                let _ = s.detail_content(palette, None, cx);
                s.locate_last_chapter(cx);
                assert_eq!(s.chapter_group, 0);
                assert_scroll(s, 11);
                s.history
                    .navigate(chapter_route(&id, &ChapterId("main-12".into())));
                s.history.back();
                s.chapter_scroll.scroll_to_item(0, ScrollStrategy::Nearest);
                s.load_route(cx);
                assert_scroll(s, 11);
                let mut local = detail;
                local.summary.id.source_id = SourceId::local();
                s.detail = Some(local);
                let _ = s.detail_content(palette, None, cx);
                s.detail = None;
                s.toast.show("加载失败".into(), cx);
                let _ = s.detail_content(palette, None, cx);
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
}
