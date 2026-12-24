use gpui::{FocusHandle, KeyDownEvent, Task, Window, div, prelude::*, px, rems};
use koma_core::{AppConfig, ComicDetail};
use koma_storage::ConfigStore;

use super::{library::Library, pages, reader::ReaderView};
use crate::{
    media::MediaWindow,
    router::{NavigationHistory, Route},
    theme::{TEXT_BODY, ThemePalette},
    ui,
};

pub struct AppShell {
    pub(super) config: AppConfig,
    pub(super) store: ConfigStore,
    pub history: NavigationHistory,
    focus_handle: FocusHandle,
    pub(super) library: Library,
    pub(super) detail: Option<ComicDetail>,
    pub(super) reader: Option<ReaderView>,
    pub(super) opening: Option<Task<()>>,
    pub(super) open_error: Option<String>,
    pub(crate) media: MediaWindow,
    pub(super) installed_fonts: Vec<String>,
    pub(super) settings: pages::SettingsState,
    pending_save: Option<Task<()>>,
    save_error: Option<String>,
}

impl AppShell {
    pub fn new(config: AppConfig, store: ConfigStore, cx: &mut Context<Self>) -> Self {
        let mut installed_fonts = cx.text_system().all_font_names();
        installed_fonts.sort_unstable();
        installed_fonts.dedup();
        let mut shell = Self {
            media: MediaWindow::new(config.decode_cache_mib),
            library: Library::default(),
            detail: None,
            reader: None,
            opening: None,
            open_error: None,
            config,
            store,
            history: NavigationHistory::default(),
            focus_handle: cx.focus_handle(),
            settings: pages::SettingsState::new(cx, &installed_fonts),
            installed_fonts,
            pending_save: None,
            save_error: None,
        };
        if !shell.config.library_roots.is_empty() {
            shell.refresh(cx);
        }
        shell
    }

    pub fn focus_handle(&self) -> FocusHandle {
        self.focus_handle.clone()
    }

    pub fn take_pending_save(&mut self) -> Option<Task<()>> {
        self.pending_save.take()
    }

    pub fn change_config(&mut self, cx: &mut Context<Self>, change: impl FnOnce(&mut AppConfig)) {
        change(&mut self.config);
        if let Some(reader) = &mut self.reader {
            reader.set_mode(self.config.default_reading_mode);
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

    fn activate(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        window.focus(&self.focus_handle, cx);
        self.opening = None;
        self.open_error = None;
        self.reader = None;
        match self.history.current() {
            Route::ComicDetail(id) | Route::Reader { comic_id: id, .. }
                if self.detail.as_ref().is_none_or(|d| &d.summary.id != id) =>
            {
                self.detail = None;
                self.load_detail(id.clone(), false, cx);
            }
            Route::Reader {
                comic_id,
                chapter_id,
            } => self.load_pages(comic_id.clone(), chapter_id.clone(), cx),
            Route::ComicDetail(_) => {}
            _ => self.detail = None,
        }
        cx.notify();
    }
}

impl Render for AppShell {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let palette = ThemePalette::from(self.config.theme);
        if self.history.current() != &Route::Settings {
            self.settings.close_picker();
        }
        window.set_rem_size(px(self.config.font.base_size_px));
        let reading = matches!(self.history.current(), Route::Reader { .. });
        let content = match self.history.current() {
            Route::Library => self.library_view(palette, window, cx).into_any_element(),
            Route::ComicDetail(_) => self.detail_view(palette, window, cx).into_any_element(),
            Route::Reader { .. } => self.reader_view(palette, window, cx).into_any_element(),
            _ => {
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
            .when_some(self.save_error.clone(), |el, message| {
                el.child(
                    div()
                        .id("save-error")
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
            });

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
                if matches!(shell.history.current(), Route::Reader { .. }) {
                    shell.reader_key(event, window, cx);
                }
            }))
            .on_key_down(cx.listener(|shell, event: &KeyDownEvent, window, cx| {
                shell.settings.handle_key(
                    &event.keystroke.key,
                    event.keystroke.modifiers.shift,
                    window,
                    cx,
                );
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
                            self.config.sidebar_collapsed,
                            palette,
                            cx,
                        ))
                    })
                    .child(main),
            )
    }
}
