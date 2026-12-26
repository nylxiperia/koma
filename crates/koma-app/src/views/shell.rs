use std::collections::HashMap;

use gpui::{
    Entity, FocusHandle, KeyDownEvent, ScrollHandle, Task, UniformListScrollHandle, Window, div,
    prelude::*, px, rems,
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
            reader: None,
            mode_menu: super::mode_picker::ModeMenu::Closed,
            mode_focus: cx.focus_handle(),
            mode_bounds: std::rc::Rc::default(),
            mode_listeners: None,
            opening: None,
            opening_comic: None,
            opening_gen: 0,
            waiting_for_source: None,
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

    pub(crate) fn dismiss_lists(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.context_menu.dismiss();
        self.dropdown.open = None;
        self.mode_menu.dismiss();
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
        self.context_menu.dismiss();
        self.mode_menu.dismiss();
        self.library.managing = false;
        self.settings.close_picker();
        self.settings.clear_tab_section();
        self.dropdown.open = None;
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
            self.detail = self.downloaded_detail(comic_id);
            self.chapter_group = 0;
        }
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
            Route::ComicDetail(_) => self.restore_chapter_scroll(cx),
            Route::Explore => {
                self.detail = None;
                self.start_exploring(cx);
            }
            Route::Favorites => {
                self.detail = None;
                self.start_favorites(cx);
            }
            Route::Settings => {
                self.detail = None;
                self.refresh_cache_stats(cx);
            }
            _ => self.detail = None,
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
            .when_some(self.config.font.ui_family.clone(), Styled::font_family)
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
mod tests {
    use super::*;
    use koma_core::{ChapterId, DownloadStatus, DownloadTask, PageLocation, PageRef, SourceId};
    use koma_storage::{LibraryDb, downloads::DownloadStore};

    #[cfg(debug_assertions)]
    #[gpui::test]
    fn list_backdrops_absorb_outside_clicks(cx: &mut gpui::TestAppContext) {
        use crate::views::{dropdown::DropdownKind, mode_picker::ModeMenu};
        use gpui::{Modifiers, MouseButton, point};
        let Ok(root) = tempfile::tempdir() else {
            panic!("temp directory")
        };
        let paths = AppPaths::under_root(root.path());
        let (shell, cx) = cx.add_window_view(|window, cx| {
            let config = AppConfig {
                last_tab: koma_core::SidebarTab::Settings,
                ..AppConfig::default()
            };
            let mut shell =
                AppShell::new(config, ConfigStore::new(paths.config_file()), &paths, cx);
            shell.persistence.pending = None;
            window.focus(&shell.focus_handle(), cx);
            shell
        });
        let sidebar = point(px(24.), px(18.));
        let modifiers = Modifiers::none();
        for button in [MouseButton::Left, MouseButton::Middle, MouseButton::Right] {
            shell.update(cx, |s, cx| {
                s.dropdown.open = Some(DropdownKind::Style);
                cx.notify();
            });
            cx.run_until_parked();
            assert!(cx.debug_bounds("source-popover").is_some());
            cx.simulate_mouse_down(sidebar, button, modifiers);
            cx.simulate_mouse_up(sidebar, button, modifiers);
            shell.read_with(cx, |s, _| {
                assert!(s.dropdown.open.is_none());
                assert!(!s.config.sidebar_collapsed);
            });
        }
        let wheel = |position| gpui::ScrollEvent {
            position,
            delta: gpui::ScrollDelta::Lines(point(0., -1.)),
            ..gpui::ScrollEvent::default()
        };
        let Some(mode) = cx.debug_bounds("reading-mode") else {
            panic!("reading mode")
        };
        cx.simulate_click(mode.center(), modifiers);
        let Some(main) = cx.debug_bounds("reading-mode-menu") else {
            panic!("main panel")
        };
        cx.simulate_event(wheel(main.center()));
        assert!(shell.read_with(cx, |s, _| s.mode_menu == ModeMenu::Closed));
        cx.simulate_click(mode.center(), modifiers);
        cx.simulate_click(main.origin + point(px(28.), px(45.)), modifiers);
        assert!(cx.debug_bounds("continuous-menu").is_some());
        cx.simulate_click(sidebar, modifiers);
        shell.read_with(cx, |s, _| {
            assert!(s.mode_menu == ModeMenu::Closed);
            assert!(!s.config.sidebar_collapsed);
        });
        cx.simulate_click(mode.center(), modifiers);
        cx.simulate_click(main.origin + point(px(28.), px(45.)), modifiers);
        let Some(side) = cx.debug_bounds("continuous-menu") else {
            panic!("submenu")
        };
        cx.simulate_click(side.origin + point(px(24.), px(18.)), modifiers);
        shell.read_with(cx, |s, _| {
            assert!(s.mode_menu == ModeMenu::Closed);
            assert_eq!(
                s.config.default_reading_mode,
                ReadingMode::HorizontalContinuous
            );
        });
        let Some(font) = cx.debug_bounds("font-trigger") else {
            panic!("font trigger")
        };
        cx.simulate_click(font.center(), modifiers);
        let Some(panel) = cx.debug_bounds("font-picker") else {
            panic!("font panel")
        };
        cx.simulate_click(panel.origin + point(px(20.), px(18.)), modifiers);
        assert!(shell.read_with(cx, |s, _| s.settings.picker_open()));
        cx.simulate_click(sidebar, modifiers);
        shell.read_with(cx, |s, _| {
            assert!(!s.settings.picker_open());
            assert!(!s.config.sidebar_collapsed);
        });
        shell.update(cx, |s, cx| {
            s.dropdown.open = Some(DropdownKind::Style);
            s.context_menu = ui::ContextMenu::new(point(px(600.), px(300.)))
                .item("test", |_, _, _| panic!("unexpected action"));
            cx.notify();
        });
        cx.run_until_parked();
        let Some(menu) = cx.debug_bounds("source-popover") else {
            panic!("dropdown")
        };
        cx.simulate_click(menu.origin + point(px(12.), px(45.)), modifiers);
        shell.read_with(cx, |s, _| {
            assert!(!s.context_menu.is_open() && s.dropdown.open.is_none());
            assert_eq!(s.config.theme_style, koma_core::ThemeStyle::Monochrome);
        });
        // Exercise the real stacked catalog menu and its destructive confirmation.
        shell.update(cx, |s, cx| {
            s.config.custom_catalogs.push(koma_core::CatalogSource {
                id: "test".into(),
                name: "Test".into(),
                url: "https://demo/index.json".into(),
            });
            s.show_catalog(cx);
            s.dropdown.open = Some(DropdownKind::Catalog);
            cx.notify();
        });
        cx.run_until_parked();
        let Some(catalog) = cx.debug_bounds("source-popover") else {
            panic!("catalog")
        };
        let row = catalog.origin + point(px(24.), px(18.));
        cx.simulate_mouse_down(row, MouseButton::Right, modifiers);
        cx.simulate_mouse_up(row, MouseButton::Right, modifiers);
        let Some(context) = cx.debug_bounds("context-menu") else {
            panic!("context")
        };
        cx.simulate_event(wheel(context.center()));
        assert!(shell.read_with(cx, |s, _| !s.context_menu.is_open()));
        shell.update(cx, |s, cx| {
            s.dropdown.open = Some(DropdownKind::Catalog);
            cx.notify();
        });
        cx.run_until_parked();
        cx.simulate_mouse_down(row, MouseButton::Right, modifiers);
        cx.simulate_mouse_up(row, MouseButton::Right, modifiers);
        cx.simulate_click(context.center(), modifiers);
        shell.read_with(cx, |s, _| {
            assert!(matches!(
                s.dialog,
                Some(crate::views::dialogs::Dialog::DeleteCatalog { .. })
            ));
            assert!(!s.context_menu.is_open() && s.dropdown.open.is_none());
        });
        cx.simulate_keystrokes("escape");
        for scroll in [true, false] {
            shell.update(cx, |s, cx| {
                s.dropdown.open = Some(DropdownKind::Catalog);
                cx.notify();
            });
            cx.run_until_parked();
            if scroll {
                cx.simulate_event(gpui::ScrollEvent {
                    position: sidebar,
                    delta: gpui::ScrollDelta::Lines(point(0., -1.)),
                    ..gpui::ScrollEvent::default()
                });
            } else {
                cx.simulate_keystrokes("escape");
            }
            assert!(shell.read_with(cx, |s, _| s.dropdown.open.is_none() && s.dialog.is_none()));
        }
        // A normal click on the exact same control must work after dismissal.
        cx.simulate_click(sidebar, modifiers);
        assert!(shell.read_with(cx, |s, _| s.config.sidebar_collapsed));
    }

    #[test]
    fn restart_restores_only_last_sidebar_tab() -> anyhow::Result<()> {
        use koma_core::SidebarTab;
        let root = tempfile::tempdir()?;
        let paths = AppPaths::under_root(root.path());
        paths.ensure_all()?;
        let script = root.path().join("demo.js");
        std::fs::write(
            &script,
            r#"class Demo extends ComicSource {
            key="demo"
            name="Demo"
            version="1"
            favorites={loadComics:()=>({comics:[{id:"book",title:"Book"}],maxPage:1})}
        }"#,
        )?;
        let db = LibraryDb::open(paths.library_db(), paths.favorite_images_dir())?;
        let manager = SourceManager::new(db, &paths.sources_dir())?;
        manager.change(
            crate::sources::Change::Import(script),
            1,
            &std::collections::HashSet::new(),
        )?;
        drop(manager);
        gpui_platform::headless().run(move |cx| {
            let store = ConfigStore::new(paths.config_file());
            let shell = cx.new(|cx| AppShell::new(AppConfig::default(), store.clone(), &paths, cx));
            cx.spawn(async move |cx| {
                if let Some(start) = shell.update(cx, |s, _| s.persistence.pending.take()) {
                    start.await;
                }
                let id = ComicId {
                    source_id: SourceId("demo".into()),
                    raw_id: "book".into(),
                };
                let save = shell.update(cx, |s, cx| {
                    s.history.navigate(Route::Downloads);
                    s.remember_sidebar_tab(cx);
                    s.history.navigate(Route::Favorites);
                    s.remember_sidebar_tab(cx);
                    s.history.navigate(Route::ComicDetail(id.clone()));
                    s.history.navigate(Route::Reader {
                        comic_id: id.clone(),
                        chapter_id: ChapterId("1".into()),
                    });
                    s.remember_sidebar_tab(cx);
                    s.pending_save.take()
                });
                if let Some(save) = save {
                    save.await;
                }
                shell.update(cx, AppShell::close_services).await;
                drop(shell);
                let Ok(saved) = store.load() else {
                    panic!("missing config")
                };
                assert_eq!(saved.last_tab, SidebarTab::Favorites);
                let restored = cx.update(|cx| cx.new(|cx| AppShell::new(saved, store, &paths, cx)));
                if let Some(start) = restored.update(cx, |s, _| s.persistence.pending.take()) {
                    start.await;
                }
                let start = std::time::Instant::now();
                while !cx.update(|cx| restored.read(cx).gallery.has_remote_favorite(&id)) {
                    assert!(start.elapsed() < std::time::Duration::from_secs(10));
                    cx.background_executor()
                        .timer(std::time::Duration::from_millis(10))
                        .await;
                }
                restored.update(cx, |s, _| {
                    assert_eq!(s.history.current(), &Route::Favorites);
                    assert!(!s.history.can_go_back() && !s.history.can_go_forward());
                    assert!(s.reader.is_none() && s.detail.is_none() && s.downloads.is_some());
                    assert!(!s.settings.sources.is_catalog());
                });
                restored.update(cx, AppShell::close_services).await;
                cx.update(|cx| cx.quit());
            })
            .detach();
        });
        Ok(())
    }

    #[test]
    fn headless_refresh_appears_only_on_supported_routes_and_spins_on_click() -> anyhow::Result<()>
    {
        let root = std::env::temp_dir().join(format!("koma-refresh-{}", std::process::id()));
        let paths = AppPaths::under_root(&root);
        paths.ensure_all()?;
        gpui_platform::headless().run(move |cx| {
            let store = ConfigStore::new(paths.config_file());
            let shell = cx.new(|cx| AppShell::new(AppConfig::default(), store, &paths, cx));
            shell.update(cx, |s, cx| {
                let palette = ThemePalette::from(s.config.theme);
                assert_eq!(s.refresh_generation(), Some(0));
                let _ = ui::refresh_button(0, palette, cx);
                for generation in 1..=2 {
                    assert!(s.start_refresh());
                    assert_eq!(s.refresh_generation(), Some(generation));
                    let _ = ui::refresh_button(generation, palette, cx);
                }
                let comic_id = ComicId {
                    source_id: SourceId::local(),
                    raw_id: "test".into(),
                };
                s.dismiss_overlays();
                s.history.navigate(Route::ComicDetail(comic_id.clone()));
                assert_eq!(s.refresh_generation(), Some(0));
                for route in [
                    Route::Reader {
                        comic_id,
                        chapter_id: ChapterId("1".into()),
                    },
                    Route::Favorites,
                    Route::Downloads,
                    Route::Explore,
                    Route::Settings,
                ] {
                    s.history.navigate(route);
                    assert_eq!(s.refresh_generation(), None);
                    assert!(!s.start_refresh());
                }
                assert_eq!(s.refresh_spin_gen, 2);
                // Without a custom online catalog, the catalog panel shows local imports only.
                s.show_catalog(cx);
                assert_eq!(s.refresh_generation(), None);
                s.config.custom_catalogs.push(koma_core::CatalogSource {
                    id: "custom-1".into(),
                    name: "示例仓库".into(),
                    url: "https://example.invalid/index.json".into(),
                });
                s.config.active_catalog = Some("custom-1".into());
                assert_eq!(s.refresh_generation(), Some(0));
                let _ = s.source_settings_page(palette, None, cx);
                s.settings.sources.reset();
                assert_eq!(s.refresh_generation(), None);
            });
            cx.spawn(async move |cx| {
                if let Some(task) = shell.update(cx, |s, _| s.persistence.pending.take()) {
                    task.await;
                }
                shell.update(cx, AppShell::close_services).await;
                cx.update(|cx| cx.quit());
            })
            .detach();
        });
        std::fs::remove_dir_all(root)?;
        Ok(())
    }

    #[test]
    fn partial_download_preserves_progress_and_opens_explicitly_after_source_init_failure()
    -> anyhow::Result<()> {
        let root = std::env::temp_dir().join(format!("koma-offline-reader-{}", std::process::id()));
        std::fs::create_dir(&root)?;
        let paths = AppPaths::under_root(&root);
        let db = LibraryDb::open(paths.library_db(), paths.favorite_images_dir())?;
        std::fs::write(paths.sources_dir(), b"not a directory")?;
        let files = DownloadStore::open(&paths.downloads_dir())?;
        let comic_id = ComicId {
            source_id: SourceId("missing".into()),
            raw_id: "book".into(),
        };
        let chapter_id = ChapterId("ep".into());
        let mut task = DownloadTask {
            local_dir: files
                .chapter_dir(&comic_id, &chapter_id)
                .to_string_lossy()
                .into_owned(),
            comic_id: comic_id.clone(),
            chapter_id: chapter_id.clone(),
            comic_title: "Book".into(),
            chapter_title: "First chapter".into(),
            total_pages: 1,
            completed_pages: 0,
            status: DownloadStatus::Downloading,
            error: None,
            updated_at_unix: 1,
        };
        let mut manifest = files.prepare(
            &mut task,
            &[PageRef {
                index: 0,
                location: PageLocation::RemoteUrl {
                    source_id: comic_id.source_id.clone(),
                    url: "https://demo/0".into(),
                },
                width: None,
                height: None,
            }],
        )?;
        let mut encoded = std::io::Cursor::new(Vec::new());
        image::RgbaImage::new(2, 1).write_to(&mut encoded, image::ImageFormat::Png)?;
        files.save_page(&task, &mut manifest, 0, encoded.get_ref())?;
        task.status = DownloadStatus::Completed;
        task.completed_pages = 1;
        db.upsert_download_task(&task)?;
        let saved = ReadingProgress {
            comic_title: None,
            chapter_title: None,
            cover: None,
            total_pages: None,
            comic_id: comic_id.clone(),
            chapter_id: ChapterId("undownloaded".into()),
            page_index: 8,
            scroll_fraction: 0.4,
            updated_at_unix: 1,
        };
        db.upsert_reading_progress(&saved)?;
        db.upsert_comic_reading_mode(&comic_id, ReadingMode::VerticalContinuous, 1)?;
        let saved_id = comic_id.clone();
        gpui_platform::headless().run(move |cx| {
            let store = ConfigStore::new(paths.config_file());
            let shell = cx.new(|cx| AppShell::new(AppConfig::default(), store, &paths, cx));
            cx.spawn(async move |cx| {
                if let Some(startup) = shell.update(cx, |s, _| s.persistence.pending.take()) {
                    startup.await;
                }
                let fallback = shell.update(cx, |s, cx| {
                    assert!(s.sources.is_none());
                    assert!(s.downloads.as_ref().is_some_and(|m| m.tasks().len() == 1));
                    s.explore.restoring.insert(comic_id.source_id.clone());
                    for target in [
                        OpenTarget::Page(saved.chapter_id.clone(), 8),
                        OpenTarget::Browse,
                    ] {
                        s.load_detail(comic_id.clone(), target.clone(), cx);
                        assert!(s.opening.is_none());
                        assert!(
                            s.waiting_for_source
                                .as_ref()
                                .is_some_and(|(_, t)| *t == target)
                        );
                    }
                    s.explore.restoring.clear();
                    s.load_detail(comic_id.clone(), OpenTarget::Browse, cx);
                    s.opening.take()
                });
                if let Some(fallback) = fallback {
                    fallback.await;
                }
                let opening = shell.update(cx, |s, cx| {
                    assert_eq!(s.history.current(), &Route::ComicDetail(comic_id.clone()));
                    assert!(s.reader.is_none() && s.opening.is_none());
                    assert_eq!(s.reading_progress.get(&comic_id), Some(&saved));
                    s.history.navigate(Route::Downloads);
                    s.load_route(cx);
                    s.history.navigate(Route::Reader {
                        comic_id,
                        chapter_id,
                    });
                    s.load_route(cx);
                    s.opening.take()
                });
                if let Some(opening) = opening {
                    opening.await;
                }
                let pending =
                    shell.update(cx, |s, cx| {
                        assert_eq!(
                            s.reader.as_ref().map(ReaderView::mode),
                            Some(ReadingMode::VerticalContinuous)
                        );
                        s.change_config(cx, |c| {
                            c.default_reading_mode = ReadingMode::HorizontalContinuous;
                        });
                        assert_eq!(
                            s.reader.as_ref().map(ReaderView::mode),
                            Some(ReadingMode::VerticalContinuous)
                        );
                        s.set_comic_reading_mode(ReadingMode::VerticalPaged, cx);
                        assert_eq!(
                            s.reader.as_ref().map(ReaderView::mode),
                            Some(ReadingMode::VerticalPaged)
                        );
                        assert_eq!(
                            s.config.default_reading_mode,
                            ReadingMode::HorizontalContinuous
                        );
                        assert!(s.detail.as_ref().is_some_and(
                            |d| d.summary.title == "Book" && d.chapters[0].is_downloaded
                        ));
                        s.take_pending_saves(cx)
                    });
                pending.await;
                shell.update(cx, AppShell::close_services).await;
                cx.update(|cx| cx.quit());
            })
            .detach();
        });
        assert!(
            db.get_reading_progress(&saved_id)?
                .is_some_and(|p| p.chapter_id == task.chapter_id)
        );
        assert_eq!(
            db.get_comic_reading_mode(&saved_id)?,
            Some(ReadingMode::VerticalPaged)
        );
        drop(db);
        std::fs::remove_dir_all(root)?;
        Ok(())
    }
}
