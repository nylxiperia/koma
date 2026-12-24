use gpui::{Div, KeyDownEvent, Pixels, Point, Window, div, prelude::*, px, rems, size};
use koma_core::{FavoriteImage, FavoriteImageId, PageLocation, model::PageId};

use super::{
    AppShell,
    detail::OpenTarget,
    grid::{CARD_WIDTH, Grid},
    library::Collection,
    pages,
    reader::fitted,
};
use crate::{
    theme::{TEXT_CONTROL, ThemePalette},
    ui::{ContextMenu, ContextMenuExt, button, icon},
};

#[derive(Clone, Copy, Default, PartialEq, Eq)]
enum FavoritesTab {
    #[default]
    Comics,
    Images,
}

#[derive(Default)]
pub(super) struct Gallery {
    tab: FavoritesTab,
    pub(super) comics: Grid,
    grid: Grid,
    pub(super) lightbox: Option<usize>,
}

pub(super) fn source_page(image: &FavoriteImage) -> Option<PageId> {
    Some(PageId {
        comic_id: image.source_comic_id.clone()?,
        chapter_id: image.source_chapter_id.clone()?,
        index: image.source_page_index?,
    })
}

fn location(image: &FavoriteImage) -> PageLocation {
    PageLocation::LocalFile {
        path: image.local_file_path.clone(),
    }
}

fn plate_menu(image: &FavoriteImage, position: Point<Pixels>) -> ContextMenu {
    let mut menu = ContextMenu::new(position);
    if let Some(page) = source_page(image) {
        menu = menu.item("跳回原漫画此页", move |shell, window, cx| {
            shell.preview(None, cx);
            shell.open_comic(
                page.comic_id.clone(),
                OpenTarget::Page(page.chapter_id.clone(), page.index),
                window,
                cx,
            );
        });
    }
    let id = image.id.clone();
    menu.reveal_file(image.local_file_path.clone())
        .separator()
        .item("移出收藏", move |shell, _, cx| {
            shell.remove_image(id.clone(), cx);
        })
}

impl AppShell {
    fn remove_image(&mut self, id: FavoriteImageId, cx: &mut Context<Self>) {
        if !self.persistence.removing.insert(id.clone()) {
            return;
        }
        let target = id.clone();
        self.write_db(
            cx,
            "移出收藏",
            move |db| {
                db.remove_favorite_image(&target)?;
                Ok(())
            },
            move |shell, result, cx| {
                shell.persistence.removing.remove(&id);
                if result.is_some()
                    && let Some(image) = shell.forget_image(&id)
                    && let Some(page) = source_page(&image)
                {
                    shell.page_hint(&page, "已取消收藏", cx);
                }
            },
        );
    }

    pub(super) fn forget_image(&mut self, id: &FavoriteImageId) -> Option<FavoriteImage> {
        let index = self
            .favorite_images
            .iter()
            .position(|image| &image.id == id)?;
        self.gallery.lightbox =
            self.gallery
                .lightbox
                .and_then(|current| match current.cmp(&index) {
                    std::cmp::Ordering::Equal => None,
                    std::cmp::Ordering::Greater => Some(current - 1),
                    std::cmp::Ordering::Less => Some(current),
                });
        Some(self.favorite_images.remove(index))
    }

    fn preview(&mut self, index: Option<usize>, cx: &mut Context<Self>) {
        self.gallery.lightbox = index.filter(|&i| i < self.favorite_images.len());
        cx.notify();
    }

    pub(super) fn gallery_key(&mut self, event: &KeyDownEvent, cx: &mut Context<Self>) {
        let Some(index) = self.gallery.lightbox else {
            return;
        };
        let next = match event.keystroke.key.as_str() {
            "escape" => None,
            "left" => Some(index.saturating_sub(1)),
            "right" => Some((index + 1).min(self.favorite_images.len().saturating_sub(1))),
            _ => return,
        };
        cx.stop_propagation();
        self.preview(next, cx);
    }

    pub(super) fn favorites_view(
        &mut self,
        palette: ThemePalette,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Div {
        if let Some(image) = self
            .gallery
            .lightbox
            .and_then(|i| self.favorite_images.get(i))
        {
            let key = location(image);
            self.media.pages(None, &[&key], &[], window, cx);
            return self.lightbox(image, &key, palette, window, cx);
        }
        let tabs = pages::segmented(
            [
                ("漫画", FavoritesTab::Comics),
                ("图片", FavoritesTab::Images),
            ],
            self.gallery.tab,
            palette,
            cx,
            |shell, tab, cx| {
                shell.gallery.tab = tab;
                cx.notify();
            },
        );
        let content = match self.gallery.tab {
            FavoritesTab::Comics => self
                .comic_grid(Collection::Favorites, palette, window, cx)
                .into_any_element(),
            FavoritesTab::Images => self.image_grid(palette, window, cx).into_any_element(),
        };
        div()
            .flex()
            .flex_col()
            .items_center()
            .flex_1()
            .min_h_0()
            .pt(px(36.))
            .child(
                div()
                    .flex()
                    .justify_center()
                    .w_full()
                    .flex_none()
                    .px(px(32.))
                    .child(div().flex().w_full().max_w(px(960.)).child(tabs)),
            )
            .child(content)
    }

    fn image_grid(
        &mut self,
        palette: ThemePalette,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Div {
        if self.favorite_images.is_empty() {
            self.media.thumbnails(&[], window, cx);
            return div().size_full();
        }
        let line = (self.config.font.base_size_px * 1.4).ceil();
        let height = (CARD_WIDTH * 1.4).ceil() + 10. + line;
        let grid = &self.gallery.grid;
        let visible = grid.visible(self.favorite_images.len(), height);
        let locations: Vec<_> = self.favorite_images[visible.cards.clone()]
            .iter()
            .map(location)
            .collect();
        self.media
            .thumbnails(&locations.iter().collect::<Vec<_>>(), window, cx);
        let rows = visible.rows(height, |i| {
            let image = &self.favorite_images[i];
            let target = image.clone();
            let title = image
                .source_comic_title
                .as_ref()
                .map(|title| format!("《{title}》"));
            let reference = image
                .source_page_index
                .filter(|_| title.is_some())
                .map_or_else(
                    || format!("{} × {}", image.width, image.height),
                    |page| format!("p. {:02}", page.saturating_add(1)),
                );
            let key = &locations[i - visible.cards.start];
            let label = format!("{} {reference}", title.as_deref().unwrap_or("收藏画页"));
            button(
                ("plate", i),
                label,
                palette,
                true,
                cx.listener(move |shell, _, window, cx| {
                    window.focus(&shell.focus_handle(), cx);
                    shell.preview(Some(i), cx);
                }),
            )
            .context_menu(cx, move |_, position| plate_menu(&target, position))
            .flex_col()
            .rounded(px(10.))
            .w(px(CARD_WIDTH))
            .h(px(height))
            .gap(px(10.))
            .child(self.cover(Some(key), CARD_WIDTH, palette))
            .child(
                div()
                    .flex()
                    .items_center()
                    .justify_center()
                    .w_full()
                    .gap(px(4.))
                    .text_color(palette.muted)
                    .text_size(rems(TEXT_CONTROL))
                    .line_height(px(line))
                    .when_some(title, |el, title| {
                        el.child(div().min_w_0().truncate().child(title)).child("·")
                    })
                    .child(pages::mono(&self.settings).flex_none().child(reference)),
            )
            .into_any_element()
        });
        let column = div()
            .flex()
            .flex_none()
            .flex_col()
            .w_full()
            .max_w(px(960.))
            .gap(px(20.))
            .child(rows);
        div().w_full().min_h_0().flex_1().flex().child(
            div()
                .id("plates")
                .flex()
                .flex_col()
                .items_center()
                .flex_1()
                .min_h_0()
                .overflow_y_scroll()
                .track_scroll(&grid.scroll)
                .px(px(32.))
                .pt(px(20.))
                .pb(px(40.))
                .child(grid.measure(column, cx, |shell| &mut shell.gallery.grid)),
        )
    }

    fn lightbox(
        &self,
        image: &FavoriteImage,
        key: &PageLocation,
        palette: ThemePalette,
        window: &Window,
        cx: &Context<Self>,
    ) -> Div {
        let target = image.clone();
        let overlay = div()
            .absolute()
            .inset_0()
            .occlude()
            .bg(palette.paper)
            .flex()
            .justify_center()
            .items_center()
            .context_menu(cx, move |_, position| plate_menu(&target, position))
            .child(
                div()
                    .absolute()
                    .inset_0()
                    .id("close-backdrop")
                    .on_click(cx.listener(|shell, _, _, cx| shell.preview(None, cx))),
            );
        let content = match self.media.get(key) {
            Some(Ok(page)) => {
                let sidebar = if self.config.sidebar_collapsed {
                    48.
                } else {
                    self.sidebar_drag
                        .as_ref()
                        .map_or(self.config.sidebar_width_px, crate::ui::SidebarDrag::width)
                };
                let viewport = window.viewport_size().map(f32::from);
                let area = size(
                    (viewport.width - sidebar - 72.).max(1.),
                    (viewport.height - 36. - 72.).max(1.),
                );
                let fit = fitted(area, page.width as f32 / page.height as f32, 1.);
                let target = image.clone();
                page.paint(
                    div()
                        .occlude()
                        .context_menu(cx, move |_, position| plate_menu(&target, position))
                        .flex_none()
                        .w(px(fit.width))
                        .h(px(fit.height)),
                    px(fit.height),
                )
            }
            Some(Err(error)) => div()
                .text_color(palette.muted)
                .child(format!("无法打开图片。{error}")),
            None => div().text_color(palette.muted).child("正在加载…"),
        };
        div().size_full().child(
            overlay.child(content).child(
                button(
                    "close-lightbox",
                    "关闭预览",
                    palette,
                    true,
                    cx.listener(|shell, _, _, cx| {
                        shell.preview(None, cx);
                    }),
                )
                .absolute()
                .top(px(8.))
                .right(px(12.))
                .size(px(28.))
                .justify_center()
                .child(icon("M6 6l12 12M6 18L18 6", palette.muted, 15.)),
            ),
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use koma_core::{ChapterId, ComicId, SourceId};

    #[test]
    fn jump_requires_a_complete_source_and_preserves_page_zero() {
        let page = PageId {
            comic_id: ComicId {
                source_id: SourceId::local(),
                raw_id: "book".into(),
            },
            chapter_id: ChapterId("part".into()),
            index: 0,
        };
        let mut image = FavoriteImage {
            id: FavoriteImageId("hash".into()),
            local_file_path: "plate.png".into(),
            source_comic_id: Some(page.comic_id.clone()),
            source_chapter_id: Some(page.chapter_id.clone()),
            source_comic_title: None,
            source_page_index: Some(0),
            width: 500,
            height: 800,
            added_at_unix: 0,
        };
        assert_eq!(source_page(&image), Some(page));
        image.source_page_index = None;
        assert_eq!(source_page(&image), None);
        image.source_page_index = Some(5);
        image.source_chapter_id = None;
        assert_eq!(source_page(&image), None);
    }
}
