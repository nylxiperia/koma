use gpui::{FocusHandle, KeyDownEvent, Task, Window, div, prelude::*, px};
use koma_core::AppConfig;
use koma_storage::ConfigStore;

use super::pages;
use crate::{
    router::{NavigationHistory, Route},
    theme::ThemePalette,
    ui,
};

pub struct AppShell {
    pub(super) config: AppConfig,
    pub(super) store: ConfigStore,
    pub history: NavigationHistory,
    focus_handle: FocusHandle,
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
        Self {
            config,
            store,
            history: NavigationHistory::default(),
            focus_handle: cx.focus_handle(),
            installed_fonts,
            settings: pages::SettingsState::new(cx),
            pending_save: None,
            save_error: None,
        }
    }

    pub fn focus_handle(&self) -> FocusHandle {
        self.focus_handle.clone()
    }

    pub fn take_pending_save(&mut self) -> Option<Task<()>> {
        self.pending_save.take()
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
                if shell.save_error != message {
                    shell.save_error = message;
                    cx.notify();
                }
            }) {
                eprintln!("Could not update save status: {error}");
            }
        }));
    }
}

impl Render for AppShell {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let palette = ThemePalette::from(self.config.theme);
        let current = self.history.current();
        if current != Route::Settings {
            self.settings.close_picker();
        }
        let font = &self.config.font;
        window.set_rem_size(px(font.base_size_px));

        let main = div()
            .flex()
            .flex_col()
            .flex_1()
            .min_w_0()
            .min_h_0()
            .overflow_hidden()
            .bg(palette.canvas)
            .rounded_tl(px(14.))
            .border_t_1()
            .border_l_1()
            .border_color(palette.canvas_edge)
            .when_some(self.save_error.clone(), |el, message| {
                el.child(
                    div()
                        .id("save-error")
                        .flex_none()
                        .max_h(px(112.))
                        .overflow_y_scroll()
                        .px(px(28.))
                        .py(px(10.))
                        .bg(palette.surface_subtle)
                        .rounded_tl(px(13.))
                        .child(message),
                )
            })
            .child(pages::page(self, palette, cx));

        div()
            .track_focus(&self.focus_handle)
            .size_full()
            .flex()
            .flex_col()
            .bg(palette.chrome)
            .text_color(palette.ink)
            .text_size(px(font.base_size_px))
            .when_some(font.ui_family.clone(), Styled::font_family)
            .on_key_down(cx.listener(|shell, event: &KeyDownEvent, window, cx| {
                if event.keystroke.key == "tab" {
                    if event.keystroke.modifiers.shift {
                        window.focus_prev(cx);
                    } else {
                        window.focus_next(cx);
                    }
                    if shell.history.current() == Route::Settings {
                        shell.settings.reveal_focus(window, cx);
                    }
                }
            }))
            .child(ui::topbar(&self.history, &self.config, palette, window, cx))
            .child(
                div()
                    .flex()
                    .flex_1()
                    .min_h_0()
                    .child(ui::sidebar(
                        current,
                        self.config.sidebar_collapsed,
                        palette,
                        cx,
                    ))
                    .child(main),
            )
    }
}
