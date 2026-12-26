use std::collections::HashMap;

use gpui::{div, prelude::*, px, relative, rems};
use koma_core::{ComicDetail, ComicId, DownloadStatus as Status, DownloadTask};

use super::{AppShell, detail::reveal_path, pages};
use crate::{
    downloads::DownloadManager,
    router::Route,
    theme::{TEXT_BODY, TEXT_CONTROL, ThemePalette},
    ui::{ContextMenu, ContextMenuExt, scrollbar},
};

impl ContextMenu {
    pub(super) fn download_actions(self, task: &DownloadTask, queue: bool) -> Self {
        let comic = task.comic_id.clone();
        let chapter = task.chapter_id.clone();
        let (menu, delete_label) = match task.status {
            Status::Completed => {
                let entry = task.clone();
                let menu = self.item("在资源管理器中显示", move |shell, _, cx| {
                    let Some(reader) = shell.downloads.as_ref().map(DownloadManager::reader) else {
                        return;
                    };
                    let task = entry.clone();
                    cx.background_spawn(async move {
                        match reader.checked_dir(&task) {
                            Ok(dir) => reveal_path(&dir.to_string_lossy()),
                            Err(e) => eprintln!("Opening download directory: {e}"),
                        }
                    })
                    .detach();
                });
                (menu, "删除本地下载")
            }
            Status::Queued | Status::Downloading => {
                let menu = self.item("暂停下载", move |shell, _, _| {
                    if let Some(m) = &shell.downloads {
                        m.pause(&comic, &chapter);
                    }
                });
                (menu, "取消并删除")
            }
            Status::Paused | Status::Failed => {
                let menu = self.item("继续下载", move |shell, _, _| {
                    if let Some(m) = &shell.downloads {
                        m.resume(&comic, &chapter);
                    }
                });
                (menu, "删除任务")
            }
        };
        if !queue && task.status != Status::Completed {
            return menu;
        }
        let comic = task.comic_id.clone();
        let chapter = task.chapter_id.clone();
        menu.separator().item(delete_label, move |shell, _, _| {
            if let Some(m) = &shell.downloads {
                m.remove(&comic, &chapter);
            }
        })
    }
}

impl AppShell {
    pub(super) fn downloaded_detail(&self, comic: &ComicId) -> Option<ComicDetail> {
        self.downloads.as_ref()?.downloaded_detail(comic)
    }

    pub(super) fn downloads_view(
        &self,
        palette: ThemePalette,
        cx: &Context<Self>,
    ) -> impl IntoElement {
        let viewport = div().size_full();
        let Some(manager) = self.downloads.as_ref().filter(|m| !m.tasks().is_empty()) else {
            return viewport
                .pl(pages::PAGE_PAD_LEFT)
                .pr(pages::PAGE_PAD_RIGHT)
                .pt(pages::PAGE_PAD_TOP)
                .text_color(palette.muted)
                .child("暂无下载任务");
        };
        let tasks = manager.tasks();
        let pause = tasks
            .iter()
            .any(|t| matches!(t.status, Status::Queued | Status::Downloading));
        let resume = tasks
            .iter()
            .any(|t| matches!(t.status, Status::Paused | Status::Failed));
        let clear = tasks.iter().any(|t| t.status == Status::Failed);
        let action = |label: &'static str, run: fn(&DownloadManager)| {
            pages::pill(
                label,
                label,
                false,
                palette,
                cx.listener(move |shell, _, _, _| {
                    if let Some(manager) = &shell.downloads {
                        run(manager);
                    }
                }),
            )
        };
        let controls = pages::header_row()
            .w_full()
            .when(pause, |el| {
                el.child(action("全部暂停", DownloadManager::pause_all))
            })
            .when(resume, |el| {
                el.child(action("全部继续", DownloadManager::resume_all))
            })
            .when(clear, |el| {
                el.child(action("清理失败任务", DownloadManager::clear_failed))
            });
        // Preserve first appearance across progress updates.
        let mut positions = HashMap::new();
        let mut groups: Vec<Vec<(usize, &DownloadTask)>> = Vec::new();
        for (i, task) in manager.tasks().iter().enumerate() {
            let index = positions.entry(&task.comic_id).or_insert_with(|| {
                groups.push(Vec::new());
                groups.len() - 1
            });
            groups[*index].push((i, task));
        }
        let list = div()
            .id("downloads")
            .size_full()
            .track_scroll(&self.downloads_scroll)
            .overflow_y_scroll()
            .flex()
            .flex_col()
            .items_start()
            .pl(pages::PAGE_PAD_LEFT)
            .pr(pages::PAGE_PAD_RIGHT)
            .pt(pages::PAGE_PAD_TOP)
            .pb(px(20.))
            .gap(px(28.))
            .when(pause || resume, |el| el.child(controls))
            .children(groups.into_iter().enumerate().map(|(index, rows)| {
                let first = rows[0].1;
                let comic = first.comic_id.clone();
                let heading = pages::heading(self, first.comic_title.clone())
                    .truncate()
                    .id(("download-comic", index))
                    .when(
                        rows.iter().any(|(_, t)| t.status == Status::Completed),
                        |el| {
                            el.cursor_pointer().on_click(cx.listener(
                                move |shell, _, window, cx| {
                                    if let Some(detail) = shell.downloaded_detail(&comic) {
                                        shell.set_detail(Some(detail));
                                        shell.chapter_group = 0;
                                        shell.navigate(
                                            Route::ComicDetail(comic.clone()),
                                            window,
                                            cx,
                                        );
                                    }
                                },
                            ))
                        },
                    );
                div()
                    .flex()
                    .flex_none()
                    .flex_col()
                    .w_full()
                    .gap(px(14.))
                    .child(heading)
                    .child(
                        div()
                            .border_t_1()
                            .border_b_1()
                            .border_color(palette.rule)
                            .py(px(6.))
                            .children(
                                rows.into_iter()
                                    .map(|(i, task)| self.download_row(i, task, palette, cx)),
                            ),
                    )
            }));
        viewport.child(list).child(scrollbar(
            "downloads-scrollbar",
            &self.downloads_scroll,
            palette,
        ))
    }

    fn download_row(
        &self,
        i: usize,
        task: &DownloadTask,
        palette: ThemePalette,
        cx: &Context<Self>,
    ) -> impl IntoElement {
        let label = match task.status {
            Status::Queued => "等待中",
            Status::Downloading => "下载中",
            Status::Paused => "已暂停",
            Status::Completed => "已完成",
            Status::Failed => "失败",
        };
        let complete = task.status == Status::Completed;
        let progress = if complete {
            format!("{} 页", task.total_pages)
        } else {
            format!("{} / {}", task.completed_pages, task.total_pages)
        };
        let fraction =
            task.completed_pages.min(task.total_pages) as f32 / task.total_pages.max(1) as f32;
        let route = Route::Reader {
            comic_id: task.comic_id.clone(),
            chapter_id: task.chapter_id.clone(),
        };
        let (comic, chapter) = (task.comic_id.clone(), task.chapter_id.clone());
        div()
            .id(("download-chapter", i))
            .flex()
            .flex_col()
            .gap(px(6.))
            .rounded(px(6.))
            .px(px(8.))
            .py(px(11.))
            .hover(|s| s.bg(palette.hover))
            .when(complete, |el| {
                el.cursor_pointer()
                    .on_click(cx.listener(move |shell, _, window, cx| {
                        shell.navigate(route.clone(), window, cx);
                    }))
            })
            .context_menu(cx, move |shell, position| {
                let menu = ContextMenu::new(position);
                let Some(task) = shell
                    .downloads
                    .as_ref()
                    .and_then(|m| m.task(&comic, &chapter))
                else {
                    return menu;
                };
                menu.download_actions(task, true)
            })
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap(px(18.))
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .truncate()
                            .text_size(rems(TEXT_BODY))
                            .child(task.chapter_title.clone()),
                    )
                    .child(
                        pages::mono(&self.settings)
                            .flex_none()
                            .text_color(palette.muted)
                            .child(progress),
                    )
                    .child(
                        div()
                            .flex_none()
                            .text_right()
                            .w(rems(TEXT_CONTROL * 3.5))
                            .text_size(rems(TEXT_CONTROL))
                            .text_color(palette.muted)
                            .child(label),
                    ),
            )
            .when(!complete && task.status != Status::Failed, |el| {
                el.child(
                    div()
                        .h(px(2.))
                        .w_full()
                        .bg(palette.surface)
                        .child(div().h_full().w(relative(fraction)).bg(palette.accent)),
                )
            })
    }
}
