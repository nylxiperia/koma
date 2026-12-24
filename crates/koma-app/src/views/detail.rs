use gpui::{Window, div, prelude::*, px, rems};
use koma_core::{ChapterId, ComicDetail, ComicId};
use koma_storage::{load_chapter_pages, load_comic_detail};

use super::{AppShell, pages, reader::ReaderView};
use crate::{
    router::Route,
    theme::{TEXT_BODY, TEXT_CONTROL, ThemePalette},
    ui::button,
};

impl AppShell {
    pub(super) fn open_comic(
        &mut self,
        comic: ComicId,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        window.focus(&self.focus_handle(), cx);
        self.open_error = None;
        self.load_detail(comic, true, cx);
    }

    // The shell owns a single navigation task. Replacing or dropping it
    // cancels delivery of results from a previous click or history entry.
    pub(super) fn load_detail(&mut self, comic: ComicId, from_card: bool, cx: &mut Context<Self>) {
        self.opening = Some(cx.spawn(async move |shell, cx| {
            let result = cx
                .background_spawn(async move { load_comic_detail(&comic) })
                .await;
            if let Err(error) = shell.update(cx, |shell, cx| {
                match result {
                    Ok(detail) => {
                        let comic_id = detail.summary.id.clone();
                        if from_card {
                            let route = match detail.chapters.as_slice() {
                                [only] => Route::Reader {
                                    comic_id,
                                    chapter_id: only.id.clone(),
                                },
                                _ => Route::ComicDetail(comic_id),
                            };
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
        let chapter_button = |index: usize, label: String, primary: bool| {
            let route = Route::Reader {
                comic_id: detail.summary.id.clone(),
                chapter_id: detail.chapters[index].id.clone(),
            };
            button(
                (if primary { "start" } else { "chapter" }, index),
                label,
                if primary {
                    ThemePalette {
                        hover: palette.muted,
                        ..palette
                    }
                } else {
                    palette
                },
                true,
                cx.listener(move |shell, _, window, cx| shell.navigate(route.clone(), window, cx)),
            )
        };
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
                    )
                    .when(!detail.chapters.is_empty(), |el| {
                        el.child(
                            chapter_button(0, "开始阅读".into(), true)
                                .mt(px(12.))
                                .h(px(26.))
                                .px(px(14.))
                                .bg(palette.ink)
                                .text_color(palette.paper)
                                .text_size(rems(TEXT_CONTROL))
                                .child("开始阅读"),
                        )
                    }),
            );
        let contents = div()
            .flex()
            .flex_col()
            .border_t_1()
            .border_b_1()
            .border_color(palette.rule)
            .py(px(6.))
            .children(detail.chapters.iter().enumerate().map(|(i, chapter)| {
                chapter_button(i, chapter.title.clone(), false)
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
