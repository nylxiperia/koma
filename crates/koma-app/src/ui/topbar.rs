use gpui::{
    Animation, AnimationExt, Div, Transformation, Window, WindowControlArea, div, ease_in_out,
    prelude::*, px, radians,
};
use koma_core::{AppConfig, ThemeMode};
use std::{f32::consts::TAU, time::Duration};

use super::{button, icon};
use crate::{router::NavigationHistory, theme::ThemePalette, views::AppShell};

pub const SUN_ICON: &str = "M17 12a5 5 0 1 1-10 0 5 5 0 1 1 10 0 M12 2v2m0 16v2M2 12h2m16 0h2M5 5l1.5 1.5m11 11L19 19M5 19l1.5-1.5m11-11L19 5";

pub const MOON_ICON: &str = "M20.5 14a9 9 0 0 1-10.5-11A9 9 0 1 0 20.5 14z";

fn refresh_icon(generation: u64, palette: ThemePalette) -> gpui::AnyElement {
    let arrow = icon("M20 5v6h-6 M20 11a8 8 0 1 0-1.6 6", palette.muted, 15.5);
    if generation == 0 {
        return arrow.into_any_element();
    }
    arrow
        .with_animation(
            ("refresh-spin", generation),
            Animation::new(Duration::from_millis(425)).with_easing(ease_in_out),
            |svg, delta| svg.with_transformation(Transformation::rotate(radians(delta * TAU))),
        )
        .into_any_element()
}

pub(crate) fn refresh_button(
    generation: u64,
    palette: ThemePalette,
    cx: &Context<AppShell>,
) -> gpui::Stateful<Div> {
    button(
        "refresh",
        "刷新",
        palette,
        true,
        cx.listener(|shell, _, window, cx| {
            shell.refresh_current(window, cx);
        }),
    )
    .size(px(28.))
    .justify_center()
    .child(refresh_icon(generation, palette))
}

pub fn topbar(
    history: &NavigationHistory,
    refresh: Option<u64>,
    reader_hud: Option<Div>,
    config: &AppConfig,
    palette: ThemePalette,
    window: &Window,
    cx: &Context<AppShell>,
) -> impl IntoElement {
    let sidebar_label = if config.sidebar_collapsed {
        "展开侧栏"
    } else {
        "收起侧栏"
    };
    let theme_label = format!(
        "切换到{}",
        config.theme.toggled().label_for(config.theme_style)
    );
    let theme_icon = match config.theme {
        ThemeMode::Light => MOON_ICON,
        ThemeMode::Dark => SUN_ICON,
    };
    let (zoom_label, zoom_icon) = if window.is_maximized() {
        ("还原", "M5 8h11v11H5z M8 8V5h11v11h-3")
    } else {
        ("最大化", "M5 5h14v14H5z")
    };
    let caption =
        |id: &'static str, label: &'static str, path: &str, area, action: fn(&mut Window)| {
            button(id, label, palette, true, move |_, window, cx| {
                // Windows also processes unconsumed caption releases after
                // GPUI dispatch. A handled click must only toggle zoom once.
                cx.stop_propagation();
                action(window);
            })
            .window_control_area(area)
            .rounded(px(0.))
            .w(px(38.))
            .h_full()
            .justify_center()
            .child(icon(path, palette.ink, 14.))
        };

    div()
        .flex()
        .flex_none()
        .items_center()
        .h(px(crate::ui::TOPBAR_HEIGHT))
        .pl(px(11.))
        .bg(palette.paper)
        .child(reader_hud.unwrap_or_else(|| {
            div()
                .flex()
                .flex_1()
                .min_w_0()
                .h_full()
                .items_center()
                .child(
                    button(
                        "sidebar",
                        sidebar_label,
                        palette,
                        true,
                        cx.listener(|shell, _, _, cx| {
                            shell.change_config(cx, |c| c.sidebar_collapsed = !c.sidebar_collapsed);
                        }),
                    )
                    .size(px(28.))
                    .justify_center()
                    .mr(px(6.))
                    .child(icon(
                        "M4 4h16q1 0 1 1v14q0 1-1 1H4q-1 0-1-1V5q0-1 1-1z M9 4v16",
                        palette.muted,
                        15.5,
                    )),
                )
                .child(
                    button(
                        "back",
                        "后退",
                        palette,
                        history.can_go_back(),
                        cx.listener(|shell, _, window, cx| {
                            shell.back(window, cx);
                        }),
                    )
                    .size(px(28.))
                    .justify_center()
                    .child(icon("M15 5l-7 7 7 7", palette.muted, 15.5)),
                )
                .child(
                    button(
                        "forward",
                        "前进",
                        palette,
                        history.can_go_forward(),
                        cx.listener(|shell, _, window, cx| {
                            shell.forward(window, cx);
                        }),
                    )
                    .size(px(28.))
                    .justify_center()
                    .child(icon("M9 5l7 7-7 7", palette.muted, 15.5)),
                )
                .when_some(refresh, |el, generation| {
                    el.child(refresh_button(generation, palette, cx))
                })
                .child(
                    div()
                        .flex_1()
                        .h_full()
                        .window_control_area(WindowControlArea::Drag),
                )
        }))
        .child(
            button(
                "theme",
                theme_label,
                palette,
                true,
                cx.listener(|shell, _, _, cx| {
                    shell.change_config(cx, |c| c.theme = c.theme.toggled());
                }),
            )
            .size(px(28.))
            .justify_center()
            .mr(px(8.))
            .child(icon(theme_icon, palette.muted, 15.5)),
        )
        .child(caption(
            "minimize",
            "最小化",
            "M5 12h14",
            WindowControlArea::Min,
            |window| window.minimize_window(),
        ))
        .child(caption(
            "zoom",
            zoom_label,
            zoom_icon,
            WindowControlArea::Max,
            toggle_zoom,
        ))
        .child(caption(
            "close",
            "关闭",
            "M5 5l14 14M19 5L5 19",
            WindowControlArea::Close,
            Window::remove_window,
        ))
}

fn toggle_zoom(window: &mut Window) {
    // GPUI 0.3's Windows zoom() only issues SW_MAXIMIZE.
    #[cfg(windows)]
    if window.is_maximized() {
        if let Err(error) = restore_window(window) {
            eprintln!("Could not restore window: {error}");
        }
        return;
    }
    window.zoom_window();
}

#[cfg(windows)]
fn window_handle(window: &Window) -> anyhow::Result<windows::Win32::Foundation::HWND> {
    use raw_window_handle::{HasWindowHandle, RawWindowHandle};
    let handle =
        HasWindowHandle::window_handle(window).map_err(|error| anyhow::anyhow!("{error}"))?;
    let RawWindowHandle::Win32(handle) = handle.as_raw() else {
        anyhow::bail!("Expected a Win32 window");
    };
    Ok(windows::Win32::Foundation::HWND(handle.hwnd.get() as *mut _))
}

#[cfg(windows)]
#[allow(unsafe_code)]
pub(crate) fn is_minimized(window: &Window) -> anyhow::Result<bool> {
    use windows::Win32::UI::WindowsAndMessaging::IsIconic;
    let hwnd = window_handle(window)?;
    // SAFETY: The borrowed GPUI window owns this live HWND for the call.
    Ok(unsafe { IsIconic(hwnd) }.as_bool())
}

#[cfg(windows)]
#[allow(unsafe_code)]
fn restore_window(window: &Window) -> anyhow::Result<()> {
    use windows::Win32::UI::WindowsAndMessaging::{SW_RESTORE, ShowWindowAsync};
    let hwnd = window_handle(window)?;
    // SAFETY: The borrowed GPUI window owns this live HWND for the call.
    unsafe { ShowWindowAsync(hwnd, SW_RESTORE).ok()? };
    Ok(())
}
