use super::Command;
use crate::{
    router::Route,
    theme::{TEXT_CONTROL, ThemePalette},
    ui::{CONTROL_HEIGHT, button},
    views::{AppShell, input, pages},
};
use gpui::{Div, Window, WindowControlArea, div, prelude::*, px, rems};
use koma_core::{Chapter, ChapterId, ReaderState, ReadingDirection};

// Match the detail view's group identity, including the ungrouped (None) group.
// Scan the original order so interleaved groups need no allocation on each render.
pub(super) fn adjacent_chapters<'a>(
    chapters: &'a [Chapter],
    current: &ChapterId,
) -> [Option<&'a ChapterId>; 2] {
    let Some(index) = chapters.iter().position(|chapter| &chapter.id == current) else {
        return [None, None];
    };
    let same_group = |chapter: &&Chapter| chapter.group == chapters[index].group;
    [
        chapters[..index]
            .iter()
            .rev()
            .find(same_group)
            .map(|c| &c.id),
        chapters[index + 1..].iter().find(same_group).map(|c| &c.id),
    ]
}

pub(super) fn parse_zoom_percent(text: &str) -> Option<f32> {
    let trimmed = text.trim().trim_end_matches('%').trim();
    let percent = trimmed.parse::<f32>().ok()?;
    (percent.is_finite() && percent > 0.)
        .then(|| (percent / 100.).clamp(ReaderState::MIN_ZOOM, ReaderState::MAX_ZOOM))
}

impl AppShell {
    pub(super) fn reader_neighbors(&self) -> [Option<&ChapterId>; 2] {
        match (self.history.current(), &self.detail) {
            (
                Route::Reader {
                    comic_id,
                    chapter_id,
                },
                Some(detail),
            ) if *comic_id == detail.summary.id => adjacent_chapters(&detail.chapters, chapter_id),
            _ => [None, None],
        }
    }

    fn edit_zoom(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(reader) = &self.reader else { return };
        let text = format!("{:.0}", reader.state.zoom() * 100.);
        self.zoom_input.update(cx, |field, cx| {
            field.set_text(text, cx);
            field.focus_and_select_all(window, cx);
        });
        cx.notify();
    }

    fn submit_zoom(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        window.focus(&self.focus_handle(), cx);
        if let Some(zoom) = parse_zoom_percent(&self.zoom_input.read(cx).text) {
            self.reader_command(Command::SetZoom(zoom), window, cx);
        }
        cx.notify();
    }

    pub(in crate::views) fn reader_hud(
        &self,
        palette: ThemePalette,
        window: Option<&Window>,
        cx: &Context<Self>,
    ) -> Div {
        let neighbors = self.reader_neighbors();
        let bar = div()
            .flex()
            .flex_1()
            .min_w_0()
            .h_full()
            .items_center()
            .gap(px(4.))
            .mr(px(6.))
            .text_size(rems(TEXT_CONTROL))
            .child(
                button(
                    "reader-back",
                    "返回",
                    palette,
                    true,
                    cx.listener(|shell, _, window, cx| shell.back(window, cx)),
                )
                .h(CONTROL_HEIGHT)
                .px(px(10.))
                .child("← 返回"),
            )
            .when_some(self.reader.as_ref(), |bar, reader| {
                bar.child(
                    button(
                        "reader-pages",
                        if reader.drawer_open {
                            "关闭页面预览".to_owned()
                        } else {
                            format!("页面预览 {}", reader.page_label())
                        },
                        palette,
                        true,
                        cx.listener(|shell, _, window, cx| shell.toggle_drawer(window, cx)),
                    )
                    .aria_selected(reader.drawer_open)
                    .h(CONTROL_HEIGHT)
                    .px(px(10.))
                    .when(reader.drawer_open, |el| el.bg(palette.hover))
                    .child(if reader.drawer_open {
                        div().child("关闭")
                    } else {
                        pages::mono(&self.settings).child(reader.page_label())
                    }),
                )
                .children(
                    ["上一章", "下一章"].into_iter().zip(neighbors).filter_map(
                        |(label, chapter)| {
                            let chapter = chapter?.clone();
                            Some(
                                button(
                                    label,
                                    label,
                                    palette,
                                    true,
                                    cx.listener(move |shell, _, window, cx| {
                                        if shell.history.replace_chapter(chapter.clone()) {
                                            shell.activate(window, cx);
                                        }
                                    }),
                                )
                                .debug_selector(move || label.into())
                                .h(CONTROL_HEIGHT)
                                .px(px(10.))
                                .child(label),
                            )
                        },
                    ),
                )
            })
            .child(
                div()
                    .flex_1()
                    .h_full()
                    .window_control_area(WindowControlArea::Drag),
            );
        let Some(reader) = &self.reader else {
            return bar;
        };
        let state = &reader.state;
        let mode = reader.mode();
        let picker = self.mode_picker(crate::views::mode_picker::Target::Reader, mode, palette, cx);
        let zoom = |label: &'static str, command| {
            button(
                label,
                label,
                palette,
                true,
                cx.listener(move |shell, _, window, cx| {
                    shell.reader_command(command, window, cx);
                }),
            )
            .h_full()
            .justify_center()
        };
        let editing_zoom = window.is_some_and(|w| self.zoom_input.read(cx).is_focused(w));
        let zoom_width = px(52.);
        let zoom_value = if editing_zoom {
            input::field(&self.zoom_input, "", palette, window, cx, Self::submit_zoom)
                .flex_none()
                .min_w_0()
                .w(zoom_width)
                .justify_center()
                .h_full()
                .px(px(4.))
                .text_size(rems(TEXT_CONTROL))
                .on_mouse_down_out(cx.listener(|shell, _, window, cx| {
                    window.focus(&shell.focus_handle(), cx);
                }))
                .into_any_element()
        } else {
            let percent = format!("{:.0}%", state.zoom() * 100.);
            button(
                "edit-zoom",
                format!("编辑缩放比例，{percent}"),
                palette,
                true,
                cx.listener(|shell, _, window, cx| shell.edit_zoom(window, cx)),
            )
            .h_full()
            .min_w(zoom_width)
            .justify_center()
            .child(pages::mono(&self.settings).child(percent))
            .into_any_element()
        };
        let path = match reader.direction {
            ReadingDirection::Ltr => "M4 4v16 M8 12h13 M15 6l6 6-6 6",
            ReadingDirection::Rtl => "M20 4v16 M16 12H3 M9 6l-6 6 6 6",
        };
        let flip = button(
            "toggle-reading-direction",
            format!("阅读方向：{}", reader.direction.label()),
            palette,
            true,
            cx.listener(|shell, _, window, cx| {
                window.focus(&shell.focus_handle(), cx);
                shell.toggle_direction(cx);
            }),
        )
        .h(CONTROL_HEIGHT)
        .w(CONTROL_HEIGHT)
        .justify_center()
        .debug_selector(|| "direction".into())
        .child(crate::ui::icon(path, palette.ink, 18.));
        bar.child(picker).child(flip).child(
            pages::track()
                .child(zoom("缩小", Command::Out).w(CONTROL_HEIGHT).child("−"))
                .child(zoom_value)
                .child(zoom("放大", Command::In).w(CONTROL_HEIGHT).child("+")),
        )
    }
}
