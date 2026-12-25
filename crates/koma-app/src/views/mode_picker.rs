use std::{cell::Cell, rc::Rc};

use gpui::{
    Anchor, AnchoredPositionMode, Bounds, Div, MouseDownEvent, Pixels, ScrollEvent, anchored,
    canvas, deferred, div, point, prelude::*, px, rems, size,
};
use koma_core::ReadingMode;

use super::AppShell;
use crate::{
    theme::{TEXT_CONTROL, ThemePalette},
    ui::{CONTROL_HEIGHT, button, icon, popover},
};

#[derive(Clone, Copy, PartialEq, Eq, Default)]
pub(super) enum ModeMenu {
    #[default]
    Closed,
    Main,
    Continuous,
}

impl ModeMenu {
    #[cfg(test)]
    pub(super) const STATES: [Self; 3] = [Self::Closed, Self::Main, Self::Continuous];

    pub(super) fn dismiss(&mut self) -> bool {
        std::mem::take(self) != Self::Closed
    }
}

#[derive(Clone, Copy)]
pub(super) enum Target {
    Settings,
    Reader,
}

fn submenu_target(panel: Bounds<Pixels>) -> Bounds<Pixels> {
    Bounds::new(
        point(panel.left(), panel.top() + CONTROL_HEIGHT),
        size(panel.size.width, CONTROL_HEIGHT),
    )
}

impl AppShell {
    pub(super) fn mode_picker(
        &self,
        target: Target,
        mode: ReadingMode,
        palette: ThemePalette,
        cx: &Context<Self>,
    ) -> Div {
        let label = match mode {
            ReadingMode::HorizontalPaged | ReadingMode::VerticalPaged => "分页",
            ReadingMode::HorizontalContinuous => "连续 · 横向",
            ReadingMode::VerticalContinuous => "连续 · 纵向",
        };
        let open = self.mode_menu != ModeMenu::Closed;
        let trigger = button(
            "reading-mode",
            format!("阅读模式，{label}"),
            palette,
            true,
            cx.listener(|shell, _, window, cx| {
                if shell.mode_menu.dismiss() {
                    window.focus(&shell.focus_handle(), cx);
                } else {
                    shell.dropdown.open = None;
                    shell.settings.close_picker();
                    shell.mode_bounds.set(Bounds::default());
                    shell.mode_menu = ModeMenu::Main;
                    window.focus(&shell.mode_focus, cx);
                }
                cx.notify();
            }),
        )
        .aria_expanded(open)
        .h(CONTROL_HEIGHT)
        .px(px(11.))
        .gap(px(8.))
        .text_size(rems(TEXT_CONTROL))
        .whitespace_nowrap()
        .child(label)
        .child(icon(
            if open {
                "M6 15l6-6 6 6"
            } else {
                "M6 9l6 6 6-6"
            },
            palette.muted,
            11.,
        ));
        let root = div()
            .track_focus(&self.mode_focus)
            .flex()
            .flex_none()
            .child(trigger);
        if !open {
            return root;
        }
        let submenu = self.mode_menu == ModeMenu::Continuous;
        let trigger_bounds = Rc::new(Cell::new(Bounds::<Pixels>::default()));
        let side_bounds = Rc::new(Cell::new(Bounds::<Pixels>::default()));
        let trigger_hit = trigger_bounds.clone();
        let side_hit = side_bounds.clone();
        let choice = |value: ReadingMode, selected: bool| {
            button(
                value.as_str(),
                value.label(),
                palette,
                true,
                cx.listener(move |shell, _, window, cx| {
                    shell.mode_menu.dismiss();
                    window.focus(&shell.focus_handle(), cx);
                    match target {
                        Target::Settings => {
                            shell.change_config(cx, |config| config.default_reading_mode = value);
                        }
                        Target::Reader => shell.set_comic_reading_mode(value, cx),
                    }
                }),
            )
            .aria_selected(selected)
            .w_full()
            .h(CONTROL_HEIGHT)
            .rounded_full()
            .px(px(10.))
            .whitespace_nowrap()
            .child(value.label())
        };
        let continuous = button(
            "continuous",
            "连续",
            palette,
            true,
            cx.listener(|shell, _, _, cx| {
                shell.mode_menu = ModeMenu::Continuous;
                cx.notify();
            }),
        )
        .on_hover(cx.listener(|shell, over: &bool, _, cx| {
            if *over && shell.mode_menu == ModeMenu::Main {
                shell.mode_menu = ModeMenu::Continuous;
                cx.notify();
            }
        }))
        .aria_expanded(submenu)
        .aria_selected(mode.is_continuous())
        .w_full()
        .h(CONTROL_HEIGHT)
        .px(px(10.))
        .rounded_full()
        .justify_between()
        .child("连续")
        .child(icon("M9 5l7 7-7 7", palette.ink, 13.));

        let scroll = cx.listener(|shell, _: &ScrollEvent, _, cx| {
            if shell.mode_menu.dismiss() {
                cx.notify();
            }
        });
        let main_bounds = self.mode_bounds.clone();
        let target_bounds = main_bounds.get();
        let panel = popover("reading-mode-menu", palette)
            .w(px(112.))
            .on_mouse_down_out(cx.listener(move |shell, event: &MouseDownEvent, _, cx| {
                if !(trigger_hit.get().contains(&event.position)
                    || submenu && side_hit.get().contains(&event.position))
                {
                    shell.mode_menu.dismiss();
                    cx.notify();
                }
            }))
            .child(
                canvas(
                    |_, _, _| (),
                    move |_, (), window, _| {
                        window.on_mouse_event(move |event: &ScrollEvent, phase, window, cx| {
                            if phase.capture() {
                                scroll(event, window, cx);
                            }
                        });
                    },
                )
                .absolute(),
            )
            .child(
                choice(ReadingMode::HorizontalPaged, !mode.is_continuous()).on_hover(cx.listener(
                    |shell, over: &bool, _, cx| {
                        if *over && shell.mode_menu == ModeMenu::Continuous {
                            shell.mode_menu = ModeMenu::Main;
                            cx.notify();
                        }
                    },
                )),
            )
            .child(continuous)
            .when(submenu && target_bounds.size.width > px(0.), |panel| {
                let side = popover("continuous-menu", palette).w(px(136.)).children(
                    [
                        ReadingMode::HorizontalContinuous,
                        ReadingMode::VerticalContinuous,
                    ]
                    .map(|value| choice(value, mode == value)),
                );
                // Attach to the second row, including the panel padding. GPUI flips
                // the attachment to the left when there is no space on the right.
                panel.child(
                    anchored()
                        .anchor(Anchor::TopLeft)
                        .attach(submenu_target(target_bounds), Anchor::TopRight)
                        .offset(point(px(4.), px(0.)))
                        .snap_to_window_with_margin(px(12.))
                        .child(
                            div()
                                .on_children_prepainted(move |children, _, _| {
                                    if let Some(bounds) = children.first() {
                                        side_bounds.set(*bounds);
                                    }
                                })
                                .child(side),
                        ),
                )
            });
        let right = matches!(target, Target::Reader);
        let menu = anchored()
            .position_mode(AnchoredPositionMode::Local)
            .anchor(if right {
                Anchor::TopRight
            } else {
                Anchor::TopLeft
            })
            .attach(
                Bounds::new(point(px(0.), px(0.)), size(px(0.), CONTROL_HEIGHT)),
                Anchor::BottomLeft,
            )
            .offset(point(px(0.), px(6.)))
            .snap_to_window_with_margin(px(12.))
            .child(
                div()
                    .on_children_prepainted(move |children, window, _| {
                        if let Some(bounds) = children.first()
                            && main_bounds.replace(*bounds) != *bounds
                            && submenu
                        {
                            window.refresh();
                        }
                    })
                    .child(panel),
            );
        root.on_children_prepainted(move |children, _, _| {
            if let Some(bounds) = children.first() {
                trigger_bounds.set(*bounds);
            }
        })
        .child(
            div()
                .absolute()
                .top_0()
                .size_0()
                .when(right, Styled::right_0)
                .when(!right, Styled::left_0)
                .child(deferred(menu)),
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn submenu_uses_both_measured_panel_edges() {
        let panel = Bounds::new(point(px(211.), px(55.)), size(px(118.), px(70.)));
        let target = submenu_target(panel);
        assert_eq!(target.right() + px(4.), px(333.));
        assert_eq!(target.left() - px(4.), px(207.));
        assert_eq!(target.top(), px(83.));
    }
}
