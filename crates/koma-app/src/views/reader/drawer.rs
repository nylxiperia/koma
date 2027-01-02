use super::{ReaderView, fitted};
use crate::{
    theme::{TEXT_CONTROL, ThemePalette},
    ui::{CONTROL_HEIGHT, button, uniform_scrollbar},
    views::{AppShell, input, pages},
};
use gpui::{
    BoxShadow, Div, ImageSource, MouseButton, MouseDownEvent, MouseMoveEvent, MouseUpEvent,
    ObjectFit, Pixels, Window, canvas, div, img, prelude::*, px, relative, rems, size,
    uniform_list,
};
use std::ops::Range;

pub(super) const DRAWER_WIDTH: f32 = 224.;

pub(super) fn page_index(text: &str, total: usize) -> Option<usize> {
    let page = text.trim().parse::<usize>().ok()?;
    (page > 0 && total > 0).then(|| page.min(total) - 1)
}

pub(super) fn page_from_fraction(fraction: f32, total: usize) -> usize {
    let last = total.saturating_sub(1);
    ((fraction.clamp(0., 1.) * last as f32).round() as usize).min(last)
}

impl AppShell {
    pub(super) fn toggle_drawer(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(reader) = &mut self.reader else {
            return;
        };
        reader.toggle_drawer();
        if !reader.drawer_open {
            self.media.reader_thumbnails(None, &[], window, cx);
        }
        window.focus(&self.focus_handle(), cx);
        cx.notify();
    }

    fn jump_to_page(&mut self, index: usize, cx: &mut Context<Self>) {
        if let Some(reader) = &mut self.reader {
            reader.jump_to(index);
            self.schedule_progress(cx);
            cx.notify();
        }
    }

    pub(super) fn scrub(&mut self, x: Pixels, cx: &mut Context<Self>) {
        let Some(reader) = &self.reader else { return };
        if !reader.scrubber_dragging {
            return;
        }
        let bounds = reader.scrubber_bounds.get();
        let fraction = f32::from(x - bounds.origin.x) / f32::from(bounds.size.width).max(1.);
        let index = page_from_fraction(fraction, reader.pages.len());
        if index != reader.state.current_page() || reader.fraction > 0. {
            self.jump_to_page(index, cx);
        }
    }

    fn edit_page(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(reader) = &self.reader else { return };
        let text = format!("{:02}", reader.state.current_page() + 1);
        self.page_input.update(cx, |field, cx| {
            field.set_text(text, cx);
            field.focus_and_select_all(window, cx);
        });
        cx.notify();
    }

    fn submit_page(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        window.focus(&self.focus_handle(), cx);
        if let Some(reader) = &self.reader
            && let Some(index) = page_index(&self.page_input.read(cx).text, reader.pages.len())
        {
            self.jump_to_page(index, cx);
        }
        cx.notify();
    }

    fn page_control(
        &self,
        reader: &ReaderView,
        palette: ThemePalette,
        editing: bool,
        window: Option<&Window>,
        cx: &Context<Self>,
    ) -> Div {
        let width = px(46.);
        let row = pages::mono(&self.settings)
            .flex()
            .w_full()
            .items_center()
            .justify_center()
            .h(CONTROL_HEIGHT)
            .gap(px(6.))
            .child(div().child("第"));
        let row = if editing {
            row.child(
                input::field(&self.page_input, "", palette, window, cx, Self::submit_page)
                    .flex_none()
                    .min_w_0()
                    .w(width)
                    .justify_center()
                    .h(CONTROL_HEIGHT)
                    .px(px(4.))
                    .text_size(rems(TEXT_CONTROL))
                    .on_mouse_down_out(cx.listener(|shell, _, window, cx| {
                        window.focus(&shell.focus_handle(), cx);
                    })),
            )
        } else {
            let label = format!("{:02}", reader.state.current_page() + 1);
            row.child(
                button(
                    "edit-page",
                    format!("编辑当前页，第 {label} 页"),
                    palette,
                    true,
                    cx.listener(|shell, _, window, cx| shell.edit_page(window, cx)),
                )
                .h(CONTROL_HEIGHT)
                .w(width)
                .justify_center()
                .child(label),
            )
        };
        row.child(div().child(format!("/ {:02} 页", reader.pages.len())))
    }

    fn scrubber(
        &self,
        reader: &ReaderView,
        palette: ThemePalette,
        editing: bool,
        window: Option<&Window>,
        cx: &Context<Self>,
    ) -> Div {
        let bounds = reader.scrubber_bounds.clone();
        let fraction =
            reader.state.current_page() as f32 / reader.pages.len().saturating_sub(1).max(1) as f32;
        let cancelled = cx.listener(|shell, event: &MouseDownEvent, _, cx| {
            if event.button == MouseButton::Left
                && let Some(reader) = &mut shell.reader
                && reader.scrubber_dragging
            {
                reader.scrubber_dragging = false;
                cx.notify();
            }
        });
        let moved = cx.listener(|shell, event: &MouseMoveEvent, _, cx| {
            shell.scrub(event.position.x, cx);
        });
        let dragging = reader.scrubber_dragging;
        let released = cx.listener(|shell, event: &MouseUpEvent, _, cx| {
            if let Some(reader) = &mut shell.reader
                && reader.scrubber_dragging
            {
                shell.scrub(event.position.x, cx);
                if let Some(reader) = &mut shell.reader {
                    reader.scrubber_dragging = false;
                }
                cx.notify();
            }
        });
        div()
            .flex()
            .flex_col()
            .flex_none()
            .px(px(18.))
            .pt(px(14.))
            .pb(px(8.))
            .child(self.page_control(reader, palette, editing, window, cx))
            .child(
                div()
                    .h(px(24.))
                    .flex()
                    .items_center()
                    .cursor_pointer()
                    .on_mouse_down(
                        MouseButton::Left,
                        cx.listener(|shell, event: &MouseDownEvent, _, cx| {
                            if let Some(reader) = &mut shell.reader {
                                reader.scrubber_dragging = true;
                                shell.scrub(event.position.x, cx);
                                cx.stop_propagation();
                                cx.notify();
                            }
                        }),
                    )
                    .child(
                        div()
                            .w_full()
                            .h(px(3.))
                            .rounded_full()
                            .bg(palette.surface)
                            .child(
                                div()
                                    .h_full()
                                    .w(relative(fraction))
                                    .rounded_full()
                                    .bg(palette.accent),
                            ),
                    )
                    .child(
                        div()
                            .absolute()
                            .left(relative(fraction))
                            .ml(px(-5.))
                            .top(px(7.))
                            .size(px(10.))
                            .rounded_full()
                            .bg(palette.accent),
                    )
                    .child(
                        canvas(
                            move |area, _, _| bounds.set(area),
                            move |_, (), window, _| {
                                if dragging {
                                    window.on_mouse_event(
                                        move |event: &MouseDownEvent, phase, window, cx| {
                                            // Clear any drag whose MouseUp was lost outside the window.
                                            if phase.capture() {
                                                cancelled(event, window, cx);
                                            }
                                        },
                                    );
                                    window.on_mouse_event(
                                        move |event: &MouseMoveEvent, phase, window, cx| {
                                            if phase.capture() && event.dragging() {
                                                moved(event, window, cx);
                                            }
                                        },
                                    );
                                }
                                window.on_mouse_event(
                                    move |event: &MouseUpEvent, phase, window, cx| {
                                        if phase.capture() && event.button == MouseButton::Left {
                                            released(event, window, cx);
                                        }
                                    },
                                );
                            },
                        )
                        .absolute()
                        .size_full(),
                    ),
            )
    }

    pub(super) fn thumbnail(
        &self,
        reader: &ReaderView,
        index: usize,
        palette: ThemePalette,
        cx: &Context<Self>,
    ) -> gpui::Stateful<Div> {
        let current = reader.state.current_page() == index;
        let mut card = div()
            .flex_none()
            .size(px(188.))
            .rounded(px(8.))
            .bg(palette.surface)
            .overflow_hidden()
            .border_2()
            .border_color(if current {
                palette.accent
            } else {
                palette.surface
            });
        if let Some(Ok(page)) = self.media.get_thumb(&reader.pages[index].location) {
            // Tall full-resolution pages may span multiple textures.
            card = if let [tile] = page.tiles.as_slice() {
                card.child(
                    img(ImageSource::Render(tile.clone()))
                        .size_full()
                        .object_fit(ObjectFit::Contain),
                )
            } else {
                let dims = fitted(size(184., 184.), page.width as f32 / page.height as f32, 1.);
                card.flex()
                    .items_center()
                    .justify_center()
                    .child(page.paint(div().w(px(dims.width)).h(px(dims.height)), px(dims.height)))
            };
        }
        button(
            ("reader-thumb", index),
            format!("跳到第 {} 页", index + 1),
            palette,
            true,
            cx.listener(move |shell, _, _, cx| shell.jump_to_page(index, cx)),
        )
        .aria_selected(current)
        .w_full()
        .h(px(224.))
        .rounded(px(10.))
        .flex_col()
        .justify_center()
        .gap(px(4.))
        .child(card)
        .child(
            pages::mono(&self.settings)
                .line_height(px(20.))
                .text_color(if current { palette.ink } else { palette.muted })
                .child(format!("{:02}", index + 1)),
        )
    }

    pub(super) fn reader_drawer(
        &self,
        palette: ThemePalette,
        editing: bool,
        window: Option<&Window>,
        cx: &Context<Self>,
    ) -> Div {
        let Some(reader) = &self.reader else {
            return div();
        };
        let list = uniform_list(
            "reader-thumbs",
            reader.pages.len(),
            cx.processor(move |shell, range: Range<usize>, _, cx| {
                let Some(reader) = &shell.reader else {
                    return Vec::new();
                };
                reader.thumb_range.set(range.clone());
                range
                    .map(|index| shell.thumbnail(reader, index, palette, cx))
                    .collect()
            }),
        )
        .track_scroll(&reader.thumb_scroll)
        .w_full()
        .flex_1()
        .min_h_0();
        div()
            .absolute()
            .top_0()
            .bottom_0()
            .left_0()
            .flex()
            .flex_col()
            .w(px(DRAWER_WIDTH))
            .bg(palette.paper)
            .border_r_1()
            .border_color(palette.rule)
            .shadow(vec![
                BoxShadow::new(px(4.), px(0.), palette.shadow.into()).blur_radius(px(8.)),
            ])
            .occlude()
            .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
            .on_scroll(|_, _, cx| cx.stop_propagation())
            .child(self.scrubber(reader, palette, editing, window, cx))
            .child(list)
            .child(uniform_scrollbar(
                "thumbnail-scrollbar",
                &reader.thumb_scroll,
                palette,
            ))
            // uniform_list also invokes the renderer to measure one row. Only
            // its final, prepainted range represents the visible viewport.
            .on_children_prepainted(cx.processor(|shell, _, window, cx| {
                if let Some(reader) = &mut shell.reader
                    && reader.drawer_open
                {
                    let visible = reader.thumb_range.take();
                    if !reader.request_thumbnails(&visible, shell.media.pipeline_gen) {
                        return;
                    }
                    let overscan = reader.thumbnail_window(&visible);
                    // Request on-screen rows before either margin.
                    let locations = visible
                        .clone()
                        .chain(overscan.filter(|i| !visible.contains(i)))
                        .map(|i| (&reader.pages[i].location, visible.contains(&i)))
                        .collect::<Vec<_>>();
                    shell
                        .media
                        .reader_thumbnails(reader.remote_context(), &locations, window, cx);
                }
            }))
    }
}
