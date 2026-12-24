mod router;
mod theme;
mod ui;
mod views;

use std::{cell::Cell, rc::Rc};

use anyhow::{Result, anyhow};
use gpui::{App, Bounds, Entity, QuitMode, WindowBounds, WindowOptions, prelude::*, px, size};
use koma_storage::{AppPaths, ConfigStore};
use views::AppShell;

fn main() -> Result<()> {
    let smoke = std::env::args_os().skip(1).any(|arg| arg == "--smoke");
    let store = ConfigStore::new(AppPaths::discover()?.config_file());
    let config = store.load()?;
    let result = Rc::new(Cell::new(None));
    let outcome = result.clone();

    gpui_platform::application()
        .with_quit_mode(QuitMode::Explicit)
        .run(move |cx| {
            let bounds = Bounds::centered(None, size(px(1120.), px(740.)), cx);
            let options = WindowOptions {
                window_bounds: Some(WindowBounds::Windowed(bounds)),
                window_min_size: Some(size(px(680.), px(480.))),
                ..WindowOptions::default()
            };
            let completed = outcome.clone();
            let opening = cx.open_window(options, move |window, cx| {
                window.set_window_title("Koma");
                let shell = cx.new(|cx| {
                    let shell = AppShell::new(config, store, cx);
                    window.focus(&shell.focus_handle(), cx);
                    shell
                });
                quit_on_last_window(shell.clone(), cx);

                if smoke {
                    // GPUI draws once during open. Request a second draw and
                    // close on the following frame boundary, after presentation.
                    window.on_next_frame(move |window, _| {
                        window.refresh();
                        window.on_next_frame(move |window, _| {
                            completed.set(Some(Ok(())));
                            window.remove_window();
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
        println!("SMOKE_OK: koma-app rendered 2 frames");
    }
    Ok(())
}

// Keep the shell alive until the last queued settings write finishes.
fn quit_on_last_window(root: Entity<AppShell>, cx: &App) {
    cx.on_window_closed(move |cx, _| {
        if cx.windows().is_empty() {
            let pending = root.update(cx, |shell, _| shell.take_pending_save());
            cx.spawn(async move |cx| {
                if let Some(save) = pending {
                    save.await;
                }
                cx.update(|cx| cx.quit());
            })
            .detach();
        }
    })
    .detach();
}
