use std::collections::HashSet;

use gpui::{
    Div, ImageSource, ObjectFit, PathPromptOptions, Task, Window, div, img, point, prelude::*, px,
    rems,
};
use koma_core::{ComicId, ComicSummary, PageLocation, ReadingProgress};
use koma_storage::{is_supported_archive, scan_roots};

use super::{
    AppShell,
    detail::OpenTarget,
    grid::{CARD_WIDTH, Grid},
};
use crate::{
    theme::{TEXT_BODY, TEXT_CONTROL, ThemePalette},
    ui::{ContextMenu, ContextMenuExt, button, stroke_icon},
};

#[derive(Default)]
pub(super) struct Library {
    comics: Vec<ComicSummary>,
    scan: Option<Task<()>>,
    pub(super) managing: bool,
    grid: Grid,
    favorites_only: bool,
    visible: Vec<usize>,
    message: Option<String>,
}

impl Library {
    // Rebuild only when the scan or filter changes, never during scrolling.
    pub(super) fn refilter(&mut self, favorites: &HashSet<ComicId>) {
        self.visible = self
            .comics
            .iter()
            .enumerate()
            .filter_map(|(i, comic)| {
                (!self.favorites_only || favorites.contains(&comic.id)).then_some(i)
            })
            .collect();
    }
}

fn card_meta(comic: &ComicSummary, progress: Option<&ReadingProgress>, favorite: bool) -> String {
    let mut text = if favorite {
        "♥  ".to_owned()
    } else {
        String::new()
    };
    if let Some(progress) = progress {
        let page = progress.page_index.saturating_add(1);
        let chapter = &progress.chapter_id.0;
        let note = if let Some(total) = comic
            .subtitle
            .as_deref()
            .and_then(|s| s.strip_suffix(" 页"))
        {
            format!("{page}/{total} 页")
        } else if matches!(chapter.as_str(), "." | "default") {
            format!("第 {page} 页")
        } else {
            format!("p. {page} · {chapter}")
        };
        text.push_str(&note);
    } else if let Some(subtitle) = &comic.subtitle {
        text.push_str(subtitle);
    }
    text
}

impl AppShell {
    fn filter_library(&mut self, favorites_only: bool, cx: &mut Context<Self>) {
        self.library.favorites_only = favorites_only;
        self.library.refilter(&self.favorite_comic_ids);
        self.library.grid.scroll.set_offset(point(px(0.), px(0.)));
        cx.notify();
    }

    pub(super) fn refresh(&mut self, cx: &mut Context<Self>) {
        let roots = self.config.library_roots.clone();
        self.library.message = None;
        self.library.scan = Some(cx.spawn(async move |shell, cx| {
            let comics = cx.background_spawn(async move { scan_roots(&roots) }).await;
            if let Err(error) = shell.update(cx, |shell, cx| {
                shell.library.comics = comics;
                shell.library.refilter(&shell.favorite_comic_ids);
                shell.library.scan = None;
                shell.media.reset(shell.config.decode_cache_mib, cx);
                cx.notify();
            }) {
                eprintln!("Updating library: {error}");
            }
        }));
        cx.notify();
    }

    pub(super) fn choose_paths(&mut self, directories: bool, cx: &mut Context<Self>) {
        self.library.message = None;
        let prompt = cx.prompt_for_paths(PathPromptOptions {
            directories,
            files: !directories,
            multiple: true,
            prompt: None,
        });
        cx.spawn(async move |shell, cx| {
            let result = prompt
                .await
                .map_err(|e| e.to_string())
                .and_then(|r| r.map_err(|e| e.to_string()));
            if let Err(error) = shell.update(cx, |shell, cx| {
                match result {
                    Ok(None) => return,
                    Err(message) => shell.library.message = Some(message),
                    Ok(Some(paths)) => {
                        let mut roots = shell.config.library_roots.clone();
                        let mut skipped = false;
                        for path in paths {
                            if !directories
                                && !path
                                    .file_name()
                                    .and_then(|s| s.to_str())
                                    .is_some_and(is_supported_archive)
                            {
                                skipped = true;
                                continue;
                            }
                            let path = path.to_string_lossy();
                            if !roots.iter().any(|root| root.eq_ignore_ascii_case(&path)) {
                                roots.push(path.into_owned());
                            }
                        }
                        if roots != shell.config.library_roots {
                            shell.change_config(cx, |c| c.library_roots = roots);
                        }
                        shell.refresh(cx);
                        if skipped {
                            shell.library.message =
                                Some("已跳过不支持的文件。请选择 ZIP、CBZ、7Z 或 CB7。".into());
                        }
                    }
                }
                cx.notify();
            }) {
                eprintln!("Selecting library paths: {error}");
            }
        })
        .detach();
    }

    pub(super) fn library_view(
        &mut self,
        palette: ThemePalette,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let library = &self.library;
        let line = (self.config.font.base_size_px * 1.4).ceil();
        let card_height = (CARD_WIDTH * 1.4).ceil() + 12. + 2. * line;
        let grid = library.grid.visible(library.visible.len(), card_height);
        let comic_at = |i: usize| &library.comics[library.visible[i]];
        let locations = grid
            .cards
            .clone()
            .filter_map(|i| comic_at(i).cover.as_ref())
            .collect::<Vec<_>>();
        self.media.thumbnails(&locations, window, cx);

        let empty = library.visible.is_empty();
        let roots = &self.config.library_roots;
        let mut column = div()
            .flex()
            .flex_col()
            .flex_none()
            .flex_grow(1.)
            .w_full()
            .max_w(px(960.))
            .gap(px(20.));
        if library.favorites_only {
            column = column.child(
                div().flex().child(
                    button(
                        "all-comics",
                        "全部漫画",
                        palette,
                        true,
                        cx.listener(|shell, _, _, cx| {
                            shell.filter_library(false, cx);
                        }),
                    )
                    .px(px(10.))
                    .h(px(26.))
                    .bg(palette.surface)
                    .text_color(palette.muted)
                    .text_size(rems(TEXT_CONTROL))
                    .child("仅看收藏  ×"),
                ),
            );
        }
        if library.managing && !roots.is_empty() {
            column = column.child(self.root_manager(palette, cx));
        }
        column = column
            .children(library.message.clone())
            .children(self.open_error.clone());

        let content = if empty {
            let art = "M12 6Q8 3 2 5v14q6-2 10 1 4-3 10-1V5Q16 3 12 6v14 M16 5v6l1.5-1 1.5 1V4.5";
            let hint = if library.scan.is_some() {
                "正在扫描本地漫画…"
            } else if library.favorites_only {
                "当前书架暂无收藏漫画"
            } else if roots.is_empty() {
                "右键空白处添加本地漫画文件夹或压缩包"
            } else {
                "未发现可读漫画，右键空白处管理导入目录或重新添加"
            };
            div()
                .flex()
                .flex_col()
                .flex_none()
                .flex_grow(1.)
                .items_center()
                .justify_center()
                .gap(px(16.))
                .child(
                    div()
                        .flex()
                        .items_center()
                        .justify_center()
                        .size(px(56.))
                        .rounded(px(18.))
                        .bg(palette.surface)
                        .child(stroke_icon(art, palette.muted, 24., 1.2)),
                )
                .child(
                    div()
                        .text_size(rems(TEXT_BODY))
                        .text_color(palette.muted)
                        .child(hint),
                )
        } else {
            column = library
                .grid
                .measure(column, cx, |shell| &mut shell.library.grid);
            grid.rows(card_height, |i| {
                let comic = comic_at(i);
                let meta = card_meta(
                    comic,
                    self.reading_progress.get(&comic.id),
                    self.favorite_comic_ids.contains(&comic.id),
                );
                let id = comic.id.clone();
                let target = comic.clone();
                button(
                    ("comic", i),
                    comic.title.clone(),
                    palette,
                    true,
                    cx.listener(move |shell, _, window, cx| {
                        shell.open_comic(id.clone(), OpenTarget::Browse, window, cx);
                    }),
                )
                .context_menu(cx, move |shell, position| {
                    let id = &target.id;
                    let resume = shell.reading_progress.contains_key(id);
                    let mut menu = ContextMenu::new(position);
                    if resume {
                        let id = id.clone();
                        menu = menu.item("继续阅读", move |shell, window, cx| {
                            shell.open_comic(id.clone(), OpenTarget::Browse, window, cx);
                        });
                    }
                    let start = id.clone();
                    let browse = id.clone();
                    menu.item(
                        if resume {
                            "从头阅读"
                        } else {
                            "开始阅读"
                        },
                        move |shell, window, cx| {
                            shell.open_comic(start.clone(), OpenTarget::FirstChapter, window, cx);
                        },
                    )
                    .item("查看章节", move |shell, window, cx| {
                        shell.open_comic(browse.clone(), OpenTarget::Detail, window, cx);
                    })
                    .favorite_comic(shell, target.clone())
                    .separator()
                    .reveal_comic(id.clone())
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
                .child(
                    div()
                        .w_full()
                        .truncate()
                        .text_color(palette.muted)
                        .text_size(rems(TEXT_CONTROL))
                        .child(meta),
                )
                .into_any_element()
            })
        };
        div()
            .id("library")
            .context_menu(cx, |shell, position| {
                let mut menu = ContextMenu::new(position)
                    .item(
                        if shell.library.favorites_only {
                            "全部漫画"
                        } else {
                            "仅看收藏"
                        },
                        |shell, _, cx| {
                            shell.filter_library(!shell.library.favorites_only, cx);
                        },
                    )
                    .separator()
                    .item("添加文件夹", |shell, _, cx| {
                        shell.choose_paths(true, cx);
                    })
                    .item("打开压缩包", |shell, _, cx| {
                        shell.choose_paths(false, cx);
                    })
                    .separator();
                if !shell.config.library_roots.is_empty() {
                    menu = menu.item("管理导入目录", |shell, _, _| {
                        shell.library.managing = !shell.library.managing;
                        if shell.library.managing {
                            shell.library.grid.scroll.set_offset(point(px(0.), px(0.)));
                        }
                    });
                }
                menu.item("刷新书架", |shell, _, cx| shell.refresh(cx))
            })
            .flex()
            .flex_col()
            .items_center()
            .flex_1()
            .min_h_0()
            .overflow_y_scroll()
            .track_scroll(&library.grid.scroll)
            .px(px(32.))
            .py(px(40.))
            .child(column.child(content))
    }

    fn root_manager(&self, palette: ThemePalette, cx: &Context<Self>) -> Div {
        let mut rows = div()
            .id("library-roots")
            .max_h(px(140.))
            .overflow_y_scroll();
        let roots = &self.config.library_roots;
        for (index, root) in roots.iter().enumerate() {
            let path = root.clone();
            rows = rows.child(
                div()
                    .flex()
                    .pl(px(10.))
                    .h(px(28.))
                    .gap(px(12.))
                    .items_center()
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .truncate()
                            .text_ellipsis_middle()
                            .text_color(palette.muted)
                            .child(root.clone()),
                    )
                    .child(
                        button(
                            ("remove", index),
                            "移除",
                            palette,
                            true,
                            cx.listener(move |shell, _, _, cx| {
                                shell.change_config(cx, |config| {
                                    config.library_roots.retain(|root| root != &path);
                                });
                                shell.library.managing = !shell.config.library_roots.is_empty();
                                shell.refresh(cx);
                            }),
                        )
                        .px(px(12.))
                        .h(px(26.))
                        .text_size(rems(TEXT_CONTROL))
                        .child("移除"),
                    ),
            );
        }
        div()
            .flex()
            .flex_col()
            .flex_none()
            .p(px(10.))
            .bg(palette.surface)
            .rounded(px(10.))
            .text_size(rems(TEXT_CONTROL))
            .child(
                div()
                    .flex()
                    .items_center()
                    .justify_between()
                    .pl(px(10.))
                    .child("导入目录")
                    .child(
                        button(
                            "done",
                            "完成",
                            palette,
                            true,
                            cx.listener(|shell, _, _, cx| {
                                shell.library.managing = false;
                                cx.notify();
                            }),
                        )
                        .h(px(26.))
                        .px(px(12.))
                        .child("完成"),
                    ),
            )
            .child(rows)
    }

    pub(super) fn cover(
        &self,
        location: Option<&PageLocation>,
        width: f32,
        palette: ThemePalette,
    ) -> Div {
        let cover = location
            .and_then(|key| self.media.get(key))
            .and_then(|r| r.as_ref().ok())
            .and_then(|page| page.tiles.first());
        div()
            .flex_none()
            .w(px(width))
            .h(px(width * 1.4))
            .rounded(px(10.))
            .bg(palette.surface)
            .when_some(cover, |el, image| {
                el.child(
                    img(ImageSource::Render(image.clone()))
                        .size_full()
                        .rounded(px(10.))
                        .object_fit(ObjectFit::Cover),
                )
            })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use koma_core::{ChapterId, SourceId};

    #[test]
    fn filtered_shelf_intersects_scan_and_keeps_progress_in_one_caption() {
        let make = |name: &str| ComicSummary {
            id: ComicId {
                source_id: SourceId::local(),
                raw_id: name.into(),
            },
            title: name.into(),
            subtitle: Some("28 页".into()),
            cover: None,
            tags: vec![],
        };
        let mut library = Library {
            comics: vec![make("a"), make("b"), make("c")],
            favorites_only: true,
            ..Library::default()
        };
        let favorites = HashSet::from([make("removed").id, make("b").id]);
        library.refilter(&favorites);
        assert_eq!(library.visible, [1]);
        let progress = ReadingProgress {
            comic_id: make("b").id,
            chapter_id: ChapterId(".".into()),
            page_index: 13,
            scroll_fraction: 0.25,
            updated_at_unix: 1,
        };
        assert_eq!(
            card_meta(&library.comics[1], Some(&progress), true),
            "♥  14/28 页"
        );
        library.refilter(&HashSet::new());
        assert_eq!(library.visible, [] as [usize; 0]);
        library.favorites_only = false;
        library.refilter(&favorites);
        assert_eq!(library.visible, [0, 1, 2]);
    }
}
