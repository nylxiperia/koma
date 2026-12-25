use super::button;
use crate::{
    theme::{TEXT_CONTROL, ThemePalette},
    views::AppShell,
};
use gpui::{BoxShadow, Div, Task, div, prelude::*, px, rems};
use std::time::Duration;

#[derive(Default)]
pub struct Toast {
    pub(crate) message: Option<String>,
    generation: u64,
    timer: Option<Task<()>>,
}

impl Toast {
    fn expire(&mut self, token: u64) {
        if self.generation == token {
            self.message = None;
        }
    }

    pub fn dismiss(&mut self) {
        self.generation = self.generation.wrapping_add(1);
        self.timer = None;
        self.message = None;
    }

    pub fn show(&mut self, message: String, cx: &mut Context<AppShell>) {
        self.dismiss();
        self.message = Some(message);
        let token = self.generation;
        let timer = cx.background_executor().timer(Duration::from_millis(3500));
        self.timer = Some(cx.spawn(async move |shell, cx| {
            timer.await;
            let _ = shell.update(cx, |shell, cx| {
                shell.toast.expire(token);
                cx.notify();
            });
        }));
        cx.notify();
    }

    pub fn render(&self, palette: ThemePalette, cx: &Context<AppShell>) -> Option<Div> {
        let message = self.message.clone()?;
        Some(
            div()
                .absolute()
                .bottom(px(24.))
                .left(px(16.))
                .right(px(16.))
                .flex()
                .justify_center()
                .child(
                    div()
                        .flex()
                        .items_center()
                        .max_w(px(560.))
                        .gap(px(10.))
                        .rounded(px(18.))
                        .py(px(7.))
                        .pl(px(16.))
                        .pr(px(8.))
                        .bg(palette.elevated)
                        .border_1()
                        .border_color(palette.popover_border)
                        .text_size(rems(TEXT_CONTROL))
                        .shadow(vec![
                            BoxShadow::new(px(0.), px(3.), palette.shadow.into())
                                .blur_radius(px(10.)),
                        ])
                        .child(
                            div()
                                .min_w_0()
                                .max_h(px(100.))
                                .overflow_hidden()
                                .child(message),
                        )
                        .child(
                            button(
                                "dismiss-toast",
                                "关闭通知",
                                palette,
                                true,
                                cx.listener(|shell, _, _, cx| {
                                    shell.toast.dismiss();
                                    cx.notify();
                                }),
                            )
                            .occlude()
                            .size(px(24.))
                            .justify_center()
                            .text_color(palette.muted)
                            .child("×"),
                        ),
                ),
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stale_timer_cannot_hide_a_new_message() {
        let mut toast = Toast::default();
        let old = toast.generation;
        toast.dismiss();
        toast.message = Some("new".into());
        toast.expire(old);
        assert!(toast.message.is_some());
        toast.expire(toast.generation);
        assert!(toast.message.is_none());
    }
}
