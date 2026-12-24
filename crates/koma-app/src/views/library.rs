use std::ops::Range;

use gpui::{
    Div, ImageSource, ObjectFit, PathPromptOptions, ScrollHandle, Task, Window, div, img,
    prelude::*, px, rems,
};
use koma_core::{ComicSummary, PageLocation};
use koma_storage::{is_supported_archive, scan_roots};

use super::AppShell;
use crate::{
    theme::{TEXT_BODY, TEXT_CONTROL, ThemePalette},
    ui::{button, stroke_icon},
};

const CARD_WIDTH: f32 = 152.;
const COLUMN_GAP: f32 = 24.;
const ROW_GAP: f32 = 28.;

#[derive(Clone, Copy, Default, PartialEq)]
struct GridViewport {
    width: f32,
    height: f32,
    top: f32,
}

struct GridWindow {
    columns: usize,
    cards: Range<usize>,
    before: f32,
    after: f32,
}

impl GridViewport {
    fn visible(self, count: usize, scroll: f32, card_height: f32) -> GridWindow {
        let columns = ((self.width + COLUMN_GAP) / (CARD_WIDTH + COLUMN_GAP))
            .floor()
            .max(1.) as usize;
        let rows = count.div_ceil(columns);
        let stride = card_height + ROW_GAP;
        let start = scroll - self.top;
        let first = ((start + ROW_GAP) / stride).floor() as usize;
        let end = ((start + self.height) / stride).ceil() as usize;
        let first = first.min(rows).saturating_sub(2);
        let end = (end + 2).min(rows);
        GridWindow {
            columns,
            cards: first * columns..(end * columns).min(count),
            before: first as f32 * stride,
            after: (rows - end) as f32 * stride,
        }
    }
}

#[derive(Default)]
pub(super) struct Library {
    comics: Vec<ComicSummary>,
    scan: Option<Task<()>>,
    managing: bool,
    scroll: ScrollHandle,
    viewport: GridViewport,
    message: Option<String>,
}

impl AppShell {
    pub(super) fn refresh(&mut self, cx: &mut Context<Self>) {
        let roots = self.config.library_roots.clone();
        self.library.message = None;
        self.library.scan = Some(cx.spawn(async move |shell, cx| {
            let comics = cx.background_spawn(async move { scan_roots(&roots) }).await;
            if let Err(error) = shell.update(cx, |shell, cx| {
                shell.library.comics = comics;
                shell.library.scan = None;
                shell.media.reset(shell.config.decode_cache_mib, cx);
                cx.notify();
            }) {
                eprintln!("Updating library: {error}");
            }
        }));
        cx.notify();
    }

    fn choose_paths(&mut self, directories: bool, cx: &mut Context<Self>) {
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
        let scroll_y = library.scroll.offset().y;
        let grid =
            library
                .viewport
                .visible(library.comics.len(), -f32::from(scroll_y), card_height);
        let cards = &library.comics[grid.cards.clone()];
        let locations = cards
            .iter()
            .filter_map(|comic| comic.cover.as_ref())
            .collect::<Vec<_>>();
        self.media.thumbnails(&locations, window, cx);

        let empty = library.comics.is_empty();
        let roots = &self.config.library_roots;
        let strip = div()
            .flex()
            .flex_wrap()
            .items_center()
            .justify_end()
            .gap(px(8.))
            .when(!roots.is_empty(), |el| {
                el.child(
                    pill(
                        if library.managing {
                            "收起目录"
                        } else {
                            "管理目录"
                        },
                        palette,
                        cx,
                        |shell, cx| {
                            shell.library.managing = !shell.library.managing;
                            cx.notify();
                        },
                    )
                    .text_color(palette.muted),
                )
            })
            .when(!empty, |el| el.children(import_buttons(palette, cx)))
            .child(pill(
                if library.scan.is_some() {
                    "扫描中…"
                } else {
                    "刷新"
                },
                palette,
                cx,
                Self::refresh,
            ));

        let mut column = div()
            .flex()
            .flex_col()
            .flex_none()
            .flex_grow(1.)
            .w_full()
            .max_w(px(960.))
            .gap(px(20.))
            .child(strip);
        if library.managing {
            for (index, root) in roots.iter().enumerate() {
                let path = root.clone();
                column = column.child(
                    div()
                        .flex()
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
                                    shell.refresh(cx);
                                }),
                            )
                            .px(px(12.))
                            .h(px(26.))
                            .bg(palette.surface)
                            .text_size(rems(TEXT_CONTROL))
                            .child("移除"),
                        ),
                );
            }
        }
        column = column
            .children(library.message.clone())
            .children(self.open_error.clone());

        let content = if empty {
            let note = if roots.is_empty() {
                "添加的漫画会显示在这里。"
            } else if library.scan.is_some() {
                "正在扫描书架…"
            } else {
                "未找到可阅读的漫画。"
            };
            let art = "M12 6Q8 3 2 5v14q6-2 10 1 4-3 10-1V5Q16 3 12 6v14 M16 5v6l1.5-1 1.5 1V4.5";
            div()
                .flex()
                .flex_col()
                .flex_none()
                .flex_grow(1.)
                .items_center()
                .justify_center()
                .gap(px(16.))
                .pb(px(64.))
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
                        .child(note),
                )
                .child(
                    div()
                        .flex()
                        .gap(px(8.))
                        .children(import_buttons(palette, cx)),
                )
        } else {
            // Measure just the grid container, including the variable-height toolbar above it.
            let viewport = library.viewport;
            let scroll = library.scroll.clone();
            let entity = cx.weak_entity();
            column = column.on_children_prepainted(move |bounds, window, cx| {
                let Some(grid) = bounds.last() else { return };
                let view = scroll.bounds();
                let offset = window.pixel_snap_point(window.element_offset());
                let measured = GridViewport {
                    width: grid.size.width.into(),
                    height: view.size.height.into(),
                    top: window.pixel_snap(grid.top() - offset.y - view.top()).into(),
                };
                // GPUI may clamp the offset during layout after a rescan.
                if measured != viewport || scroll.offset().y != scroll_y {
                    let entity = entity.clone();
                    cx.defer(move |cx| {
                        if let Some(shell) = entity.upgrade() {
                            shell.update(cx, |shell, cx| {
                                shell.library.viewport = measured;
                                cx.notify();
                            });
                        }
                    });
                }
            });
            let rows = cards.chunks(grid.columns).enumerate().map(|(row, comics)| {
                let start = grid.cards.start + row * grid.columns;
                div()
                    .flex()
                    .flex_none()
                    .gap(px(COLUMN_GAP))
                    .h(px(card_height))
                    .children(comics.iter().enumerate().map(|(column, comic)| {
                        let i = start + column;
                        let id = comic.id.clone();
                        button(
                            ("comic", i),
                            comic.title.clone(),
                            palette,
                            true,
                            cx.listener(move |shell, _, window, cx| {
                                shell.open_comic(id.clone(), window, cx);
                            }),
                        )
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
                                .children(comic.subtitle.clone()),
                        )
                    }))
            });
            div()
                .flex()
                .flex_col()
                .flex_none()
                .w_full()
                .child(div().flex_none().h(px(grid.before)))
                .child(
                    div()
                        .flex()
                        .flex_col()
                        .flex_none()
                        .gap(px(ROW_GAP))
                        .children(rows),
                )
                .child(div().flex_none().h(px(grid.after)))
        };
        div()
            .id("library")
            .flex()
            .flex_col()
            .items_center()
            .flex_1()
            .min_h_0()
            .overflow_y_scroll()
            .track_scroll(&library.scroll)
            .px(px(32.))
            .pt(px(24.))
            .pb(px(40.))
            .child(column.child(content))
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

fn pill(
    label: &'static str,
    palette: ThemePalette,
    cx: &Context<AppShell>,
    action: impl Fn(&mut AppShell, &mut Context<AppShell>) + 'static,
) -> gpui::Stateful<Div> {
    button(
        label,
        label,
        palette,
        true,
        cx.listener(move |shell, _, _, cx| action(shell, cx)),
    )
    .h(px(26.))
    .px(px(12.))
    .text_size(rems(TEXT_CONTROL))
    .bg(palette.surface)
    .child(label)
}

fn import_buttons(palette: ThemePalette, cx: &Context<AppShell>) -> [gpui::Stateful<Div>; 2] {
    [("添加文件夹", true), ("打开压缩包", false)].map(|(label, folders)| {
        pill(label, palette, cx, move |shell, cx| {
            shell.choose_paths(folders, cx);
        })
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn wrapped_rows_preserve_exact_height_with_overscan_and_partial_last_row() {
        let mut view = GridViewport {
            width: 504.,
            height: 600.,
            top: 70.,
        };
        let top = view.visible(299, 0., 272.);
        assert_eq!(top.columns, 3);
        assert_eq!(top.cards, 0..12);
        assert_eq!((top.before, top.after), (0., 96. * 300.));

        let middle = view.visible(299, 3070., 272.);
        assert_eq!(middle.cards, 24..42);
        assert_eq!((middle.before, middle.after), (8. * 300., 86. * 300.));
        let mounted = middle.cards.len().div_ceil(middle.columns) as f32;
        let height = middle.before + mounted * 300. - ROW_GAP + middle.after;
        assert!((height - 29_972.).abs() < f32::EPSILON);

        let end = view.visible(299, 29_442., 272.);
        assert_eq!(end.cards, 288..299);
        assert_eq!((end.before, end.after), (96. * 300., 0.));
        assert_eq!(view.visible(5, 29_442., 272.).cards, 0..5);
        view.width = 503.;
        assert_eq!(view.visible(299, 0., 272.).columns, 2);
        assert_eq!(view.visible(0, 0., 272.).cards, 0..0);
    }
}
