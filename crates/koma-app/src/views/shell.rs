use std::collections::{HashMap, HashSet};

use gpui::{FocusHandle, KeyDownEvent, Task, Window, div, prelude::*, px, rems};
use koma_core::{AppConfig, ComicDetail, ComicId, FavoriteComic, FavoriteImage, ReadingProgress};
use koma_storage::{AppPaths, ConfigStore};

use super::{
    detail::OpenTarget, explore::Explore, favorites::Gallery, library::Library, pages,
    persistence::Persistence, reader::ReaderView,
};
use crate::{
    media::MediaWindow,
    router::{NavigationHistory, Route},
    sources::SourceManager,
    theme::{TEXT_BODY, TEXT_CONTROL, ThemePalette},
    ui,
};

pub struct AppShell {
    pub(super) config: AppConfig,
    pub(super) store: ConfigStore,
    pub(super) history: NavigationHistory,
    pub(crate) context_menu: ui::ContextMenu,
    pub(crate) sidebar_drag: Option<ui::SidebarDrag>,
    focus_handle: FocusHandle,
    pub(super) library: Library,
    pub(super) sources: Option<SourceManager>,
    pub(super) explore: Explore,
    pub(super) chapter_group: usize,
    pub(super) favorite_comics: Vec<FavoriteComic>,
    pub(super) detail: Option<ComicDetail>,
    pub(super) reader: Option<ReaderView>,
    pub(super) opening: Option<Task<()>>,
    pub(super) waiting_for_source: Option<(ComicId, OpenTarget)>,
    pub(super) open_error: Option<String>,
    pub(crate) media: MediaWindow,
    pub(super) installed_fonts: Vec<String>,
    pub(super) settings: pages::SettingsState,
    pub(super) favorite_comic_ids: HashSet<ComicId>,
    pub(super) reading_progress: HashMap<ComicId, ReadingProgress>,
    pub(super) favorite_images: Vec<FavoriteImage>,
    pub(super) gallery: Gallery,
    pub(super) persistence: Persistence,
    pending_save: Option<Task<()>>,
    save_error: Option<String>,
}

impl AppShell {
    pub fn new(
        config: AppConfig,
        store: ConfigStore,
        paths: &AppPaths,
        cx: &mut Context<Self>,
    ) -> Self {
        let installed_fonts = cx.text_system().all_font_names();
        let mut shell = Self {
            media: MediaWindow::new(config.decode_cache_mib, None),
            sources: None,
            explore: Explore::default(),
            chapter_group: 0,
            favorite_comics: Vec::new(),
            library: Library::default(),
            detail: None,
            reader: None,
            opening: None,
            waiting_for_source: None,
            open_error: None,
            config,
            store,
            history: NavigationHistory::default(),
            context_menu: ui::ContextMenu::default(),
            sidebar_drag: None,
            focus_handle: cx.focus_handle(),
            settings: pages::SettingsState::new(cx, &installed_fonts),
            installed_fonts,
            favorite_comic_ids: HashSet::new(),
            reading_progress: HashMap::new(),
            favorite_images: Vec::new(),
            gallery: Gallery::default(),
            persistence: Persistence::default(),
            pending_save: None,
            save_error: None,
        };
        shell.start_database(paths, cx);
        if !shell.config.library_roots.is_empty() {
            shell.refresh(cx);
        }
        shell
    }

    pub fn focus_handle(&self) -> FocusHandle {
        self.focus_handle.clone()
    }

    pub fn take_pending_saves(&mut self, cx: &mut Context<Self>) -> [Option<Task<()>>; 3] {
        self.flush_progress(cx);
        [
            self.pending_save.take(),
            self.persistence.pending.take(),
            self.explore.mutation.take(),
        ]
    }

    pub fn change_config(&mut self, cx: &mut Context<Self>, change: impl FnOnce(&mut AppConfig)) {
        change(&mut self.config);
        if let Some(reader) = &mut self.reader {
            reader.set_mode(self.config.default_reading_mode);
            self.schedule_progress(cx);
        }
        cx.notify();

        // ConfigStore uses one temporary file. Serialize writes off the UI thread
        // so a slow earlier save can never replace a more recent selection.
        let previous = self.pending_save.take();
        let config = self.config.clone();
        let store = self.store.clone();
        self.pending_save = Some(cx.spawn(async move |shell, cx| {
            if let Some(previous) = previous {
                previous.await;
            }
            let result = cx
                .background_spawn(async move { store.save(&config) })
                .await;
            let message = result.err().map(|error| {
                eprintln!("Failed to save settings: {error}");
                format!("设置未保存，下次更改时将重试。{error}")
            });
            if let Err(error) = shell.update(cx, |shell, cx| {
                if shell.save_error != message {
                    shell.save_error = message;
                    cx.notify();
                }
            }) {
                eprintln!("Could not update save status: {error}");
            }
        }));
    }

    pub fn navigate(&mut self, route: Route, window: &mut Window, cx: &mut Context<Self>) {
        self.history.navigate(route);
        self.activate(window, cx);
    }

    pub fn back(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.history.back();
        self.activate(window, cx);
    }

    pub fn forward(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.history.forward();
        self.activate(window, cx);
    }

    pub(super) fn dismiss_overlays(&mut self) {
        self.context_menu.dismiss();
        self.library.managing = false;
        self.settings.close_picker();
        self.explore.close_panel();
        self.gallery.lightbox = None;
        self.sidebar_drag = None;
    }

    fn activate(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.dismiss_overlays();
        window.focus(&self.focus_handle, cx);
        self.opening = None;
        self.waiting_for_source = None;
        self.open_error = None;
        self.flush_progress(cx);
        self.reader = None;
        match self.history.current() {
            Route::ComicDetail(id) | Route::Reader { comic_id: id, .. }
                if self.detail.as_ref().is_none_or(|d| &d.summary.id != id) =>
            {
                self.detail = None;
                self.load_detail(id.clone(), OpenTarget::History, cx);
            }
            Route::Reader {
                comic_id,
                chapter_id,
            } => self.load_pages(comic_id.clone(), chapter_id.clone(), None, cx),
            Route::ComicDetail(_) => {}
            Route::Explore => {
                self.detail = None;
                self.start_exploring(cx);
            }
            _ => self.detail = None,
        }
        cx.notify();
    }
}

impl Render for AppShell {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let palette = ThemePalette::from(self.config.theme);
        window.set_rem_size(px(self.config.font.base_size_px));
        let reading = matches!(self.history.current(), Route::Reader { .. });
        let collapsed = self.config.sidebar_collapsed;
        let width = self
            .sidebar_drag
            .as_ref()
            .map_or(self.config.sidebar_width_px, ui::SidebarDrag::width);
        let content = match self.history.current() {
            Route::FavoriteImages => self.favorites_view(palette, window, cx).into_any_element(),
            Route::Explore => self.explore_view(palette, window, cx).into_any_element(),
            Route::Library => self.library_view(palette, window, cx).into_any_element(),
            Route::ComicDetail(_) => self.detail_view(palette, window, cx).into_any_element(),
            Route::Reader { .. } => self.reader_view(palette, window, cx).into_any_element(),
            Route::Settings | Route::Downloads => {
                self.media.thumbnails(&[], window, cx);
                pages::page(self, palette, window, cx).into_any_element()
            }
        };
        let show_bar = self.reader.as_ref().is_none_or(ReaderView::hud_visible);
        let main = div()
            .flex()
            .flex_col()
            .flex_1()
            .min_w_0()
            .min_h_0()
            .overflow_hidden()
            .child(content)
            .when(
                matches!(
                    self.history.current(),
                    Route::Library | Route::FavoriteImages
                ),
                |el| {
                    el.when_some(self.open_status(), |el, text| {
                        el.child(
                            div()
                                .absolute()
                                .bottom(px(20.))
                                .left(px(32.))
                                .right(px(32.))
                                .flex()
                                .justify_center()
                                .child(
                                    div()
                                        .rounded(px(12.))
                                        .bg(palette.popover_bg)
                                        .text_color(palette.muted)
                                        .text_size(rems(TEXT_CONTROL))
                                        .px(px(14.))
                                        .py(px(6.))
                                        .child(text),
                                ),
                        )
                    })
                },
            )
            .when_some(
                self.persistence
                    .error
                    .clone()
                    .or_else(|| self.save_error.clone()),
                |el, message| {
                    el.child(
                        div()
                            .id("save-error")
                            .occlude()
                            .text_size(rems(TEXT_CONTROL))
                            .on_click(cx.listener(|shell, _, _, cx| {
                                if shell.persistence.error.take().is_none() {
                                    shell.save_error = None;
                                }
                                cx.notify();
                            }))
                            .absolute()
                            .bottom_0()
                            .w_full()
                            .max_h(px(112.))
                            .overflow_y_scroll()
                            .px(px(28.))
                            .py(px(10.))
                            .bg(palette.surface)
                            .child(message),
                    )
                },
            );

        div()
            .track_focus(&self.focus_handle)
            .size_full()
            .flex()
            .flex_col()
            .bg(palette.paper)
            .text_color(palette.ink)
            .text_size(rems(TEXT_BODY))
            .when_some(self.config.font.ui_family.clone(), Styled::font_family)
            .capture_key_down(cx.listener(|shell, event: &KeyDownEvent, window, cx| {
                if shell.context_menu.is_open() {
                    if event.keystroke.key == "escape" {
                        shell.context_menu.dismiss();
                        cx.stop_propagation();
                        cx.notify();
                    }
                } else if matches!(shell.history.current(), Route::Explore)
                    && event.keystroke.key == "escape"
                {
                    shell.escape_explore(window, cx);
                } else if event.keystroke.key == "escape" && shell.library.managing {
                    shell.library.managing = false;
                    cx.stop_propagation();
                    cx.notify();
                } else if matches!(shell.history.current(), Route::Library)
                    && event.keystroke.modifiers.control
                    && event.keystroke.key.eq_ignore_ascii_case("o")
                {
                    shell.choose_paths(!event.keystroke.modifiers.shift, cx);
                    cx.stop_propagation();
                } else if shell.gallery.lightbox.is_some() {
                    shell.gallery_key(event, cx);
                } else if matches!(shell.history.current(), Route::Reader { .. }) {
                    shell.reader_key(event, window, cx);
                }
            }))
            .on_key_down(cx.listener(|shell, event: &KeyDownEvent, window, cx| {
                if let Some(chosen) = shell.settings.handle_key(&event.keystroke, window, cx) {
                    let family = chosen.into_option();
                    shell.change_config(cx, |config| config.font.ui_family = family);
                }
            }))
            .when(show_bar, |el| {
                el.child(ui::topbar(
                    &self.history,
                    reading.then(|| self.reader_hud(palette, cx)),
                    &self.config,
                    palette,
                    window,
                    cx,
                ))
            })
            .child(
                div()
                    .flex()
                    .flex_1()
                    .min_h_0()
                    .when(!reading, |el| {
                        el.child(ui::sidebar(
                            self.history.current(),
                            collapsed,
                            width,
                            palette,
                            cx,
                        ))
                    })
                    .child(main)
                    .when(!reading && !collapsed, |el| {
                        el.child(ui::divider(width, self.sidebar_drag.is_some(), palette, cx))
                    }),
            )
            .when(self.context_menu.is_open(), |el| {
                el.child(self.context_menu.overlay(palette, cx))
            })
    }
}
