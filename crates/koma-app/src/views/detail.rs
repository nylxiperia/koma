mod loader;
#[cfg(test)]
mod tests;

use super::{AppShell, input, pages};
use crate::{
    theme::{TEXT_BODY, TEXT_CONTROL, ThemePalette},
    ui::{
        CONTROL_HEIGHT, ContextMenu, ContextMenuExt, button, primary_button, scrollbar,
        uniform_scrollbar,
    },
};
use gpui::{Div, ScrollStrategy, Window, div, prelude::*, px, rems, uniform_list};
use koma_core::{Chapter, ChapterId, ComicDetail, ComicId, ComicSummary, DownloadStatus, SourceId};
use loader::chapter_route;
pub(super) use loader::{OpenTarget, reveal_path};
use std::{ops::Range, rc::Rc};

#[derive(Default)]
pub(super) struct DetailCache {
    comic_id: Option<ComicId>,
    chapter_count: usize,
    first_chapter: Option<ChapterId>,
    last_chapter: Option<ChapterId>,
    chapter_group: usize,
    downloads_gen: Option<u64>,
    groups: Vec<Option<String>>,
    indices: Rc<[usize]>,
}

impl DetailCache {
    pub(super) fn invalidate(&mut self) {
        self.comic_id = None;
        self.chapter_count = 0;
        self.first_chapter = None;
        self.last_chapter = None;
        self.downloads_gen = None;
        self.groups.clear();
        self.indices = Rc::from([]);
    }

    fn matches_detail(&self, detail: &ComicDetail) -> bool {
        self.comic_id.as_ref() == Some(&detail.summary.id)
            && self.chapter_count == detail.chapters.len()
            && self.first_chapter.as_ref() == detail.chapters.first().map(|c| &c.id)
            && self.last_chapter.as_ref() == detail.chapters.last().map(|c| &c.id)
    }

    fn sync(&mut self, detail: &ComicDetail, chapter_group: usize) {
        let same_detail = self.matches_detail(detail);
        if !same_detail {
            self.comic_id = Some(detail.summary.id.clone());
            self.chapter_count = detail.chapters.len();
            self.first_chapter = detail.chapters.first().map(|c| c.id.clone());
            self.last_chapter = detail.chapters.last().map(|c| c.id.clone());
            self.groups = chapter_groups(&detail.chapters)
                .into_iter()
                .map(|g| g.map(str::to_owned))
                .collect();
            self.downloads_gen = None;
        }
        if !same_detail || self.chapter_group != chapter_group {
            self.chapter_group = chapter_group;
            let selected = self.groups.get(chapter_group).and_then(|g| g.as_deref());
            self.indices = Rc::from(group_indices(detail, selected));
        }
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

    pub(super) fn detail_view(
        &mut self,
        palette: ThemePalette,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        if let Some(detail) = &mut self.detail {
            self.detail_cache.sync(detail, self.chapter_group);
            if detail.summary.id.source_id.0 != SourceId::LOCAL {
                let downloads_gen = self
                    .downloads
                    .as_ref()
                    .map(crate::downloads::DownloadManager::generation);
                if self.detail_cache.downloads_gen != downloads_gen {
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
                    self.detail_cache.downloads_gen = downloads_gen;
                }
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
        let cached = self.detail_cache.matches_detail(detail)
            && self.detail_cache.chapter_group == self.chapter_group;
        let fallback_groups;
        let groups: Vec<Option<&str>> = if cached {
            self.detail_cache
                .groups
                .iter()
                .map(|g| g.as_deref())
                .collect()
        } else {
            fallback_groups = chapter_groups(&detail.chapters);
            fallback_groups
        };
        let selected = groups.get(self.chapter_group).copied().flatten();
        let indices: Rc<[usize]> = if cached {
            self.detail_cache.indices.clone()
        } else {
            Rc::from(group_indices(detail, selected))
        };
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

    fn chapter_list(&self, indices: Rc<[usize]>, palette: ThemePalette, cx: &Context<Self>) -> Div {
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
