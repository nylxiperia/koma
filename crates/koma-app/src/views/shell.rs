use std::collections::HashMap;

use gpui::{
    Entity, FocusHandle, KeyDownEvent, ScrollHandle, SharedString, Task, UniformListScrollHandle,
    Window, div, prelude::*, px, rems,
};
use koma_core::{
    AppConfig, ChapterId, ComicDetail, ComicId, FavoriteImage, ReadingDirection, ReadingMode,
    ReadingProgress,
};
use koma_storage::{AppPaths, ConfigStore};

use super::{
    detail::OpenTarget, explore::Explore, favorites::Gallery, input::Input, library::Library,
    pages, persistence::Persistence, reader::ReaderView,
};
use crate::{
    downloads::DownloadManager,
    media::MediaWindow,
    router::{NavigationHistory, Route, route_for_tab, tab_for_route},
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
    refresh_spin_gen: u64,
    refresh_spinning: bool,
    pub(super) library: Library,
    pub(super) sources: Option<SourceManager>,
    pub(super) downloads: Option<DownloadManager>,
    pub(super) explore: Explore,
    pub(super) downloads_scroll: ScrollHandle,
    pub(super) detail_scroll: ScrollHandle,
    pub(crate) toast: ui::Toast,
    pub(super) focus_dialog: bool,
    pub(super) dialog_gen: u64,
    pub(super) dialog_epoch: Option<i64>,
    pub(super) dialog_buttons: Vec<FocusHandle>,
    pub(super) dialog: Option<super::dialogs::Dialog>,
    pub(super) dropdown: super::dropdown::Dropdown,
    pub(super) images_dir: std::path::PathBuf,
    pub(super) chapter_group: usize,
    pub(super) chapter_scroll: UniformListScrollHandle,
    pub(super) chapter_top: usize,
    pub(super) highlighted_chapter: Option<ChapterId>,
    pub(super) chapter_input: Entity<Input>,
    pub(super) page_input: Entity<Input>,
    pub(super) zoom_input: Entity<Input>,
    pub(super) detail: Option<ComicDetail>,
    pub(super) detail_cache: super::detail::DetailCache,
    pub(super) reader: Option<ReaderView>,
    pub(super) mode_menu: super::mode_picker::ModeMenu,
    pub(super) mode_focus: FocusHandle,
    pub(super) mode_bounds: std::rc::Rc<std::cell::Cell<gpui::Bounds<gpui::Pixels>>>,
    mode_listeners: Option<[gpui::Subscription; 2]>,
    pub(super) opening: Option<Task<()>>,
    pub(super) opening_comic: Option<ComicId>,
    pub(super) opening_gen: u64,
    pub(super) waiting_for_source: Option<(ComicId, OpenTarget)>,
    pub(crate) media: MediaWindow,
    pub(super) installed_fonts: Vec<String>,
    ui_family_shared: Option<SharedString>,
    pub(super) settings: pages::SettingsState,
    pub(super) history_grid: super::grid::Grid,
    pub(super) comic_reading_directions: HashMap<ComicId, ReadingDirection>,
    pub(super) comic_reading_modes: HashMap<ComicId, ReadingMode>,
    pub(super) reading_progress: HashMap<ComicId, ReadingProgress>,
    pub(super) favorite_images: Vec<FavoriteImage>,
    pub(super) gallery: Gallery,
    pub(super) persistence: Persistence,
    pending_save: Option<Task<()>>,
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
            media: MediaWindow::new(config.decode_cache_mib, None, None),
            sources: None,
            downloads: None,
            explore: Explore::default(),
            downloads_scroll: ScrollHandle::new(),
            detail_scroll: ScrollHandle::new(),
            toast: ui::Toast::default(),
            focus_dialog: false,
            dialog_gen: 0,
            dialog_epoch: None,
            dialog_buttons: Vec::new(),
            dialog: None,
            dropdown: super::dropdown::Dropdown::default(),
            images_dir: paths.favorite_images_dir(),
            chapter_group: 0,
            chapter_scroll: UniformListScrollHandle::new(),
            chapter_top: 0,
            highlighted_chapter: None,
            chapter_input: Input::new(String::new(), cx),
            page_input: Input::new(String::new(), cx),
            zoom_input: Input::new(String::new(), cx),
            refresh_spin_gen: 0,
            refresh_spinning: false,
            library: Library::default(),
            detail: None,
            detail_cache: super::detail::DetailCache::default(),
            reader: None,
            mode_menu: super::mode_picker::ModeMenu::Closed,
            mode_focus: cx.focus_handle(),
            mode_bounds: std::rc::Rc::default(),
            mode_listeners: None,
            opening: None,
            opening_comic: None,
            opening_gen: 0,
            waiting_for_source: None,
            ui_family_shared: config.font.ui_family.clone().map(SharedString::from),
            history: NavigationHistory::starting_at(route_for_tab(config.last_tab)),
            config,
            store,
            context_menu: ui::ContextMenu::default(),
            sidebar_drag: None,
            focus_handle: cx.focus_handle(),
            settings: pages::SettingsState::new(cx, &installed_fonts),
            installed_fonts,
            history_grid: super::grid::Grid::default(),
            comic_reading_directions: HashMap::new(),
            comic_reading_modes: HashMap::new(),
            reading_progress: HashMap::new(),
            favorite_images: Vec::new(),
            gallery: Gallery::default(),
            persistence: Persistence::default(),
            pending_save: None,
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

    pub fn take_pending_saves(&mut self, cx: &mut Context<Self>) -> Task<()> {
        if let Some(manager) = &self.downloads {
            manager.pause_all();
        }
        let shell = cx.entity();
        cx.spawn(async move |_, cx| {
            // A mutation may enqueue another mutation or change the active source.
            // Keep the previous save tails in place until those callbacks finish.
            while let Some(mutation) = shell.update(cx, |s, _| s.explore.mutation.take()) {
                mutation.await;
            }
            shell.update(cx, Self::flush_progress);
            loop {
                let next = shell.update(cx, |s, _| {
                    s.persistence
                        .pending
                        .take()
                        .or_else(|| s.pending_save.take())
                });
                let Some(save) = next else { break };
                save.await;
            }
        })
    }

    pub fn change_config(&mut self, cx: &mut Context<Self>, change: impl FnOnce(&mut AppConfig)) {
        change(&mut self.config);
        self.ui_family_shared = self.config.font.ui_family.clone().map(SharedString::from);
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
                if let Some(message) = message {
                    shell.toast.show(message, cx);
                }
            }) {
                eprintln!("Could not update save status: {error}");
            }
        }));
    }

    pub(super) fn refresh_generation(&self) -> Option<u64> {
        let supported = match self.history.current() {
            Route::Library | Route::ComicDetail(_) => true,
            Route::Explore => self.explore.can_refresh(),
            Route::Settings => {
                self.settings.sources.is_catalog() && self.active_remote_catalog().is_some()
            }
            _ => false,
        };
        supported.then_some(if self.refresh_spinning {
            self.refresh_spin_gen
        } else {
            0
        })
    }

    fn start_refresh(&mut self) -> bool {
        if self.refresh_generation().is_none() {
            return false;
        }
        self.refresh_spin_gen += 1;
        self.refresh_spinning = true;
        true
    }

    pub(crate) fn refresh_current(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if !self.start_refresh() {
            return;
        }
        match self.history.current() {
            Route::Library => self.refresh(cx),
            Route::Explore => self.refresh_explore(window, cx),
            Route::ComicDetail(_) => self.refresh_detail(cx),
            Route::Settings => self.show_catalog(cx),
            _ => {}
        }
    }

    /// Smoke frames must not overwrite the user's last sidebar tab.
    pub fn preview_route(&mut self, route: Route, cx: &mut Context<Self>) {
        self.history.navigate(route);
        self.load_route(cx);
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

    fn close_menus(&mut self) {
        self.context_menu.dismiss();
        self.dropdown.open = None;
        self.mode_menu.dismiss();
    }

    pub(super) fn close_popovers(&mut self) {
        self.close_menus();
        self.settings.close_picker();
    }

    pub(crate) fn dismiss_lists(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.close_menus();
        if self.settings.picker_open() {
            self.settings.dismiss_picker(window, cx);
        } else {
            window.focus(&self.focus_handle, cx);
        }
        cx.stop_propagation();
        cx.notify();
    }

    // GPUI preserves insertion order within a deferred priority. Place the
    // shield at the window root before any triggers, outside all scroll masks.
    fn list_backdrop(priority: usize, cx: &Context<Self>) -> impl IntoElement + use<> {
        gpui::deferred(
            div()
                .absolute()
                .inset_0()
                .size_full()
                .occlude()
                .on_any_mouse_down(
                    cx.listener(|shell, _, window, cx| shell.dismiss_lists(window, cx)),
                )
                .on_scroll(cx.listener(|shell, _, window, cx| shell.dismiss_lists(window, cx))),
        )
        .with_priority(priority)
    }

    pub(super) fn dismiss_overlays(&mut self) {
        self.refresh_spinning = false;
        self.close_popovers();
        self.library.managing = false;
        self.settings.clear_tab_section();
        self.dialog_gen += 1;
        self.dialog = None;
        self.settings.sources.reset();
        self.gallery.lightbox = None;
        self.sidebar_drag = None;
        self.detail_scroll.set_offset(gpui::Point::default());
    }

    pub(super) fn activate(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.dismiss_overlays();
        self.remember_sidebar_tab(cx);
        window.focus(&self.focus_handle, cx);
        self.load_route(cx);
    }

    fn remember_sidebar_tab(&mut self, cx: &mut Context<Self>) {
        let tab = tab_for_route(self.history.active_sidebar_route());
        if self.config.last_tab != tab {
            self.change_config(cx, |cfg| cfg.last_tab = tab);
        }
    }

    pub(super) fn set_detail(&mut self, detail: Option<ComicDetail>) {
        self.detail = detail;
        self.detail_cache.invalidate();
    }

    pub(super) fn load_route(&mut self, cx: &mut Context<Self>) {
        self.cancel_open();
        self.flush_progress(cx);
        self.reader = None;
        if let Route::Reader {
            comic_id,
            chapter_id,
        } = self.history.current()
            && self
                .detail
                .as_ref()
                .is_none_or(|d| &d.summary.id != comic_id)
            && self
                .downloads
                .as_ref()
                .and_then(|m| m.task(comic_id, chapter_id))
                .is_some_and(|t| t.status == koma_core::DownloadStatus::Completed)
        {
            let detail = self.downloaded_detail(comic_id);
            self.set_detail(detail);
            self.chapter_group = 0;
        }
        match self.history.current() {
            Route::ComicDetail(id) | Route::Reader { comic_id: id, .. }
                if self.detail.as_ref().is_none_or(|d| &d.summary.id != id) =>
            {
                let id = id.clone();
                self.set_detail(None);
                self.load_detail(id, OpenTarget::History, cx);
            }
            Route::Reader {
                comic_id,
                chapter_id,
            } => self.load_pages(comic_id.clone(), chapter_id.clone(), None, cx),
            Route::ComicDetail(_) => self.restore_chapter_scroll(cx),
            Route::Explore => {
                self.set_detail(None);
                self.start_exploring(cx);
            }
            Route::Favorites => {
                self.set_detail(None);
                self.start_favorites(cx);
            }
            Route::Settings => {
                self.set_detail(None);
                self.refresh_cache_stats(cx);
            }
            _ => self.set_detail(None),
        }
        cx.notify();
    }
}

impl Render for AppShell {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        self.mode_listeners.get_or_insert_with(|| {
            [
                cx.on_focus_out(&self.mode_focus, window, |shell, _, _, cx| {
                    if shell.mode_menu.dismiss() {
                        cx.notify();
                    }
                }),
                cx.observe_window_activation(window, |shell, window, cx| {
                    if !window.is_window_active() && shell.mode_menu.dismiss() {
                        cx.notify();
                    }
                }),
            ]
        });
        if std::mem::take(&mut self.focus_dialog) {
            self.cycle_dialog_focus(false, window, cx);
        }
        if let Some(message) = self.persistence.notice.take() {
            self.toast.show(message, cx);
        }
        let palette = ThemePalette::resolve(self.config.theme_style, self.config.theme);
        window.set_rem_size(px(self.config.font.base_size_px));
        let reading = matches!(self.history.current(), Route::Reader { .. });
        if !reading {
            self.media.reader_thumbnails(None, &[], window, cx);
        }
        let collapsed = self.config.sidebar_collapsed;
        let width = self
            .sidebar_drag
            .as_ref()
            .map_or(self.config.sidebar_width_px, ui::SidebarDrag::width);
        if self.refresh_generation().is_none() {
            self.refresh_spinning = false;
        }
        let content = match self.history.current() {
            Route::History => self.history_view(palette, window, cx).into_any_element(),
            Route::Favorites => self.favorites_view(palette, window, cx).into_any_element(),
            Route::Explore => self.explore_view(palette, window, cx).into_any_element(),
            Route::Library => self.library_view(palette, window, cx).into_any_element(),
            Route::ComicDetail(_) => self.detail_view(palette, window, cx).into_any_element(),
            Route::Reader { .. } => self.reader_view(palette, window, cx).into_any_element(),
            Route::Downloads => {
                self.media.thumbnails(&[], window, cx);
                self.downloads_view(palette, cx).into_any_element()
            }
            Route::Settings => {
                self.media.thumbnails(&[], window, cx);
                pages::page(self, palette, window, cx).into_any_element()
            }
        };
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
                    Route::Library | Route::Favorites | Route::History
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
            );

        div()
            .track_focus(&self.focus_handle)
            .size_full()
            .flex()
            .flex_col()
            .bg(palette.paper)
            .text_color(palette.ink)
            .text_size(rems(TEXT_BODY))
            .when_some(self.ui_family_shared.clone(), Styled::font_family)
            .capture_key_down(cx.listener(|shell, event: &KeyDownEvent, window, cx| {
                if shell.dialog.is_some() {
                    if event.keystroke.key == "escape" {
                        shell.dismiss_dialog(window, cx);
                        cx.stop_propagation();
                    } else if event.keystroke.key == "tab" {
                        shell.cycle_dialog_focus(event.keystroke.modifiers.shift, window, cx);
                        window.prevent_default();
                        cx.stop_propagation();
                    }
                    return;
                }
                if event.keystroke.key == "escape"
                    && (shell.context_menu.is_open()
                        || shell.dropdown.open.is_some()
                        || shell.mode_menu != super::mode_picker::ModeMenu::Closed)
                {
                    shell.dismiss_lists(window, cx);
                    return;
                }
                if shell.page_input.read(cx).is_focused(window) {
                    return;
                }
                if shell.context_menu.is_open()
                    || shell.settings.picker_open()
                    || shell.mode_menu != super::mode_picker::ModeMenu::Closed
                {
                    return;
                }
                if matches!(shell.history.current(), Route::Explore)
                    && event.keystroke.key == "escape"
                {
                    shell.escape_explore(window, cx);
                } else if matches!(shell.history.current(), Route::Settings)
                    && event.keystroke.key == "escape"
                {
                    shell.escape_sources(window, cx);
                } else if event.keystroke.key == "escape" && shell.library.managing {
                    shell.library.managing = false;
                    cx.stop_propagation();
                    cx.notify();
                } else if shell.gallery.lightbox.is_some() {
                    shell.gallery_key(event, cx);
                } else if matches!(shell.history.current(), Route::Reader { .. }) {
                    shell.reader_key(event, window, cx);
                }
            }))
            .on_key_down(cx.listener(|shell, event: &KeyDownEvent, window, cx| {
                if shell.dialog.is_some() {
                    return;
                }
                if let Some(chosen) = shell.settings.handle_key(&event.keystroke, window, cx) {
                    let family = chosen.into_option();
                    shell.change_config(cx, |config| config.font.ui_family = family);
                }
            }))
            .when(
                self.dropdown.open.is_some()
                    || self.mode_menu != super::mode_picker::ModeMenu::Closed
                    || self.settings.picker_open(),
                |el| el.child(Self::list_backdrop(1, cx)),
            )
            .child(ui::topbar(
                &self.history,
                self.refresh_generation(),
                reading.then(|| self.reader_hud(palette, Some(window), cx)),
                &self.config,
                palette,
                window,
                cx,
            ))
            .child(
                div()
                    .flex()
                    .flex_1()
                    .min_h_0()
                    .when(!reading, |el| {
                        el.child(ui::sidebar(
                            self.history.active_sidebar_route(),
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
                el.child(Self::list_backdrop(2, cx))
                    .child(self.context_menu.overlay(palette, cx))
            })
            .when(self.settings.sources.is_dragging(), |el| {
                el.children(self.source_drag_overlay(palette, cx))
            })
            .children(self.dialog_view(palette, window, cx))
            .children(self.toast.render(palette, cx))
    }
}

#[cfg(test)]
mod tests;
