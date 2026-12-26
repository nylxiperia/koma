use std::collections::HashMap;

use gpui::{
    Div, ImageSource, ObjectFit, PathPromptOptions, ScrollHandle, Task, Window, div, img,
    prelude::*, px, rems,
};
use koma_core::{ComicId, ComicSummary, PageLocation, ReadingProgress};
use koma_storage::{is_supported_archive, scan_roots};

use super::{
    AppShell,
    detail::OpenTarget,
    grid::{Grid, card_metrics},
    pages,
};
use crate::{
    theme::{TEXT_CONTROL, ThemePalette},
    ui::{CONTROL_HEIGHT, ContextMenu, ContextMenuExt, button, scrollbar},
};

#[derive(Default)]
pub(super) struct Library {
    pub(super) comics: Vec<ComicSummary>,
    by_id: HashMap<ComicId, usize>,
    scan: Option<Task<()>>,
    pub(super) managing: bool,
    grid: Grid,
    roots_scroll: ScrollHandle,
}

impl Library {
    pub(super) fn set_comics(&mut self, comics: Vec<ComicSummary>) {
        self.by_id.clear();
        self.by_id.reserve(comics.len());
        for (i, comic) in comics.iter().enumerate() {
            self.by_id.insert(comic.id.clone(), i);
        }
        self.comics = comics;
    }

    pub(super) fn find(&self, id: &ComicId) -> Option<&ComicSummary> {
        if self.by_id.len() == self.comics.len() {
            self.by_id.get(id).and_then(|&i| self.comics.get(i))
        } else {
            self.comics.iter().find(|c| &c.id == id)
        }
    }
}

fn card_meta(comic: &ComicSummary, progress: Option<&ReadingProgress>) -> String {
    let mut text = String::new();
    if let Some(progress) = progress {
        let page = progress.page_index.saturating_add(1);
        let chapter = &progress.chapter_id.0;
        let note = if let Some(total) = comic
            .subtitle
            .as_deref()
            .and_then(|s| s.strip_suffix(" 页"))
        {
            format!("{page}/{total} 页")
        } else if matches!(
            chapter.as_str(),
            "." | "default" | koma_core::ChapterId::IMPLICIT_SINGLE
        ) {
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
    pub(super) fn refresh(&mut self, cx: &mut Context<Self>) {
        let roots = self.config.library_roots.clone();
        self.library.scan = Some(cx.spawn(async move |shell, cx| {
            let comics = cx.background_spawn(async move { scan_roots(&roots) }).await;
            if let Err(error) = shell.update(cx, |shell, cx| {
                shell.library.set_comics(comics);
                shell.library.scan = None;
                shell.media.reset(shell.config.decode_cache_mib, cx);
                cx.notify();
            }) {
                eprintln!("Updating library: {error}");
            }
        }));
        cx.notify();
    }

    fn choose_paths(directories: bool, cx: &mut Context<Self>) {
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
                    Err(message) => shell.toast.show(message, cx),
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
                            shell.toast.show(
                                "已跳过不支持的文件。请选择 ZIP、CBZ、7Z 或 CB7。".into(),
                                cx,
                            );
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
        let managing = self.library.managing;
        let has_roots = !self.config.library_roots.is_empty();
        let actions = pages::header_row()
            .children(
                [("添加文件夹", true), ("打开压缩包", false)].map(|(label, folders)| {
                    pages::pill(
                        label,
                        label,
                        false,
                        palette,
                        cx.listener(move |_, _, _, cx| Self::choose_paths(folders, cx)),
                    )
                }),
            )
            .when(has_roots, |el| {
                el.child(pages::pill(
                    "roots",
                    "管理目录",
                    managing,
                    palette,
                    cx.listener(|s, _, _, cx| {
                        s.library.managing = !s.library.managing;
                        cx.notify();
                    }),
                ))
            });
        let header = div()
            .flex()
            .flex_col()
            .flex_none()
            .w_full()
            .gap(px(16.))
            .child(actions)
            .when(managing && has_roots, |el| {
                el.child(self.root_manager(palette, cx))
            });
        div()
            .flex()
            .flex_col()
            .flex_1()
            .min_h_0()
            .items_start()
            .pt(pages::PAGE_PAD_TOP)
            .child(
                div()
                    .flex()
                    .justify_start()
                    .w_full()
                    .pl(pages::PAGE_PAD_LEFT)
                    .pr(pages::PAGE_PAD_RIGHT)
                    .child(header),
            )
            .child(self.comic_grid(palette, window, cx))
            .child(scrollbar(
                "library-scrollbar",
                &self.library.grid.scroll,
                palette,
            ))
    }

    fn comic_grid(
        &mut self,
        palette: ThemePalette,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> gpui::Stateful<Div> {
        let layout = &self.library.grid;
        let comics = &self.library.comics;
        let (line, card_height) = card_metrics(self.config.font.base_size_px);
        let grid = layout.visible(comics.len(), card_height);
        let locations = grid
            .cards
            .clone()
            .filter(|&i| !self.explore.restoring.contains(&comics[i].id.source_id))
            .filter_map(|i| comics[i].cover.as_ref())
            .collect::<Vec<_>>();
        self.media.thumbnails(&locations, window, cx);

        let content = grid.rows(card_height, |i| {
            let comic = &comics[i];
            let meta = card_meta(comic, self.reading_progress.get(&comic.id));
            let id = comic.id.clone();
            let target = comic.clone();
            let card = button(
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
                menu.reveal_comic(id.clone())
            });
            self.comic_card(
                card,
                comic.cover.as_ref(),
                comic.title.clone(),
                Some(meta),
                (line, card_height),
                palette,
            )
        });
        let column = div().flex().flex_col().flex_none().w_full().child(content);
        div()
            .id("library")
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
            .pt(px(18.))
            .pb(px(36.))
            .child(layout.measure(column, cx, |shell| &mut shell.library.grid))
    }

    fn root_manager(&self, palette: ThemePalette, cx: &Context<Self>) -> Div {
        let mut rows = div()
            .id("library-roots")
            .track_scroll(&self.library.roots_scroll)
            .max_h(px(140.))
            .pr(px(14.))
            .overflow_y_scroll();
        let roots = &self.config.library_roots;
        for (index, root) in roots.iter().enumerate() {
            let path = root.clone();
            rows = rows.child(
                div()
                    .flex()
                    .pl(px(10.))
                    .h(CONTROL_HEIGHT)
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
                        .h(CONTROL_HEIGHT)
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
                        .h(CONTROL_HEIGHT)
                        .px(px(12.))
                        .child("完成"),
                    ),
            )
            .child(rows)
            .child(scrollbar(
                "roots-scrollbar",
                &self.library.roots_scroll,
                palette,
            ))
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
    use koma_core::{ChapterId, ComicId, SourceId};

    #[test]
    fn card_caption_shows_local_reading_progress() {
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
        let comic = make("b");
        let progress = ReadingProgress {
            comic_title: None,
            chapter_title: None,
            cover: None,
            total_pages: None,
            comic_id: comic.id.clone(),
            chapter_id: ChapterId(".".into()),
            page_index: 13,
            scroll_fraction: 0.25,
            updated_at_unix: 1,
        };
        assert_eq!(card_meta(&comic, Some(&progress)), "14/28 页");
        assert_eq!(card_meta(&comic, None), "28 页");
    }
}
