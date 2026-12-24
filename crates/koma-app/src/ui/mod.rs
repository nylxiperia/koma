mod sidebar;
mod topbar;

use gpui::{
    App, BoxShadow, ClickEvent, Div, ElementId, Rgba, Role, SharedString, Stateful, Svg, Window,
    div, prelude::*, px, svg,
};

use crate::theme::ThemePalette;

pub use sidebar::sidebar;
pub use topbar::topbar;

/// Shared interaction and keyboard behavior for text and icon controls.
pub fn button(
    id: impl Into<ElementId>,
    label: impl Into<SharedString>,
    palette: ThemePalette,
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
                .hover(|s| s.bg(palette.hover))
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

pub fn stroke_icon(path: &str, color: Rgba, size: f32, stroke: f32) -> Svg {
    let data = format!(
        r#"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 24 24" fill="none"
            stroke="black" stroke-width="{stroke}" stroke-linecap="round" stroke-linejoin="round">
            <path d="{path}"/></svg>"#
    );
    svg()
        .data(data.as_bytes())
        .size(px(size))
        .flex_none()
        .text_color(color)
}
