use super::AppShell;
use crate::theme::{TEXT_BODY, ThemePalette};
use gpui::{
    Bounds, Div, ElementInputHandler, Entity, EntityInputHandler, FocusHandle, KeyDownEvent,
    MouseButton, Pixels, Point, Rgba, Task, UTF16Selection, Window, canvas, div, prelude::*, px,
    rems,
};
use std::{cell::Cell, ops::Range, rc::Rc, time::Duration};

/// Shared blinking caret view isolating blink state from `Input` observers.
pub(super) struct Caret {
    visible: bool,
    color: Rc<Cell<Rgba>>,
    height_px: Option<f32>,
    rounded: bool,
}

impl Caret {
    pub(super) fn new(
        height_px: Option<f32>,
        rounded: bool,
        cx: &mut impl gpui::AppContext,
    ) -> (Entity<Self>, Rc<Cell<Rgba>>) {
        let color = Rc::new(Cell::new(Rgba::default()));
        let shared = color.clone();
        let entity = cx.new(|_| Self {
            visible: true,
            color,
            height_px,
            rounded,
        });
        (entity, shared)
    }

    pub(super) fn set_visible(&mut self, visible: bool, cx: &mut Context<Self>) {
        if self.visible != visible {
            self.visible = visible;
            cx.notify();
        }
    }

    pub(super) fn toggle(&mut self, cx: &mut Context<Self>) {
        self.visible = !self.visible;
        cx.notify();
    }
}

impl Render for Caret {
    fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
        let base = div()
            .flex_none()
            .w(px(1.5))
            .bg(self.color.get())
            .when(self.rounded, Styled::rounded_full)
            .when(!self.visible, |el| el.opacity(0.));
        match self.height_px {
            Some(height) => base.h(px(height)),
            None => base.h(rems(TEXT_BODY)),
        }
    }
}

pub(super) struct Input {
    pub text: String,
    pub edit_gen: u64,
    masked: bool,
    focus: FocusHandle,
    marked: Option<Range<usize>>,
    selection: Range<usize>,
    caret: Entity<Caret>,
    caret_color: Rc<Cell<Rgba>>,
    blink: Option<Task<()>>,
    blur: Option<gpui::Subscription>,
    focus_listener: Option<gpui::Subscription>,
}

impl Input {
    pub fn new(text: String, cx: &mut Context<AppShell>) -> Entity<Self> {
        Self::build(text, false, cx)
    }

    pub fn password(text: String, cx: &mut Context<AppShell>) -> Entity<Self> {
        Self::build(text, true, cx)
    }

    fn build(text: String, masked: bool, cx: &mut Context<AppShell>) -> Entity<Self> {
        let input = Self::create(text, masked, false, cx);
        cx.observe(&input, |_, _, cx| cx.notify()).detach();
        input
    }

    pub(super) fn font_search(cx: &mut gpui::App) -> Entity<Self> {
        Self::create(String::new(), false, true, cx)
    }

    fn create(text: String, masked: bool, compact: bool, cx: &mut gpui::App) -> Entity<Self> {
        let end = text.encode_utf16().count();
        let (caret, caret_color) = Caret::new(compact.then_some(14.), compact, cx);
        cx.new(|cx| Self {
            text,
            edit_gen: 0,
            masked,
            focus: cx.focus_handle().tab_stop(true),
            marked: None,
            selection: end..end,
            caret,
            caret_color,
            blink: None,
            blur: None,
            focus_listener: None,
        })
    }

    pub(super) fn is_focused(&self, window: &Window) -> bool {
        self.focus.is_focused(window)
    }

    #[cfg(test)]
    pub(super) fn blinking(&self) -> bool {
        self.blink.is_some()
    }

    pub(super) fn composing(&self) -> bool {
        self.marked.is_some()
    }

    pub(super) fn focus_and_select_all(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.selection = 0..self.text.encode_utf16().count();
        self.focus(window, cx);
        window.notify_text_input_changed(&self.focus);
    }

    pub(super) fn clear(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.focus(window, cx);
        let len = self.text.encode_utf16().count();
        self.marked = None;
        self.replace(Some(0..len), "", false, None, cx);
        window.notify_text_input_changed(&self.focus);
    }

    fn show_caret(&self, visible: bool, cx: &mut Context<Self>) {
        self.caret
            .update(cx, |caret, cx| caret.set_visible(visible, cx));
    }

    fn start_blink(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.show_caret(true, cx);
        if self.blink.is_none() {
            let caret = self.caret.downgrade();
            self.blink = Some(cx.spawn(async move |_, cx| {
                loop {
                    cx.background_executor()
                        .timer(Duration::from_millis(530))
                        .await;
                    if caret.update(cx, Caret::toggle).is_err() {
                        break;
                    }
                }
            }));
            self.blur = Some(cx.on_blur(&self.focus, window, |input, _, cx| {
                input.blink = None;
                input.marked = None;
                input.show_caret(false, cx);
                cx.notify();
            }));
        }
        cx.notify();
    }

    pub(super) fn focus(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        window.focus(&self.focus, cx);
        self.start_blink(window, cx);
    }

    pub(super) fn replace(
        &mut self,
        range: Option<Range<usize>>,
        text: &str,
        mark: bool,
        selection: Option<Range<usize>>,
        cx: &mut Context<Self>,
    ) {
        let mut units: Vec<_> = self.text.encode_utf16().collect();
        let range = range
            .or_else(|| self.marked.clone())
            .unwrap_or_else(|| self.selection.clone());
        if units.get(range.clone()).is_none() {
            return;
        }
        let text: String = text.chars().filter(|c| !c.is_control()).collect();
        if text.is_empty() && range.is_empty() {
            return;
        }
        let start = range.start;
        let len = text.encode_utf16().count();
        units.splice(range, text.encode_utf16());
        self.text = String::from_utf16_lossy(&units);
        self.edit_gen += 1;
        self.marked = (mark && len > 0).then_some(start..start + len);
        let selected = selection
            .filter(|s| s.start <= s.end && s.end <= len)
            .unwrap_or(len..len);
        self.selection = start + selected.start..start + selected.end;
        self.show_caret(true, cx);
        cx.notify();
    }

    pub(super) fn sync_saved(&mut self, submitted_gen: u64, text: String, cx: &mut Context<Self>) {
        if self.edit_gen == submitted_gen {
            self.set_text(text, cx);
        }
    }

    pub(super) fn set_text(&mut self, text: String, cx: &mut Context<Self>) {
        if self.text != text {
            let end = text.encode_utf16().count();
            self.text = text;
            self.selection = end..end;
            self.marked = None;
            cx.notify();
        }
    }

    fn key(&mut self, event: &KeyDownEvent, window: &Window, cx: &mut Context<Self>) {
        let key = event.keystroke.key.as_str();
        let start = self.selection.start;
        let end = self.selection.end;
        let len = self.text.encode_utf16().count();
        let prev = self.text.encode_utf16().take(start).collect::<Vec<_>>();
        let prev = start
            - String::from_utf16_lossy(&prev)
                .chars()
                .next_back()
                .map_or(0, char::len_utf16);
        let next = end
            + char::decode_utf16(self.text.encode_utf16().skip(end))
                .next()
                .and_then(Result::ok)
                .map_or(0, char::len_utf16);
        match key {
            "a" if event.keystroke.modifiers.control => self.selection = 0..len,
            "v" if event.keystroke.modifiers.control => {
                if let Some(text) = cx.read_from_clipboard().and_then(|v| v.text()) {
                    self.replace(None, &text, false, None, cx);
                }
            }
            "left" | "right" | "home" | "end" => {
                let pos = match key {
                    "home" => 0,
                    "end" => len,
                    "left" if start == end => prev,
                    "left" => start,
                    _ if start == end => next,
                    _ => end,
                };
                self.selection = pos..pos;
            }
            "delete" | "backspace" => {
                let range = if start != end {
                    start..end
                } else if key == "delete" {
                    end..next
                } else {
                    prev..start
                };
                self.replace(Some(range), "", false, None, cx);
            }
            _ => return,
        }
        self.show_caret(true, cx);
        window.notify_text_input_changed(&self.focus);
        cx.stop_propagation();
        cx.notify();
    }
}

// Windows reports AltGr as Control+Alt. Let the platform deliver its text.
fn field_key(key: &gpui::Keystroke) -> Option<&str> {
    (!(key.modifiers.control && key.modifiers.alt)).then_some(key.key.as_str())
}

pub(super) fn field(
    input: &Entity<Input>,
    placeholder: &'static str,
    palette: ThemePalette,
    window: Option<&Window>,
    cx: &Context<AppShell>,
    submit: impl Fn(&mut AppShell, &mut Window, &mut Context<AppShell>) + 'static,
) -> Div {
    let value = input.read(cx);
    let focus = value.focus.clone();
    let focused = window.map_or_else(|| value.blink.is_some(), |w| focus.is_focused(w));
    value.caret_color.set(palette.ink);
    let caret = value.caret.clone();
    let (left, right) = if value.text.is_empty() {
        (String::new(), String::new())
    } else {
        let units: Vec<_> = value.text.encode_utf16().collect();
        let split = value.selection.end.min(units.len());
        if value.masked {
            let left_chars = String::from_utf16_lossy(&units[..split]).chars().count();
            let right_chars = String::from_utf16_lossy(&units[split..]).chars().count();
            ("•".repeat(left_chars), "•".repeat(right_chars))
        } else {
            (
                String::from_utf16_lossy(&units[..split]),
                String::from_utf16_lossy(&units[split..]),
            )
        }
    };
    let key = input.clone();
    let click = input.clone();
    div()
        .flex()
        .flex_1()
        .min_w(px(90.))
        .items_center()
        .rounded_full()
        .h(px(30.))
        .px(px(12.))
        .text_size(rems(TEXT_BODY))
        .bg(palette.surface)
        .border_1()
        .border_color(if focused {
            palette.rule_strong
        } else {
            palette.surface
        })
        .track_focus(&focus)
        .cursor_text()
        .on_mouse_down(MouseButton::Left, move |_, window, cx| {
            click.update(cx, |input, cx| input.focus(window, cx));
        })
        .on_key_down(cx.listener(move |shell, event: &KeyDownEvent, window, cx| {
            let Some(name) = field_key(&event.keystroke) else {
                return;
            };
            if name == "enter" {
                if key.read(cx).marked.is_none() {
                    submit(shell, window, cx);
                    cx.stop_propagation();
                }
            } else if name == "escape" {
                if key.read(cx).composing() {
                    key.update(cx, |input, cx| {
                        input.marked = None;
                        window.notify_text_input_changed(&input.focus);
                        cx.notify();
                    });
                } else {
                    window.focus(&shell.focus_handle(), cx);
                }
                cx.stop_propagation();
            } else {
                key.update(cx, |input, cx| input.key(event, window, cx));
            }
        }))
        .child(input.clone())
        .when(!left.is_empty(), |el| {
            el.child(
                div()
                    .min_w_0()
                    .truncate()
                    .text_ellipsis_middle()
                    .when(focused && !value.selection.is_empty(), |el| {
                        el.bg(palette.rule_strong)
                    })
                    .child(left),
            )
        })
        .when(focused, |el| el.child(caret))
        .when(value.text.is_empty() && !focused, |el| {
            el.child(
                div()
                    .truncate()
                    .text_color(palette.muted)
                    .child(placeholder),
            )
        })
        .when(!right.is_empty(), |el| {
            el.child(div().min_w_0().truncate().child(right))
        })
}

impl Render for Input {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        if self.focus_listener.is_none() {
            self.focus_listener = Some(cx.on_focus(&self.focus, window, Self::start_blink));
            if self.is_focused(window) && self.blink.is_none() {
                self.start_blink(window, cx);
            }
        }
        let focus = self.focus.clone();
        let entity = cx.entity();
        canvas(
            |_, _, _| (),
            move |bounds, (), window, cx| {
                window.handle_input(&focus, ElementInputHandler::new(bounds, entity), cx);
            },
        )
        .absolute()
        .size_full()
    }
}

impl EntityInputHandler for Input {
    fn text_for_range(
        &mut self,
        range: Range<usize>,
        _: &mut Option<Range<usize>>,
        _: &mut Window,
        _: &mut Context<Self>,
    ) -> Option<String> {
        let units: Vec<_> = self.text.encode_utf16().collect();
        Some(String::from_utf16_lossy(units.get(range)?))
    }
    fn selected_text_range(
        &mut self,
        _: bool,
        _: &mut Window,
        _: &mut Context<Self>,
    ) -> Option<UTF16Selection> {
        Some(UTF16Selection {
            range: self.selection.clone(),
            reversed: false,
        })
    }
    fn marked_text_range(&self, _: &mut Window, _: &mut Context<Self>) -> Option<Range<usize>> {
        self.marked.clone()
    }
    fn unmark_text(&mut self, _: &mut Window, _: &mut Context<Self>) {
        self.marked = None;
    }
    fn replace_text_in_range(
        &mut self,
        range: Option<Range<usize>>,
        text: &str,
        _: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.replace(range, text, false, None, cx);
    }
    fn replace_and_mark_text_in_range(
        &mut self,
        range: Option<Range<usize>>,
        text: &str,
        selection: Option<Range<usize>>,
        _: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.replace(range, text, true, selection, cx);
    }
    fn bounds_for_range(
        &mut self,
        _: Range<usize>,
        bounds: Bounds<Pixels>,
        _: &mut Window,
        _: &mut Context<Self>,
    ) -> Option<Bounds<Pixels>> {
        Some(bounds)
    }
    fn character_index_for_point(
        &mut self,
        _: Point<Pixels>,
        _: &mut Window,
        _: &mut Context<Self>,
    ) -> Option<usize> {
        Some(self.selection.end)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn altgr_bypasses_field_shortcuts() -> anyhow::Result<()> {
        for key in [
            "ctrl-alt-a",
            "ctrl-alt-v",
            "ctrl-alt-c",
            "ctrl-alt-x",
            "ctrl-alt-backspace",
        ] {
            assert_eq!(field_key(&gpui::Keystroke::parse(key)?), None);
        }
        assert_eq!(field_key(&gpui::Keystroke::parse("ctrl-a")?), Some("a"));
        assert_eq!(field_key(&gpui::Keystroke::parse("ctrl-v")?), Some("v"));
        Ok(())
    }
}
