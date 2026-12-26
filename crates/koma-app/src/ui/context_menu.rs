use std::{cell::Cell, rc::Rc};

use gpui::{
    Bounds, MouseButton, MouseDownEvent, Pixels, Point, ScrollEvent, Window, anchored, canvas,
    deferred, div, prelude::*, px,
};

use super::{CONTROL_HEIGHT, button, popover};
use crate::{theme::ThemePalette, views::AppShell};

type Action = dyn Fn(&mut AppShell, &mut Window, &mut Context<AppShell>);

enum Entry {
    Item(&'static str, Option<Rc<Action>>),
    Separator,
}

#[derive(Default)]
pub struct ContextMenu {
    position: Point<Pixels>,
    bounds: Rc<Cell<Bounds<Pixels>>>,
    entries: Vec<Entry>,
}

impl ContextMenu {
    pub fn new(position: Point<Pixels>) -> Self {
        Self {
            position,
            ..Self::default()
        }
    }

    pub fn item(
        mut self,
        label: &'static str,
        action: impl Fn(&mut AppShell, &mut Window, &mut Context<AppShell>) + 'static,
    ) -> Self {
        self.entries.push(Entry::Item(label, Some(Rc::new(action))));
        self
    }

    pub fn disabled_item(mut self, label: &'static str) -> Self {
        self.entries.push(Entry::Item(label, None));
        self
    }

    pub fn separator(mut self) -> Self {
        self.entries.push(Entry::Separator);
        self
    }

    #[cfg(test)]
    pub(crate) fn labels(&self) -> Vec<&'static str> {
        self.entries
            .iter()
            .filter_map(|entry| match entry {
                Entry::Item(label, _) => Some(*label),
                Entry::Separator => None,
            })
            .collect()
    }

    pub fn is_open(&self) -> bool {
        !self.entries.is_empty()
    }

    pub fn contains(&self, position: Point<Pixels>) -> bool {
        self.bounds.get().contains(&position)
    }

    pub fn dismiss(&mut self) -> bool {
        let open = self.is_open();
        self.entries.clear();
        open
    }

    pub fn overlay(&self, palette: ThemePalette, cx: &Context<AppShell>) -> impl IntoElement {
        // Capture wheel events before the underlying view consumes them.
        let scroll = cx.listener(|shell, _: &ScrollEvent, _, cx| {
            if shell.context_menu.dismiss() {
                cx.notify();
            }
        });
        let panel = popover("context-menu", palette)
            .min_w(px(176.))
            .on_mouse_down_out(cx.listener(|shell, _, _, cx| {
                shell.context_menu.dismiss();
                cx.notify();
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
            .children(self.entries.iter().enumerate().map(|(i, entry)| {
                match entry {
                    Entry::Separator => div()
                        .mx(px(8.))
                        .my(px(4.))
                        .h(px(1.))
                        .bg(palette.rule)
                        .into_any_element(),
                    Entry::Item(label, action) => {
                        let enabled = action.is_some();
                        let action = action.clone();
                        button(
                            ("context-action", i),
                            *label,
                            palette,
                            enabled,
                            cx.listener(move |shell, _, window, cx| {
                                cx.stop_propagation();
                                window.focus(&shell.focus_handle(), cx);
                                if let Some(action) = &action {
                                    action(shell, window, cx);
                                }
                                shell.context_menu.dismiss();
                                cx.notify();
                            }),
                        )
                        .w_full()
                        .h(CONTROL_HEIGHT)
                        .px(px(10.))
                        .rounded_full()
                        .whitespace_nowrap()
                        .child(*label)
                        .into_any_element()
                    }
                }
            }));
        let bounds = self.bounds.clone();
        let measured = div()
            .on_children_prepainted(move |children, _, _| {
                if let Some(panel) = children.first() {
                    bounds.set(*panel);
                }
            })
            .child(panel);
        deferred(
            anchored()
                .position(self.position)
                .snap_to_window_with_margin(px(10.))
                .child(measured),
        )
        .with_priority(2)
    }
}

/// Build actions only on right-click. The innermost target wins over its canvas.
pub trait ContextMenuExt: InteractiveElement {
    fn context_menu(
        self,
        cx: &Context<AppShell>,
        build: impl Fn(&AppShell, Point<Pixels>) -> ContextMenu + 'static,
    ) -> Self {
        self.on_mouse_down(
            MouseButton::Right,
            cx.listener(move |shell, event: &MouseDownEvent, window, cx| {
                cx.stop_propagation();
                window.focus(&shell.focus_handle(), cx);
                shell.context_menu = build(shell, event.position);
                cx.notify();
            }),
        )
    }
}

impl<T: InteractiveElement> ContextMenuExt for T {}

#[cfg(test)]
mod tests {
    use super::*;
    use gpui::point;

    #[test]
    fn dismissal_clears_all_actions_and_is_idempotent() {
        let mut menu = ContextMenu::default();
        assert!(!menu.dismiss());
        let position = point(px(42.), px(80.));
        menu = ContextMenu::new(position)
            .item("first", |_, _, _| {})
            .separator()
            .item("second", |_, _, _| {});
        assert!(menu.is_open());
        assert_eq!(menu.position, position);
        menu.bounds.set(Bounds::new(
            point(px(10.), px(20.)),
            gpui::size(px(100.), px(70.)),
        ));
        assert!(menu.contains(position));
        assert!(!menu.contains(point(px(120.), px(80.))));
        assert!(menu.dismiss());
        assert!(!menu.is_open());
        assert!(!menu.dismiss());
    }
}
