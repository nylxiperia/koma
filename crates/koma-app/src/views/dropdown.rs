use super::{AppShell, dialogs::Dialog, pages, shell::ActivePopover};
use crate::{
    sources::SourceInfo,
    theme::{TEXT_CONTROL, ThemePalette},
    ui::{CONTROL_HEIGHT, ContextMenu, button, icon, popover, scrollbar},
};
use gpui::{
    Anchor, AnchoredPositionMode, Bounds, Div, MouseButton, Pixels, anchored, deferred, div, point,
    prelude::*, px, rems, size,
};
use koma_core::{FavoriteFolder, SourceId, ThemeStyle};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum DropdownKind {
    Source,
    Folder,
    Catalog,
    Style,
}

impl ActivePopover {
    fn toggle_dropdown(&mut self, kind: DropdownKind) {
        *self = if matches!(self, Self::Dropdown(open) if *open == kind) {
            Self::Closed
        } else {
            Self::Dropdown(kind)
        };
    }
}

#[derive(Clone, PartialEq, Eq)]
enum Choice {
    Source(Option<SourceId>),
    Folder(SourceId, FavoriteFolder),
    Catalog(Option<String>),
    Style(ThemeStyle),
}

impl Choice {
    fn catalog_menu(&self, name: &str, position: gpui::Point<Pixels>) -> Option<ContextMenu> {
        let Self::Catalog(Some(id)) = self else {
            return None;
        };
        if id == "local" {
            return None;
        }
        let id = id.clone();
        let name = name.to_owned();
        Some(
            ContextMenu::new(position).item("卸载", move |shell, _, cx| {
                // open_dialog dismisses both the dropdown and the context menu.
                shell.open_dialog(
                    Dialog::DeleteCatalog {
                        id: id.clone(),
                        name: name.clone(),
                    },
                    cx,
                );
            }),
        )
    }

    fn folder_dialog(&self, can_delete_folder: bool) -> Option<Dialog> {
        match self {
            Self::Folder(source, folder) if can_delete_folder => Some(Dialog::DeleteFolder {
                source: source.clone(),
                folder: folder.clone(),
            }),
            _ => None,
        }
    }

    fn kind(&self) -> DropdownKind {
        match self {
            Self::Source(_) => DropdownKind::Source,
            Self::Folder(..) => DropdownKind::Folder,
            Self::Style(_) => DropdownKind::Style,
            Self::Catalog(_) => DropdownKind::Catalog,
        }
    }
}

impl AppShell {
    pub(super) fn folder_picker(
        &self,
        info: &SourceInfo,
        folder: &FavoriteFolder,
        palette: ThemePalette,
        cx: &Context<Self>,
    ) -> Div {
        self.dropdown_view(
            &Choice::Folder(info.descriptor.id.clone(), folder.clone()),
            folder.name.clone(),
            palette,
            cx,
        )
    }

    pub(super) fn create_folder_button(
        &self,
        source: SourceId,
        palette: ThemePalette,
        cx: &Context<Self>,
    ) -> gpui::Stateful<Div> {
        button(
            "create-folder",
            "+ 新建收藏夹",
            palette,
            self.explore.mutation.is_none(),
            cx.listener(move |shell, _, _, cx| {
                shell.create_folder_dialog(source.clone(), None, cx);
            }),
        )
        .h(CONTROL_HEIGHT)
        .px(px(10.))
        .text_size(rems(TEXT_CONTROL))
        .child("+ 新建收藏夹")
    }

    pub(super) fn source_picker(&self, palette: ThemePalette, cx: &Context<Self>) -> Div {
        self.dropdown_view(
            &Choice::Source(self.explore.active.clone()),
            self.explore
                .info()
                .map_or_else(|| "加载中…".into(), |info| info.descriptor.name.clone()),
            palette,
            cx,
        )
    }

    pub(super) fn catalog_picker(&self, palette: ThemePalette, cx: &Context<Self>) -> Div {
        let active = self.active_remote_catalog().map(|c| c.id.clone());
        let label = self
            .active_remote_catalog()
            .map_or("本地导入", |c| c.name.as_str());
        self.dropdown_view(
            &Choice::Catalog(active.or_else(|| Some("local".into()))),
            label.to_owned(),
            palette,
            cx,
        )
    }

    pub(super) fn style_picker(&self, palette: ThemePalette, cx: &Context<Self>) -> Div {
        let style = self.config.theme_style;
        self.dropdown_view(&Choice::Style(style), style.label().into(), palette, cx)
    }

    fn choices(&self, selected: &Choice) -> Vec<(Choice, String)> {
        match selected {
            Choice::Source(_) => self
                .explore
                .installed
                .iter()
                .filter(|r| r.id != SourceId::local() && self.explore.loaded.contains_key(&r.id))
                .map(|r| (Choice::Source(Some(r.id.clone())), r.name.clone()))
                .collect(),
            Choice::Folder(source, _) => self
                .gallery
                .remote_folders
                .iter()
                .map(|f| (Choice::Folder(source.clone(), f.clone()), f.name.clone()))
                .collect(),
            Choice::Style(_) => ThemeStyle::ALL
                .into_iter()
                .map(|s| (Choice::Style(s), s.label().into()))
                .collect(),
            Choice::Catalog(_) => {
                let mut rows: Vec<_> = self
                    .config
                    .custom_catalogs
                    .iter()
                    .map(|c| (Choice::Catalog(Some(c.id.clone())), c.name.clone()))
                    .collect();
                rows.push((Choice::Catalog(Some("local".into())), "本地导入".into()));
                rows
            }
        }
    }

    fn choose(&mut self, choice: Choice, cx: &mut Context<Self>) {
        match choice {
            Choice::Style(style) => self.change_config(cx, |cfg| cfg.theme_style = style),
            Choice::Source(Some(id)) => self.select_source(Some(id), cx),
            Choice::Source(None) => cx.notify(),
            Choice::Folder(source, folder) => self.select_folder(source, folder.id, cx),
            Choice::Catalog(id) => {
                self.change_config(cx, |cfg| cfg.active_catalog = id);
                self.show_catalog(cx);
            }
        }
    }

    fn dropdown_view(
        &self,
        current: &Choice,
        label: String,
        palette: ThemePalette,
        cx: &Context<Self>,
    ) -> Div {
        let scroll = &self.dropdown_scroll;
        let kind = current.kind();
        let open = matches!(self.popover, ActivePopover::Dropdown(current) if current == kind);
        let chevron = if open {
            "M6 15l6-6 6 6"
        } else {
            "M6 9l6 6 6-6"
        };
        let trigger_id = match kind {
            DropdownKind::Source => "source-picker",
            DropdownKind::Folder => "folder-picker",
            DropdownKind::Catalog => "catalog-picker",
            DropdownKind::Style => "style-picker",
        };
        let trigger = button(
            trigger_id,
            label.clone(),
            palette,
            true,
            cx.listener(move |shell, _, _, cx| {
                shell.popover.toggle_dropdown(kind);
                shell.dropdown_scroll.set_offset(point(px(0.), px(0.)));
                cx.notify();
            }),
        )
        .debug_selector(move || trigger_id.into())
        .aria_expanded(open)
        .h(CONTROL_HEIGHT)
        .px(px(11.))
        .gap(pages::HEADER_GAP)
        .min_w_0()
        .flex_shrink_1()
        .max_w(px(220.))
        .text_size(rems(TEXT_CONTROL))
        .child(div().min_w_0().truncate().child(label))
        .child(icon(chevron, palette.muted, 11.));
        div().flex().min_w_0().child(trigger).when(open, |el| {
            let folders = match current {
                Choice::Folder(id, _) => self
                    .explore
                    .loaded
                    .get(id)
                    .map(|info| (id, info.descriptor.capabilities)),
                _ => None,
            };
            let create = folders.filter(|(_, caps)| caps.favorites_can_add_folder);
            let can_delete = folders.is_some_and(|(_, caps)| caps.favorites_can_delete_folder);
            let rows = self
                .choices(current)
                .into_iter()
                .enumerate()
                .map(|(i, (choice, name))| {
                    let selected = *current == choice;
                    let target = choice.clone();
                    let remove_name = name.clone();
                    button(
                        ("source-choice", i),
                        name.clone(),
                        palette,
                        true,
                        cx.listener(move |shell, _, window, cx| {
                            window.focus(&shell.focus_handle(), cx);
                            shell.close_popovers();
                            if selected {
                                cx.notify();
                            } else {
                                shell.choose(choice.clone(), cx);
                            }
                        }),
                    )
                    .on_mouse_down(
                        MouseButton::Right,
                        cx.listener(move |shell, event: &gpui::MouseDownEvent, _, cx| {
                            if let Some(menu) = target.catalog_menu(&remove_name, event.position) {
                                cx.stop_propagation();
                                if matches!(
                                    shell.popover,
                                    ActivePopover::Dropdown(DropdownKind::Catalog)
                                ) {
                                    shell.context_menu = menu;
                                }
                                cx.notify();
                            } else if let Some(dialog) = target.folder_dialog(can_delete) {
                                cx.stop_propagation();
                                shell.open_dialog(dialog, cx);
                            }
                        }),
                    )
                    .aria_selected(selected)
                    .rounded_full()
                    .w_full()
                    .h(CONTROL_HEIGHT)
                    .px(px(10.))
                    .child(div().flex_1().min_w_0().truncate().child(name))
                });
            let panel = popover("source-popover", palette)
                .w(px(if matches!(current, Choice::Style(_)) {
                    156.
                } else {
                    224.
                }))
                .child(
                    div()
                        .id("source-choices")
                        .track_scroll(scroll)
                        .flex()
                        .flex_col()
                        .max_h(px(240.))
                        .overflow_y_scroll()
                        .children(rows)
                        .when_some(create, |list, (source, _)| {
                            list.child(
                                div()
                                    .flex_none()
                                    .h(px(1.))
                                    .mx(px(10.))
                                    .my(px(4.))
                                    .bg(palette.rule),
                            )
                            .child(
                                self.create_folder_button(source.clone(), palette, cx)
                                    .w_full(),
                            )
                        }),
                )
                .child(scrollbar("source-picker-scrollbar", scroll, palette));
            let menu = anchored()
                .position_mode(AnchoredPositionMode::Local)
                .anchor(Anchor::TopLeft)
                .attach(
                    Bounds::new(point(px(0.), px(0.)), size(px(0.), CONTROL_HEIGHT)),
                    Anchor::BottomLeft,
                )
                .offset(point(px(0.), px(6.)))
                .snap_to_window_with_margin(px(12.))
                .child(panel);
            el.child(
                div()
                    .absolute()
                    .top_0()
                    .left_0()
                    .size_0()
                    .child(deferred(menu).with_priority(1)),
            )
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn folder_deletion_requires_support_and_targets_the_clicked_folder() {
        let folder = FavoriteFolder {
            id: "42".into(),
            name: "Books".into(),
        };
        let source = SourceId("example".into());
        let choice = Choice::Folder(source.clone(), folder.clone());
        assert!(choice.folder_dialog(false).is_none());
        assert!(matches!(choice.folder_dialog(true),
            Some(Dialog::DeleteFolder { source: src, folder: target }) if src == source && target == folder));
    }

    #[test]
    fn only_removable_catalogs_offer_uninstall() -> anyhow::Result<()> {
        let position = point(px(120.), px(35.));
        for id in [None, Some("local".into())] {
            assert!(
                Choice::Catalog(id)
                    .catalog_menu("本地导入", position)
                    .is_none()
            );
        }
        let menu = Choice::Catalog(Some("custom".into()))
            .catalog_menu("示例", position)
            .ok_or_else(|| anyhow::anyhow!("missing catalog menu"))?;
        assert_eq!(menu.labels(), ["卸载"]);
        Ok(())
    }

    #[test]
    fn only_one_picker_can_be_open_and_reclicking_closes_it() {
        let mut dropdown = ActivePopover::default();
        for kind in [
            DropdownKind::Source,
            DropdownKind::Folder,
            DropdownKind::Source,
            DropdownKind::Catalog,
            DropdownKind::Style,
        ] {
            dropdown.toggle_dropdown(kind);
            assert!(matches!(dropdown, ActivePopover::Dropdown(current) if current == kind));
        }
        dropdown.toggle_dropdown(DropdownKind::Style);
        assert!(!dropdown.is_open());
    }
}
