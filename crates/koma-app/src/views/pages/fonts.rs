use gpui::{App, FocusHandle, ScrollHandle, Window, div, prelude::*, px, rems};

use super::{AppShell, ThemePalette, button, icon};

const PREFERRED_FAMILIES: [&str; 8] = [
    "LXGW Neo XiHei Plus",
    "LXGW Neo ZhiSong Plus",
    "Sarasa Gothic SC",
    "Noto Sans SC",
    "Noto Serif SC",
    "MiSans VF",
    "Microsoft YaHei UI",
    "Segoe UI",
];

fn installed(name: &str, fonts: &[String]) -> bool {
    fonts.iter().any(|f| f.eq_ignore_ascii_case(name))
}

fn label(family: Option<&str>, fonts: &[String]) -> String {
    match family {
        None => "系统默认".to_owned(),
        Some(name) if installed(name, fonts) => name.to_owned(),
        Some(name) => format!("{name}（未安装）"),
    }
}

fn choices<'a>(current: Option<&'a str>, fonts: &[String]) -> Vec<Option<&'a str>> {
    let mut families = vec![None];
    families.extend(
        PREFERRED_FAMILIES
            .into_iter()
            .filter(|name| installed(name, fonts))
            .map(Some),
    );
    if !families.contains(&current) {
        families.push(current);
    }
    families
}

pub(super) fn trigger(
    shell: &AppShell,
    palette: ThemePalette,
    cx: &Context<AppShell>,
) -> impl IntoElement {
    let current = label(
        shell.config.font.ui_family.as_deref(),
        &shell.installed_fonts,
    );
    let open = shell.settings.picker.is_some();
    let chevron = if open {
        "M6 15l6-6 6 6"
    } else {
        "M6 9l6 6 6-6"
    };

    button(
        "font-trigger",
        format!("界面字体，{current}"),
        palette,
        true,
        cx.listener(|shell, _, _, cx| {
            if shell.settings.picker.is_some() {
                shell.settings.close_picker();
            } else {
                shell.settings.picker = Some(FontPicker::new(shell, cx));
                shell.settings.scroll.scroll_to_item(1);
            }
            cx.notify();
        }),
    )
    .track_focus(&shell.settings.font_trigger)
    .aria_expanded(open)
    .min_h(px(34.))
    .min_w_0()
    .flex_shrink_1()
    .px(px(14.))
    .gap(px(10.))
    .bg(palette.surface_subtle)
    .text_size(rems(0.93))
    .child(
        div()
            .min_w_0()
            .truncate()
            .text_ellipsis_middle()
            .child(current),
    )
    .child(icon(chevron, palette.muted, 14.))
}

pub(super) struct FontPicker {
    scroll: ScrollHandle,
    options: Vec<FontOption>,
}

struct FontOption {
    family: Option<String>,
    name: String,
    selected: bool,
    focus: FocusHandle,
}

impl FontPicker {
    fn new(shell: &AppShell, cx: &App) -> Self {
        let current = shell.config.font.ui_family.as_deref();
        let fonts = &shell.installed_fonts;
        let scroll = ScrollHandle::new();
        let options = choices(current, fonts)
            .into_iter()
            .map(|family| FontOption {
                family: family.map(str::to_owned),
                name: label(family, fonts),
                selected: family == current,
                focus: cx.focus_handle().tab_stop(true),
            })
            .collect::<Vec<_>>();
        if let Some(index) = options.iter().position(|option| option.selected) {
            scroll.scroll_to_item(index);
        }
        Self { scroll, options }
    }

    pub(super) fn reveal_focus(&self, window: &Window) -> bool {
        if let Some(index) = self
            .options
            .iter()
            .position(|option| option.focus.is_focused(window))
        {
            self.scroll.scroll_to_item(index);
            return true;
        }
        false
    }

    pub(super) fn panel(&self, palette: ThemePalette, cx: &Context<AppShell>) -> impl IntoElement {
        div()
            .id("font-picker")
            .flex()
            .flex_col()
            .self_end()
            .w(px(320.))
            .max_h(px(180.))
            .rounded(px(14.))
            .border_1()
            .border_color(palette.border)
            .bg(palette.surface_elevated)
            .text_size(rems(0.93))
            .p(px(5.))
            .overflow_y_scroll()
            .track_scroll(&self.scroll)
            .when(self.options.len() > 5, InteractiveElement::occlude)
            .children(self.options.iter().enumerate().map(|(index, option)| {
                let family = option.family.clone();
                button(
                    ("font", index),
                    option.name.clone(),
                    palette,
                    true,
                    cx.listener(move |shell, _, window, cx| {
                        shell.settings.close_picker();
                        window.focus(&shell.settings.font_trigger, cx);
                        shell.change_config(cx, |config| config.font.ui_family.clone_from(&family));
                    }),
                )
                .track_focus(&option.focus)
                .aria_selected(option.selected)
                .min_h(px(32.))
                .px(px(12.))
                .gap(px(8.))
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .truncate()
                        .text_ellipsis_middle()
                        .child(option.name.clone()),
                )
                .when(option.selected, |el| {
                    el.bg(palette.hover)
                        .child(icon("M4 12l5 5L20 6", palette.ink, 15.5))
                })
            }))
    }
}

#[cfg(test)]
mod tests {
    use super::{choices, label};

    #[test]
    fn offers_only_installed_presets_in_preference_order_plus_the_current_font() {
        let fonts = ["Custom", "Microsoft YaHei UI", "Noto Sans SC"].map(str::to_owned);
        let presets = vec![None, Some("Noto Sans SC"), Some("Microsoft YaHei UI")];
        assert_eq!(choices(None, &fonts), presets);
        assert_eq!(choices(Some("Noto Sans SC"), &fonts), presets);
        for current in ["Custom", "Missing", "Segoe UI"] {
            let mut expected = presets.clone();
            expected.push(Some(current));
            assert_eq!(choices(Some(current), &fonts), expected);
        }
        assert_eq!(label(Some("Missing"), &fonts), "Missing（未安装）");
        assert_eq!(label(Some("Custom"), &fonts), "Custom");
        assert_eq!(label(None, &fonts), "系统默认");
    }
}
