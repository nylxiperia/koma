mod sidebar;
mod topbar;

use gpui::{Div, ElementId, Rgba, Role, SharedString, Stateful, Svg, div, prelude::*, px, svg};

use crate::{theme::ThemePalette, views::AppShell};

pub use sidebar::sidebar;
pub use topbar::topbar;

/// Shared interaction and keyboard behavior for text and icon controls.
pub fn button(
    id: impl Into<ElementId>,
    label: impl Into<SharedString>,
    palette: ThemePalette,
    enabled: bool,
    cx: &Context<AppShell>,
    action: impl Fn(&mut AppShell, &mut Context<AppShell>) + 'static,
) -> Stateful<Div> {
    div()
        .id(id)
        .role(Role::Button)
        .aria_label(label)
        .flex()
        .items_center()
        .flex_none()
        .rounded(px(5.))
        .when(enabled, |el| {
            el.focusable()
                .tab_stop(true)
                .cursor_pointer()
                .hover(|s| s.bg(palette.active))
                .focus_visible(|s| s.bg(palette.active).underline())
                .on_click(cx.listener(move |shell, _, _, cx| action(shell, cx)))
        })
        .when(!enabled, |el| el.opacity(0.35))
}

/// Inline strokes keep glyphs consistent even when the user changes fonts.
pub fn icon(path: &str, color: Rgba, size: f32) -> Svg {
    let data = format!(
        r#"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 24 24" fill="none"
            stroke="black" stroke-width="1.7" stroke-linecap="round" stroke-linejoin="round">
            <path d="{path}"/></svg>"#
    );
    svg()
        .data(data.as_bytes())
        .size(px(size))
        .flex_none()
        .text_color(color)
}
