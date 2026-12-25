use crate::theme::{TEXT_CONTROL, TEXT_HEADING, ThemePalette};
use gpui::{
    App, BoxShadow, Div, FontWeight, MouseButton, MouseDownEvent, Rgba, Window, div, prelude::*,
    px, relative, rems, rgb,
};

/// Root overlay. The entire viewport participates in hit testing, including the dimmed area.
pub struct Modal {
    pub title: &'static str,
    pub subtitle: Option<String>,
    pub body: Div,
    pub footer: Div,
}

impl Modal {
    pub fn render(
        self,
        palette: ThemePalette,
        dismiss: impl Fn(&MouseDownEvent, &mut Window, &mut App) + 'static,
    ) -> Div {
        let card = div()
            .flex()
            .flex_col()
            .gap(px(16.))
            .w_full()
            .max_w(px(440.))
            .max_h(relative(0.95))
            .p(px(22.))
            .rounded(px(16.))
            .bg(palette.elevated)
            .border_1()
            .border_color(palette.popover_border)
            .shadow(vec![
                BoxShadow::new(px(0.), px(6.), palette.shadow.into()).blur_radius(px(16.)),
            ])
            .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
            .child(
                div()
                    .text_size(rems(TEXT_HEADING))
                    .font_weight(FontWeight::SEMIBOLD)
                    .child(self.title),
            )
            .when_some(self.subtitle, |el, text| {
                el.child(div().text_color(palette.muted).child(text))
            })
            .child(
                div()
                    .id("modal-body")
                    .min_h_0()
                    .overflow_y_scroll()
                    .child(self.body),
            )
            .child(self.footer);
        div()
            .absolute()
            .inset_0()
            .flex()
            .items_center()
            .justify_center()
            .p(px(16.))
            .text_size(rems(TEXT_CONTROL))
            .bg(Rgba { a: 0.32, ..rgb(0) })
            .occlude()
            .on_mouse_down(MouseButton::Left, dismiss)
            .on_mouse_down(MouseButton::Right, |_, _, cx| cx.stop_propagation())
            .on_scroll(|_, _, cx| cx.stop_propagation())
            .child(card)
    }
}
