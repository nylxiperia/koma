mod context_menu;
mod modal;
mod toast;
pub use modal::Modal;
pub use toast::Toast;
mod scrollbar;
mod sidebar;
mod topbar;

use std::{cell::RefCell, collections::HashMap};

use gpui::{
    App, BoxShadow, ClickEvent, Div, ElementId, Rgba, Role, SharedString, Stateful, Svg, Window,
    div, prelude::*, px, rems, svg,
};

use crate::theme::{TEXT_CONTROL, ThemePalette};

pub use context_menu::{ContextMenu, ContextMenuExt};
pub use scrollbar::{scrollbar, scrollbar_on_axis, uniform_scrollbar};
pub use sidebar::{SidebarDrag, divider, sidebar};
#[cfg(windows)]
pub(crate) use topbar::is_minimized;
#[cfg(test)]
pub(crate) use topbar::refresh_button;
pub use topbar::topbar;

pub(crate) const CONTROL_HEIGHT: gpui::Pixels = px(28.);
pub(crate) const TOPBAR_HEIGHT: f32 = 36.;
pub(crate) const SIDEBAR_COLLAPSED_WIDTH: f32 = 52.;

/// Shared floating surface for selectors and contextual actions.
pub fn popover(id: &'static str, palette: ThemePalette) -> Stateful<Div> {
    div()
        .id(id)
        .debug_selector(|| id.into())
        .flex()
        .flex_col()
        .rounded(px(12.))
        .border_1()
        .border_color(palette.popover_border)
        .bg(palette.popover_bg)
        .text_color(palette.ink)
        .shadow(vec![
            BoxShadow::new(px(0.), px(5.), palette.shadow.into()).blur_radius(px(18.)),
        ])
        .text_size(rems(TEXT_CONTROL))
        .p(px(5.))
        .occlude()
}

/// Shared interaction and keyboard behavior for text and icon controls.
pub fn button(
    id: impl Into<ElementId>,
    label: impl Into<SharedString>,
    palette: ThemePalette,
    enabled: bool,
    action: impl Fn(&ClickEvent, &mut Window, &mut App) + 'static,
) -> Stateful<Div> {
    styled_button(id, label, palette, palette.hover, enabled, action)
}

/// Filled primary action button with theme-aware accent and hover styling.
pub fn primary_button(
    id: impl Into<ElementId>,
    label: impl Into<SharedString>,
    palette: ThemePalette,
    enabled: bool,
    action: impl Fn(&ClickEvent, &mut Window, &mut App) + 'static,
) -> Stateful<Div> {
    styled_button(id, label, palette, palette.accent_hover, enabled, action)
        .bg(palette.accent)
        .text_color(palette.on_accent)
}

fn styled_button(
    id: impl Into<ElementId>,
    label: impl Into<SharedString>,
    palette: ThemePalette,
    hover_bg: Rgba,
    enabled: bool,
    action: impl Fn(&ClickEvent, &mut Window, &mut App) + 'static,
) -> Stateful<Div> {
    div()
        .id(id)
        .role(Role::Button)
        .aria_label(label)
        .flex()
        .items_center()
        .flex_none()
        .rounded_full()
        .when(enabled, |el| {
            el.focusable()
                .tab_stop(true)
                .cursor_pointer()
                .hover(move |s| s.bg(hover_bg))
                .focus_visible(|s| {
                    s.shadow(vec![
                        BoxShadow::new(px(0.), px(0.), palette.muted.into())
                            .spread_radius(px(1.))
                            .inset(),
                    ])
                })
                .on_click(action)
        })
        .when(!enabled, |el| el.opacity(0.35))
}

/// Inline strokes keep glyphs consistent even when the user changes fonts.
pub fn icon(path: &str, color: Rgba, size: f32) -> Svg {
    stroke_icon(path, color, size, 1.25)
}

fn stroke_icon(path: &str, color: Rgba, size: f32, stroke: f32) -> Svg {
    thread_local! {
        static CACHE: RefCell<HashMap<(String, u32), Vec<u8>>> = RefCell::new(HashMap::new());
    }
    let stroke_bits = stroke.to_bits();
    CACHE.with(|cache| {
        let mut cache = cache.borrow_mut();
        let bytes = if let Some(bytes) = cache
            .iter()
            .find(|((p, s), _)| p == path && *s == stroke_bits)
            .map(|(_, bytes)| bytes)
        {
            bytes.as_slice()
        } else {
            let data = format!(
                r#"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 24 24" fill="none"
            stroke="black" stroke-width="{stroke}" stroke-linecap="round" stroke-linejoin="round">
            <path d="{path}"/></svg>"#
            );
            cache
                .entry((path.to_owned(), stroke_bits))
                .or_insert_with(|| data.into_bytes())
                .as_slice()
        };
        svg()
            .data(bytes)
            .size(px(size))
            .flex_none()
            .text_color(color)
    })
}
