mod downloads;
mod media;
mod router;
mod sources;
mod theme;
mod ui;
mod views;

use std::{cell::Cell, rc::Rc};

use anyhow::{Result, anyhow};
use gpui::{
    App, Bounds, Entity, QuitMode, TitlebarOptions, WindowBounds, WindowDecorations, WindowOptions,
    prelude::*, px, size,
};
use koma_storage::{AppPaths, ConfigStore};
use views::AppShell;

fn main() -> Result<()> {
    let smoke = std::env::args_os().skip(1).any(|arg| arg == "--smoke");
    let paths = AppPaths::discover()?;
    let store = ConfigStore::new(paths.config_file());
    let config = store.load()?;
    let result = Rc::new(Cell::new(None));
    let outcome = result.clone();

    gpui_platform::application()
        .with_quit_mode(QuitMode::Explicit)
        .run(move |cx| {
            let preferred = size(px(1360.), px(860.));
            let initial = cx.primary_display().map_or(preferred, |display| {
                let available = display
                    .visible_bounds()
                    .size
                    .map(|d| (d - px(32.)).max(px(1.)));
                preferred.min(&available)
            });
            let bounds = Bounds::centered(None, initial, cx);
            let options = WindowOptions {
                window_bounds: Some(WindowBounds::Windowed(bounds)),
                window_min_size: Some(size(px(680.), px(480.)).min(&bounds.size)),
                titlebar: Some(TitlebarOptions {
                    title: Some("Koma".into()),
                    appears_transparent: true,
                    ..TitlebarOptions::default()
                }),
                window_decorations: Some(WindowDecorations::Client),
                ..WindowOptions::default()
            };
            let completed = outcome.clone();
            let opening = cx.open_window(options, move |window, cx| {
                let shell = cx.new(|cx| {
                    let shell = AppShell::new(config, store, &paths, cx);
                    window.focus(&shell.focus_handle(), cx);
                    shell
                });
                quit_on_last_window(shell.clone(), cx);

                if smoke {
                    // Exercise the library, downloads and settings without
                    // changing the user's configuration.
                    let preview = shell.clone();
                    window.on_next_frame(move |window, cx| {
                        preview.update(cx, |shell, cx| {
                            shell.navigate(router::Route::Downloads, window, cx);
                        });
                        window.refresh();
                        window.on_next_frame(move |window, cx| {
                            preview.update(cx, |shell, cx| {
                                shell.navigate(router::Route::Settings, window, cx);
                            });
                            window.refresh();
                            window.on_next_frame(move |window, _| {
                                completed.set(Some(Ok(())));
                                window.remove_window();
                            });
                        });
                    });
                } else {
                    completed.set(Some(Ok(())));
                }
                shell
            });
            cx.spawn(async move |cx| match opening.await {
                Ok(_) => cx.update(|cx| cx.activate(true)),
                Err(error) => {
                    outcome.set(Some(Err(error)));
                    cx.update(|cx| cx.quit());
                }
            })
            .detach();
        });

    result
        .take()
        .ok_or_else(|| anyhow!("Koma closed before startup completed"))??;
    if smoke {
        println!("SMOKE_OK: koma-app rendered 3 frames");
    }
    Ok(())
}

// Keep the shell alive until the settings and library writes finish.
fn quit_on_last_window(root: Entity<AppShell>, cx: &App) {
    cx.on_window_closed(move |cx, _| {
        if cx.windows().is_empty() {
            let pending = root.update(cx, AppShell::take_pending_saves);
            let shell = root.clone();
            cx.spawn(async move |cx| {
                for save in pending.into_iter().flatten() {
                    save.await;
                }
                shell.update(cx, AppShell::close_services).await;
                cx.update(|cx| cx.quit());
            })
            .detach();
        }
    })
    .detach();
}
