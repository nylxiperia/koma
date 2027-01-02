#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod downloads;
mod media;
mod router;
#[cfg(windows)]
mod screenshot;
mod sources;
mod theme;
mod ui;
mod views;

use std::{
    cell::Cell,
    fs::OpenOptions,
    io::{self, Write},
    path::{Path, PathBuf},
    process::ExitCode,
    rc::Rc,
    time::{SystemTime, UNIX_EPOCH},
};

use anyhow::{Result, anyhow};
use gpui::{
    App, Bounds, Entity, QuitMode, TitlebarOptions, WindowBounds, WindowDecorations, WindowOptions,
    prelude::*, px, size,
};
use koma_core::WindowState;
use koma_storage::{AppPaths, ConfigStore, StorageError};
use views::AppShell;

const MAX_DIAGNOSTIC_LOG_BYTES: u64 = 64 * 1024;

fn diagnostic_log_path(paths: &AppPaths) -> PathBuf {
    paths.data_dir.join("koma.log")
}

fn append_diagnostic_log(path: &Path, kind: &str, message: &str) {
    if let Some(parent) = path.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    let truncate = std::fs::metadata(path).is_ok_and(|meta| meta.len() >= MAX_DIAGNOSTIC_LOG_BYTES);
    let mut options = OpenOptions::new();
    options.create(true).write(true);
    if truncate {
        options.truncate(true);
    } else {
        options.append(true);
    }
    if let Ok(mut file) = options.open(path) {
        let secs = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_secs();
        let _ = writeln!(file, "[{secs}] {kind}: {message}");
    }
}

fn install_panic_hook(log_path: PathBuf) {
    let previous = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        let location = info.location().map_or_else(
            || "<unknown>".to_owned(),
            |loc| format!("{}:{}:{}", loc.file(), loc.line(), loc.column()),
        );
        let payload = info
            .payload()
            .downcast_ref::<&str>()
            .copied()
            .or_else(|| info.payload().downcast_ref::<String>().map(String::as_str))
            .unwrap_or("non-string panic payload");
        append_diagnostic_log(&log_path, "PANIC", &format!("{location}: {payload}"));
        previous(info);
    }));
}

#[cfg(all(windows, not(debug_assertions)))]
#[allow(unsafe_code)]
fn show_startup_error(message: &str) {
    use windows::{
        Win32::UI::WindowsAndMessaging::{MB_ICONERROR, MB_OK, MessageBoxW},
        core::PCWSTR,
    };
    let title: Vec<u16> = "Koma 启动失败\0".encode_utf16().collect();
    let body: Vec<u16> = message.encode_utf16().chain(std::iter::once(0)).collect();
    // SAFETY: `title` and `body` are valid NUL-terminated UTF-16 buffers alive across the call.
    unsafe {
        let _ = MessageBoxW(
            None,
            PCWSTR::from_raw(body.as_ptr()),
            PCWSTR::from_raw(title.as_ptr()),
            MB_OK | MB_ICONERROR,
        );
    }
}

fn main() -> ExitCode {
    let smoke = std::env::args_os().skip(1).any(|arg| arg == "--smoke");
    match run(smoke) {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            let formatted = format!("{error:#}");
            if let Ok(paths) = AppPaths::discover() {
                append_diagnostic_log(&diagnostic_log_path(&paths), "STARTUP_ERROR", &formatted);
            }
            eprintln!("{formatted}");
            #[cfg(all(windows, not(debug_assertions)))]
            if !smoke {
                show_startup_error(&formatted);
            }
            ExitCode::FAILURE
        }
    }
}

fn initial_bounds(saved: Option<WindowState>, cx: &App) -> WindowBounds {
    let preferred = if let Some(state) = saved {
        size(px(state.width.max(680.)), px(state.height.max(480.)))
    } else {
        let default = size(px(1360.), px(860.));
        cx.primary_display().map_or(default, |display| {
            let available = display
                .visible_bounds()
                .size
                .map(|d| (d - px(32.)).max(px(1.)));
            default.min(&available)
        })
    };
    let bounds = Bounds::centered(None, preferred, cx);
    if saved.is_some_and(|state| state.maximized) {
        WindowBounds::Maximized(bounds)
    } else {
        WindowBounds::Windowed(bounds)
    }
}

fn run(smoke: bool) -> Result<()> {
    let mut args = std::env::args_os().skip(1);
    let screenshots = if smoke && args.any(|arg| arg == "--screenshot") {
        let path = std::path::PathBuf::from(
            args.next()
                .ok_or_else(|| anyhow!("missing screenshot directory"))?,
        );
        std::fs::create_dir_all(&path)?;
        Some(path)
    } else {
        None
    };
    let paths = AppPaths::discover()?;
    let process_lock = match paths.lock_data_root() {
        Ok(lock) => lock,
        // Disallow multiple instances silently: if another Koma instance already
        // holds the data-root lock, exit immediately without UI or error output.
        Err(StorageError::Io { source, .. }) if source.kind() == io::ErrorKind::WouldBlock => {
            return Ok(());
        }
        Err(error) => return Err(anyhow!("无法锁定 Koma 数据目录：{error}")),
    };
    install_panic_hook(diagnostic_log_path(&paths));
    let store = ConfigStore::new(paths.config_file());
    let config = store.load()?;
    let result = Rc::new(Cell::new(None));
    let outcome = result.clone();

    gpui_platform::application()
        .with_quit_mode(QuitMode::Explicit)
        .run(move |cx| {
            let bounds = initial_bounds(config.window, cx);
            let options = WindowOptions {
                window_bounds: Some(bounds),
                window_min_size: Some(size(px(680.), px(480.)).min(&bounds.get_bounds().size)),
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
                    let mut shell = AppShell::new(config, store, &paths, cx);
                    if smoke {
                        // A concurrent source restore may save config during a smoke run.
                        shell.preview_route(router::Route::Explore, cx);
                    } else {
                        cx.observe_window_bounds(window, |shell, window, _| {
                            shell.remember_window(window);
                        })
                        .detach();
                    }
                    window.focus(&shell.focus_handle(), cx);
                    shell
                });
                quit_on_last_window(shell.clone(), cx);

                if smoke {
                    smoke_frame(shell.clone(), window, screenshots, completed, 0);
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
    drop(process_lock);
    Ok(())
}

fn smoke_frame(
    shell: Entity<AppShell>,
    window: &mut gpui::Window,
    screenshots: Option<std::path::PathBuf>,
    completed: Rc<Cell<Option<Result<()>>>>,
    step: usize,
) {
    let capture_requested = screenshots.is_some();
    let advance = move |window: &mut gpui::Window, cx: &mut App| {
        if let Some(dir) = &screenshots {
            #[cfg(windows)]
            let capture = screenshot::save(
                window,
                &dir.join(["01-explore.png", "02-downloads.png", "03-settings.png"][step]),
            );
            #[cfg(not(windows))]
            let capture: Result<()> =
                Err(anyhow!("Screenshots require Windows ({})", dir.display()));
            if let Err(error) = capture {
                completed.set(Some(Err(error)));
                window.remove_window();
                return;
            }
        }
        let Some(route) = [router::Route::Downloads, router::Route::Settings]
            .get(step)
            .cloned()
        else {
            completed.set(Some(Ok(())));
            window.remove_window();
            return;
        };
        shell.update(cx, |shell, cx| shell.preview_route(route, cx));
        window.refresh();
        smoke_frame(shell, window, screenshots, completed, step + 1);
    };
    window.on_next_frame(move |window, cx| {
        if capture_requested {
            // Let the compositor present the new route before calling PrintWindow.
            let timer = cx
                .background_executor()
                .timer(std::time::Duration::from_millis(250));
            window
                .spawn(cx, async move |cx| {
                    timer.await;
                    if let Err(error) = cx.update(advance) {
                        eprintln!("Smoke window closed: {error}");
                    }
                })
                .detach();
        } else {
            advance(window, cx);
        }
    });
}

// Keep the shell alive until the settings and library writes finish.
fn quit_on_last_window(root: Entity<AppShell>, cx: &App) {
    cx.on_window_closed(move |cx, _| {
        if cx.windows().is_empty() {
            let pending = root.update(cx, AppShell::take_pending_saves);
            let shell = root.clone();
            cx.spawn(async move |cx| {
                pending.await;
                shell.update(cx, AppShell::close_services).await;
                cx.update(|cx| cx.quit());
            })
            .detach();
        }
    })
    .detach();
}

#[cfg(test)]
#[gpui::test]
fn restored_bounds_are_centered_and_fit_the_display(cx: &mut gpui::TestAppContext) {
    cx.update(|cx| {
        let Some(display) = cx.primary_display() else {
            panic!("test display")
        };
        let area = display.visible_bounds();
        for maximized in [false, true] {
            let saved = WindowState {
                width: 700.,
                height: 500.,
                maximized,
            };
            let bounds = initial_bounds(Some(saved), cx);
            assert_eq!(matches!(bounds, WindowBounds::Maximized(_)), maximized);
            assert_eq!(
                bounds.get_bounds(),
                Bounds::centered(None, size(px(700.), px(500.)), cx)
            );
            let oversized = WindowState {
                width: 99999.,
                height: 99999.,
                maximized,
            };
            assert_eq!(initial_bounds(Some(oversized), cx).get_bounds(), area);
        }
    });
}
