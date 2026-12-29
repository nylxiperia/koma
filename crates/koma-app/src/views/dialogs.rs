use super::{
    AppShell,
    input::{self, Input},
    pages,
};
use crate::{
    router::Route,
    sources::Change,
    theme::ThemePalette,
    ui::{CONTROL_HEIGHT, Modal, button, primary_button},
};
use gpui::{Div, Entity, FocusHandle, Window, div, prelude::*, px};
use koma_core::{AppConfig, CatalogSource, ComicId, FavoriteFolder, SourceId};

pub(super) enum Dialog {
    ClearHistory,
    Import {
        name: Entity<Input>,
        url: Entity<Input>,
    },
    Replace {
        existing: String,
        incoming: String,
        change: Box<Change>,
    },
    DeleteCatalog {
        id: String,
        name: String,
    },
    Create {
        source: SourceId,
        name: Entity<Input>,
        pending: Option<ComicId>,
    },
    Choose {
        comic: ComicId,
        folders: Vec<FavoriteFolder>,
        can_create: bool,
    },
    DeleteFolder {
        source: SourceId,
        folder: FavoriteFolder,
    },
}

impl Dialog {
    fn source_id(&self) -> Option<&SourceId> {
        match self {
            Self::Create { source, .. } | Self::DeleteFolder { source, .. } => Some(source),
            Self::Choose { comic, .. } => Some(&comic.source_id),
            Self::Replace { change, .. } => match change.as_ref() {
                Change::Replace { source_id, .. } => Some(source_id),
                Change::ConfirmUpdate { record, .. } => Some(&record.id),
                _ => None,
            },
            Self::ClearHistory | Self::Import { .. } | Self::DeleteCatalog { .. } => None,
        }
    }
}

#[derive(Default)]
pub(super) struct DialogHost {
    pub(super) generation: u64,
    active: Option<ActiveDialog>,
}

struct ActiveDialog {
    dialog: Dialog,
    epoch: Option<i64>,
    needs_focus: bool,
    folders: Vec<FocusHandle>,
    create: Option<FocusHandle>,
    cancel: FocusHandle,
    confirm: Option<FocusHandle>,
}

impl DialogHost {
    pub(super) fn current(&self) -> Option<&Dialog> {
        self.active.as_ref().map(|active| &active.dialog)
    }

    pub(super) fn take_focus_request(&mut self) -> bool {
        self.active
            .as_mut()
            .is_some_and(|active| std::mem::take(&mut active.needs_focus))
    }

    pub(super) fn clear(&mut self) -> Option<Dialog> {
        self.generation += 1;
        self.active.take().map(|active| active.dialog)
    }
}

enum DialogStop<'a> {
    Field(&'a Entity<Input>),
    Button(&'a FocusHandle),
}

impl AppShell {
    pub(super) fn invalidate_source_dialog(&mut self, id: &SourceId) {
        if self.dialog.current().and_then(Dialog::source_id) == Some(id) {
            self.dialog.clear();
        }
    }

    fn dialog_current(&self, generation: u64) -> bool {
        let Some(active) = &self.dialog.active else {
            return false;
        };
        let dialog = &active.dialog;
        generation == self.dialog.generation
            && dialog.source_id().is_none_or(|id| {
                self.explore.mutation.is_none()
                    && self
                        .sources
                        .as_ref()
                        .is_some_and(|m| Some(m.cache_generation(id)) == active.epoch)
                    && if matches!(dialog, Dialog::Replace { .. }) {
                        self.history.current() == &Route::Settings
                            && self.explore.installed.iter().any(|r| &r.id == id)
                    } else {
                        self.can_sync_source_favorites(id)
                    }
            })
    }

    pub(super) fn open_dialog(&mut self, dialog: Dialog, cx: &mut Context<Self>) {
        self.close_popovers();
        self.dialog.clear();
        let epoch = dialog
            .source_id()
            .and_then(|id| self.sources.as_ref().map(|m| m.cache_generation(id)));
        let button = || cx.focus_handle().tab_stop(true);
        let (folders, create, confirm) = match &dialog {
            Dialog::Choose {
                folders,
                can_create,
                ..
            } => (
                folders.iter().map(|_| button()).collect(),
                can_create.then(button),
                None,
            ),
            _ => (Vec::new(), None, Some(button())),
        };
        self.dialog.active = Some(ActiveDialog {
            dialog,
            epoch,
            needs_focus: true,
            folders,
            create,
            cancel: button(),
            confirm,
        });
        cx.notify();
    }

    pub(super) fn dismiss_dialog(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.dialog.clear();
        window.focus(&self.focus_handle(), cx);
        cx.notify();
    }

    fn dialog_stops(active: &ActiveDialog) -> Vec<DialogStop<'_>> {
        let fields: &[&Entity<Input>] = match &active.dialog {
            Dialog::Import { name, url } => &[name, url],
            Dialog::Create { name, .. } => &[name],
            _ => &[],
        };
        let buttons = active
            .folders
            .iter()
            .chain(&active.create)
            .chain([&active.cancel])
            .chain(&active.confirm);
        fields
            .iter()
            .copied()
            .map(DialogStop::Field)
            .chain(buttons.map(DialogStop::Button))
            .collect()
    }

    pub(super) fn focus_dialog_first(&self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(active) = &self.dialog.active else {
            return;
        };
        let stops = Self::dialog_stops(active);
        if stops.iter().any(|stop| match stop {
            DialogStop::Field(field) => field.read(cx).is_focused(window),
            DialogStop::Button(handle) => handle.is_focused(window),
        }) {
            return;
        }
        match stops.first() {
            Some(DialogStop::Field(field)) => {
                field.update(cx, |input, cx| input.focus_and_select_all(window, cx));
            }
            Some(DialogStop::Button(handle)) => window.focus(handle, cx),
            None => {}
        }
    }

    pub(super) fn cycle_dialog_focus(
        &self,
        reverse: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(active) = &self.dialog.active else {
            return;
        };
        let mut stops = Self::dialog_stops(active);
        if reverse {
            stops.reverse();
        }
        let current = stops.iter().position(|stop| match stop {
            DialogStop::Field(field) => field.read(cx).is_focused(window),
            DialogStop::Button(handle) => handle.is_focused(window),
        });
        match current
            .and_then(|i| stops.get(i + 1))
            .or_else(|| stops.first())
        {
            Some(DialogStop::Field(field)) => {
                field.update(cx, |input, cx| input.focus_and_select_all(window, cx));
            }
            Some(DialogStop::Button(handle)) => window.focus(handle, cx),
            None => {}
        }
    }

    pub(super) fn import_dialog(&mut self, cx: &mut Context<Self>) {
        self.open_dialog(
            Dialog::Import {
                name: Input::new(String::new(), cx),
                url: Input::new(String::new(), cx),
            },
            cx,
        );
    }

    pub(super) fn create_folder_dialog(
        &mut self,
        source: SourceId,
        pending: Option<ComicId>,
        cx: &mut Context<Self>,
    ) {
        self.open_dialog(
            Dialog::Create {
                source,
                pending,
                name: Input::new(String::new(), cx),
            },
            cx,
        );
    }

    fn add_catalog(&mut self, name: String, url: String, cx: &mut Context<Self>) {
        let mut index = self.config.custom_catalogs.len() + 1;
        while self
            .config
            .custom_catalogs
            .iter()
            .any(|entry| entry.id == format!("custom-{index}"))
        {
            index += 1;
        }
        let id = format!("custom-{index}");
        self.change_config(cx, |cfg| {
            cfg.active_catalog = Some(id.clone());
            cfg.custom_catalogs.push(CatalogSource { id, name, url });
        });
        self.show_catalog(cx);
    }

    pub(super) fn submit_dialog(&mut self, cx: &mut Context<Self>) {
        if !self.dialog_current(self.dialog.generation) {
            self.dialog.clear();
            cx.notify();
            return;
        }
        match self.dialog.current() {
            Some(Dialog::Import { name, url }) => {
                let label = name.read(cx).text.trim().to_owned();
                let address = AppConfig::catalog_url(&url.read(cx).text);
                if let Some(address) = address.filter(|_| !label.is_empty()) {
                    if self
                        .config
                        .custom_catalogs
                        .iter()
                        .any(|entry| AppConfig::catalog_url(&entry.url).as_ref() == Some(&address))
                    {
                        self.toast.show("此仓库地址已添加。".into(), cx);
                        cx.notify();
                        return;
                    }
                } else {
                    self.toast.show(
                        "请填写仓库名称和不含登录信息的 HTTP 或 HTTPS 索引地址。".into(),
                        cx,
                    );
                    cx.notify();
                    return;
                }
            }
            Some(Dialog::Create { name, .. }) if name.read(cx).text.trim().is_empty() => {
                self.toast.show("请输入收藏夹名称。".into(), cx);
                cx.notify();
                return;
            }
            None => return,
            _ => {}
        }
        let Some(dialog) = self.dialog.clear() else {
            return;
        };
        match dialog {
            Dialog::Import { name, url } => {
                let label = name.read(cx).text.trim().to_owned();
                if let Some(address) = AppConfig::catalog_url(&url.read(cx).text) {
                    self.add_catalog(label, address, cx);
                }
            }
            Dialog::ClearHistory => self.remove_history(None, cx),
            Dialog::DeleteCatalog { id, .. } => {
                self.change_config(cx, |cfg| {
                    cfg.custom_catalogs.retain(|c| c.id != id);
                    if cfg.active_catalog.as_ref() == Some(&id) {
                        cfg.active_catalog = None;
                    }
                });
                self.show_catalog(cx);
            }
            Dialog::Replace { change, .. } => self.change_source(*change, cx),
            Dialog::Create {
                source,
                name,
                pending,
            } => {
                let label = name.read(cx).text.trim().to_owned();
                self.create_folder(source, label, pending, cx);
            }
            Dialog::DeleteFolder { source, folder } => self.delete_folder(source, folder.id, cx),
            Dialog::Choose { .. } => {}
        }
        cx.notify();
    }

    fn confirm_dialog(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.submit_dialog(cx);
        if self.dialog.current().is_none() {
            window.focus(&self.focus_handle(), cx);
        }
    }

    pub(super) fn dialog_view(
        &self,
        palette: ThemePalette,
        window: &Window,
        cx: &Context<Self>,
    ) -> Option<Div> {
        let generation = self.dialog.generation;
        let buttons = self.dialog.active.as_ref()?;
        let body = div().flex().flex_col().gap(px(10.)).w_full();
        let field = |value: &Entity<Input>, placeholder| {
            div().flex().w_full().child(input::field(
                value,
                placeholder,
                palette,
                Some(window),
                cx,
                Self::confirm_dialog,
            ))
        };
        let (title, subtitle, body, confirm) = match &buttons.dialog {
            Dialog::Import { name, url } => (
                "添加源 / 仓库",
                Some("填写自定义在线仓库的名称和索引地址。".into()),
                body.child(field(name, "仓库名称"))
                    .child(field(url, "索引地址 https://…/index.json"))
                    .child(
                        div()
                            .text_color(palette.muted)
                            .child("支持 Venera 的 index.json 格式，索引应为漫画源列表。"),
                    ),
                Some("添加仓库"),
            ),
            Dialog::Replace {
                existing, incoming, ..
            } => (
                "替换漫画源",
                Some("新脚本可读取原有设置和登录凭据，请确认你信任此来源。".into()),
                body.child(div().text_color(palette.muted).child("已安装"))
                    .child(existing.clone())
                    .child(div().text_color(palette.muted).child("即将安装"))
                    .child(incoming.clone()),
                Some("确认替换"),
            ),
            Dialog::ClearHistory => (
                "清空历史",
                None,
                body.child("清空所有阅读记录和进度？此操作无法撤销。"),
                Some("清空"),
            ),
            Dialog::DeleteCatalog { name, .. } => (
                "移除仓库",
                None,
                body.child(format!("移除「{name}」？已安装的漫画源将保留。")),
                Some("移除"),
            ),
            Dialog::DeleteFolder { folder, .. } => (
                "删除收藏夹",
                None,
                body.child(format!("从云端删除「{}」？此操作无法撤销。", folder.name)),
                Some("删除"),
            ),
            Dialog::Create { name, pending, .. } => (
                "新建收藏夹",
                pending
                    .as_ref()
                    .map(|_| "创建后会自动将这部漫画加入收藏夹。".into()),
                body.child(field(name, "收藏夹名称")),
                Some("创建"),
            ),
            Dialog::Choose { comic, folders, .. } => {
                let pending = comic.clone();
                let body = body
                    .children(folders.iter().zip(&buttons.folders).enumerate().map(
                        |(i, (folder, focus))| {
                            let target = comic.clone();
                            let id = folder.id.clone();
                            button(
                                ("choose-folder", i),
                                folder.name.clone(),
                                palette,
                                true,
                                cx.listener(move |shell, _, window, cx| {
                                    if !shell.dialog_current(generation) {
                                        return;
                                    }
                                    shell.dismiss_dialog(window, cx);
                                    shell.commit_favorite(
                                        target.clone(),
                                        Some(id.clone()),
                                        true,
                                        cx,
                                    );
                                }),
                            )
                            .track_focus(focus)
                            .h(CONTROL_HEIGHT)
                            .px(px(10.))
                            .text_size(gpui::rems(crate::theme::TEXT_CONTROL))
                            .child(div().min_w_0().truncate().child(folder.name.clone()))
                        },
                    ))
                    .when_some(buttons.create.as_ref(), |el, focus| {
                        el.child(
                            pages::pill(
                                "new-folder",
                                "+ 新建收藏夹",
                                false,
                                palette,
                                cx.listener(move |shell, _, _, cx| {
                                    if !shell.dialog_current(generation) {
                                        return;
                                    }
                                    shell.create_folder_dialog(
                                        pending.source_id.clone(),
                                        Some(pending.clone()),
                                        cx,
                                    );
                                }),
                            )
                            .track_focus(focus),
                        )
                    });
                ("选择收藏夹", None, body, None)
            }
        };
        let footer = div()
            .flex()
            .items_center()
            .justify_end()
            .gap(px(8.))
            .flex_none()
            .child(
                pages::pill(
                    "modal-cancel",
                    "取消",
                    false,
                    palette,
                    cx.listener(|shell, _, window, cx| shell.dismiss_dialog(window, cx)),
                )
                .track_focus(&buttons.cancel),
            )
            .when_some(
                confirm.zip(buttons.confirm.as_ref()),
                |el, (label, focus)| {
                    el.child(
                        primary_button(
                            "modal-confirm",
                            label,
                            palette,
                            true,
                            cx.listener(|shell, _, window, cx| shell.confirm_dialog(window, cx)),
                        )
                        .track_focus(focus)
                        .h(CONTROL_HEIGHT)
                        .px(px(12.))
                        .child(label),
                    )
                },
            );
        Some(
            Modal {
                title,
                subtitle,
                body,
                footer,
            }
            .render(
                palette,
                cx.listener(|shell, _, window, cx| {
                    cx.stop_propagation();
                    shell.dismiss_dialog(window, cx);
                }),
            ),
        )
    }
}

#[cfg(test)]
#[gpui::test]
fn choose_cycles_all_focus_stops_and_dismisses(cx: &mut gpui::TestAppContext) {
    use koma_storage::{AppPaths, ConfigStore};
    let Ok(root) = tempfile::tempdir() else {
        panic!("temp directory")
    };
    let paths = AppPaths::under_root(root.path());
    let (shell, cx) = cx.add_window_view(|window, cx| {
        let mut shell = AppShell::new(
            AppConfig::default(),
            ConfigStore::new(paths.config_file()),
            &paths,
            cx,
        );
        shell.persistence.pending = None;
        window.focus(&shell.focus_handle(), cx);
        shell
    });
    for count in [0, 1, 3] {
        for can_create in [false, true] {
            let generation = shell.update(cx, |s, cx| {
                s.open_dialog(
                    Dialog::Choose {
                        comic: ComicId {
                            source_id: SourceId("demo".into()),
                            raw_id: "book".into(),
                        },
                        folders: (0..count)
                            .map(|i| FavoriteFolder {
                                id: i.to_string(),
                                name: format!("folder {i}"),
                            })
                            .collect(),
                        can_create,
                    },
                    cx,
                );
                s.dialog.generation
            });
            cx.run_until_parked();
            let stops = shell.read_with(cx, |s, _| {
                let Some(active) = &s.dialog.active else {
                    panic!("missing dialog")
                };
                assert_eq!(active.folders.len(), count);
                assert_eq!(active.create.is_some(), can_create);
                assert!(active.confirm.is_none());
                let mut stops = active.folders.clone();
                stops.extend(active.create.clone());
                stops.push(active.cancel.clone());
                stops
            });
            for stop in &stops {
                cx.update(|window, _| assert!(stop.is_focused(window)));
                cx.simulate_keystrokes("tab");
            }
            cx.update(|window, _| assert!(stops[0].is_focused(window)));
            for stop in stops.iter().rev() {
                cx.simulate_keystrokes("shift-tab");
                cx.update(|window, _| assert!(stop.is_focused(window)));
            }
            cx.simulate_keystrokes("escape");
            cx.update(|window, cx| {
                let shell = shell.read(cx);
                assert!(shell.dialog.generation > generation && shell.dialog.active.is_none());
                assert!(shell.focus_handle().is_focused(window));
            });
        }
    }
}
