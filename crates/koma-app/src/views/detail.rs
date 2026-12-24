use gpui::{Window, div, prelude::*, px, rems};
use koma_core::{ChapterId, ComicDetail, ComicId};
use koma_storage::{load_chapter_pages, load_comic_detail};

use super::{AppShell, pages, reader::ReaderView};
use crate::{
    router::Route,
    theme::{TEXT_BODY, TEXT_CONTROL, ThemePalette},
    ui::{ContextMenu, ContextMenuExt, button},
};

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum OpenTarget {
    Browse,
    Detail,
    FirstChapter,
    History,
}

fn chapter_route(comic: &ComicId, chapter: &ChapterId) -> Route {
    Route::Reader {
        comic_id: comic.clone(),
        chapter_id: chapter.clone(),
    }
}

// Local IDs come from fs::canonicalize. Explorer expects ordinary drive and UNC paths.
fn explorer_path(path: &str) -> String {
    if let Some(network) = path.strip_prefix(r"\\?\UNC\") {
        format!(r"\\{network}")
    } else {
        path.strip_prefix(r"\\?\").unwrap_or(path).to_owned()
    }
}

impl ContextMenu {
    pub(super) fn reveal_comic(self, comic: ComicId) -> Self {
        if comic.source_id != koma_core::SourceId::local() {
            return self;
        }
        self.item("在资源管理器中显示", move |_, _, cx| {
            let path = explorer_path(&comic.raw_id);
            cx.background_spawn(async move {
                if let Err(error) = std::process::Command::new("explorer.exe")
                    .arg("/select,")
                    .arg(&path)
                    .status()
                {
                    eprintln!("Could not show {path} in Explorer: {error}");
                }
            })
            .detach();
        })
    }
}

impl AppShell {
    pub(super) fn open_comic(
        &mut self,
        comic: ComicId,
        target: OpenTarget,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        window.focus(&self.focus_handle(), cx);
        self.open_error = None;
        self.load_detail(comic, target, cx);
    }

    // The shell owns a single navigation task. Replacing or dropping it
    // cancels delivery of results from a previous click or history entry.
    pub(super) fn load_detail(
        &mut self,
        comic: ComicId,
        target: OpenTarget,
        cx: &mut Context<Self>,
    ) {
        self.opening = Some(cx.spawn(async move |shell, cx| {
            let result = cx
                .background_spawn(async move { load_comic_detail(&comic) })
                .await;
            if let Err(error) = shell.update(cx, |shell, cx| {
                match result {
                    Ok(detail) => {
                        if target != OpenTarget::History {
                            let id = &detail.summary.id;
                            let route = match detail.chapters.as_slice() {
                                _ if target == OpenTarget::Detail => {
                                    Route::ComicDetail(id.clone())
                                }
                                [only] => chapter_route(id, &only.id),
                                [first, ..] if target == OpenTarget::FirstChapter => {
                                    chapter_route(id, &first.id)
                                }
                                _ => Route::ComicDetail(id.clone()),
                            };
                            shell.dismiss_overlays();
                            shell.history.navigate(route);
                        }
                        shell.detail = Some(detail);
                        if let Route::Reader {
                            comic_id,
                            chapter_id,
                        } = shell.history.current()
                        {
                            shell.load_pages(comic_id.clone(), chapter_id.clone(), cx);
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
        cx: &mut Context<Self>,
    ) {
        self.opening = Some(cx.spawn(async move |shell, cx| {
            let result = cx
                .background_spawn(async move {
                    load_chapter_pages(&comic, &chapter).map(|pages| (comic, chapter, pages))
                })
                .await;
            if let Err(error) = shell.update(cx, |shell, cx| {
                match result {
                    Ok((comic, chapter, pages)) if !pages.is_empty() => {
                        let title = shell
                            .detail
                            .as_ref()
                            .map_or_else(String::new, |detail| reader_title(detail, &chapter));
                        shell.reader = Some(ReaderView::new(
                            comic,
                            chapter,
                            title,
                            pages,
                            shell.config.default_reading_mode,
                        ));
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
            return viewport.child(
                self.open_error
                    .clone()
                    .unwrap_or_else(|| "正在加载…".into()),
            );
        };
        let viewport = viewport.context_menu(cx, |shell, position| {
            let mut menu = ContextMenu::new(position);
            if let Some(detail) = &shell.detail {
                let id = &detail.summary.id;
                if let Some(first) = detail.chapters.first() {
                    let route = chapter_route(id, &first.id);
                    menu = menu.item("开始阅读", move |shell, window, cx| {
                        shell.navigate(route.clone(), window, cx);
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
                    .child(
                        div()
                            .text_color(palette.muted)
                            .text_size(rems(TEXT_CONTROL))
                            .child(format!("{} 话", detail.chapters.len())),
                    ),
            );
        let contents = div()
            .flex()
            .flex_col()
            .border_t_1()
            .border_b_1()
            .border_color(palette.rule)
            .py(px(6.))
            .children(detail.chapters.iter().enumerate().map(|(i, chapter)| {
                let route = chapter_route(&detail.summary.id, &chapter.id);
                let target = route.clone();
                button(
                    ("chapter", i),
                    chapter.title.clone(),
                    palette,
                    true,
                    cx.listener(move |shell, _, window, cx| {
                        shell.navigate(route.clone(), window, cx);
                    }),
                )
                .context_menu(cx, move |_, position| {
                    let route = target.clone();
                    ContextMenu::new(position).item("阅读此章节", move |shell, window, cx| {
                        shell.navigate(route.clone(), window, cx);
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
                        .children(chapter.page_count.map(|n| format!("{n}p"))),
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
    use super::explorer_path;

    #[test]
    fn explorer_accepts_canonical_drive_and_network_paths() {
        assert_eq!(explorer_path(r"\\?\D:\漫画\A B.cbz"), r"D:\漫画\A B.cbz");
        assert_eq!(
            explorer_path(r"\\?\UNC\server\share\book"),
            r"\\server\share\book"
        );
        assert_eq!(explorer_path(r"C:\Books"), r"C:\Books");
    }
}
