use super::{AppShell, detail::OpenTarget, dialogs::Dialog, grid::card_metrics, pages};
use crate::{
    theme::{TEXT_CONTROL, ThemePalette},
    ui::{CONTROL_HEIGHT, ContextMenu, ContextMenuExt, button, scrollbar},
};
use gpui::{Div, Window, div, prelude::*, px, rems};
use koma_core::{ChapterId, PageLocation, ReadingProgress};

fn caption(row: &ReadingProgress) -> String {
    let page = row.page_index.saturating_add(1);
    if let Some(chapter) = row
        .chapter_title
        .as_deref()
        .filter(|title| !title.trim().is_empty())
        && !matches!(
            row.chapter_id.0.as_str(),
            "." | "default" | ChapterId::IMPLICIT_SINGLE
        )
    {
        format!("{chapter} · 第 {page} 页")
    } else if let Some(total) = row.total_pages.filter(|total| *total >= page) {
        format!("第 {page} / {total} 页")
    } else {
        format!("第 {page} 页")
    }
}

impl AppShell {
    pub(super) fn history_view(
        &mut self,
        palette: ThemePalette,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Div {
        if self.persistence.history_dirty
            || self.persistence.history_order.len() != self.reading_progress.len()
        {
            let mut order: Vec<_> = self.reading_progress.keys().cloned().collect();
            order.sort_unstable_by(|a, b| {
                let ra = &self.reading_progress[a];
                let rb = &self.reading_progress[b];
                (
                    std::cmp::Reverse(ra.updated_at_unix),
                    &ra.comic_id.source_id.0,
                    &ra.comic_id.raw_id,
                )
                    .cmp(&(
                        std::cmp::Reverse(rb.updated_at_unix),
                        &rb.comic_id.source_id.0,
                        &rb.comic_id.raw_id,
                    ))
            });
            self.persistence.history_order = order;
            self.persistence.history_dirty = false;
        }
        let total_rows = self.persistence.history_order.len();
        let layout = &self.history_grid;
        let (line, height) = card_metrics(self.config.font.base_size_px);
        let grid = layout.visible(total_rows, height);
        let cards: Vec<_> = self.persistence.history_order[grid.cards.clone()]
            .iter()
            .filter_map(|id| self.reading_progress.get(id))
            .map(|row| {
                let local = self.library.find(&row.comic_id);
                let title = row
                    .comic_title
                    .as_deref()
                    .filter(|t| !t.trim().is_empty())
                    .or_else(|| local.map(|c| c.title.as_str()))
                    .unwrap_or(&row.comic_id.raw_id);
                let cover = row
                    .cover
                    .as_ref()
                    .or_else(|| local.and_then(|c| c.cover.as_ref()));
                (row, title, cover)
            })
            .collect();
        let locations = cards
            .iter()
            .filter_map(|(_, _, cover)| *cover)
            .filter(|cover| match cover {
                PageLocation::RemoteUrl { source_id, .. } => {
                    !self.explore.restoring.contains(source_id)
                }
                _ => true,
            })
            .collect::<Vec<_>>();
        self.media.thumbnails(&locations, window, cx);
        let content = grid.rows(height, |i| {
            let Some(&(row, title, cover)) = cards.get(i - grid.cards.start) else {
                return div().into_any_element();
            };
            let id = row.comic_id.clone();
            let target = id.clone();
            let card = button(
                ("history-card", i),
                title.to_owned(),
                palette,
                true,
                cx.listener(move |shell, _, window, cx| {
                    shell.open_comic(id.clone(), OpenTarget::Detail, window, cx);
                }),
            )
            .debug_selector(|| format!("history-{i}"))
            .context_menu(cx, move |_, position| {
                let remove = target.clone();
                ContextMenu::new(position).item("移出历史", move |shell, _, cx| {
                    shell.remove_history(Some(remove.clone()), cx);
                })
            });
            self.comic_card(
                card,
                cover,
                title.to_owned(),
                Some(caption(row)),
                (line, height),
                palette,
            )
        });
        let column = div().flex().flex_col().flex_none().w_full().child(content);
        div()
            .flex()
            .flex_col()
            .flex_1()
            .min_h_0()
            .pt(pages::PAGE_PAD_TOP)
            .child(
                div()
                    .flex()
                    .items_center()
                    .justify_between()
                    .pl(pages::PAGE_PAD_LEFT)
                    .pr(pages::PAGE_PAD_RIGHT)
                    .h(CONTROL_HEIGHT)
                    .flex_none()
                    .child(pages::heading(self, "历史"))
                    .child(
                        button(
                            "clear-history",
                            "清空历史",
                            palette,
                            total_rows > 0,
                            cx.listener(|shell, _, _, cx| {
                                shell.open_dialog(Dialog::ClearHistory, cx);
                            }),
                        )
                        .h(CONTROL_HEIGHT)
                        .px(px(10.))
                        .text_size(rems(TEXT_CONTROL))
                        .debug_selector(|| "clear-history".into())
                        .child("清空历史"),
                    ),
            )
            .child(
                div()
                    .id("history-grid")
                    .flex()
                    .flex_col()
                    .flex_1()
                    .min_h_0()
                    .overflow_y_scroll()
                    .track_scroll(&layout.scroll)
                    .pl(pages::PAGE_PAD_LEFT)
                    .pr(pages::PAGE_PAD_RIGHT)
                    .pt(px(18.))
                    .pb(px(36.))
                    .when(total_rows == 0, |el| {
                        el.child(div().text_color(palette.muted).child("暂无阅读历史"))
                    })
                    .child(layout.measure(column, cx, |shell| &mut shell.history_grid)),
            )
            .child(scrollbar("history-scrollbar", &layout.scroll, palette))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn legacy_rows_and_single_volume_captions() -> serde_json::Result<()> {
        let mut row: ReadingProgress = serde_json::from_str(
            r#"{"comic_id":{"source_id":"demo","raw_id":"a"},"chapter_id":"ep12","page_index":7,"scroll_fraction":0.0,"updated_at_unix":1}"#,
        )?;
        assert_eq!(caption(&row), "第 8 页");
        row.total_pages = Some(24);
        row.chapter_title = Some("第 12 话".into());
        assert_eq!(caption(&row), "第 12 话 · 第 8 页");
        row.chapter_id = ChapterId::implicit_single();
        assert_eq!(caption(&row), "第 8 / 24 页");
        Ok(())
    }
}
