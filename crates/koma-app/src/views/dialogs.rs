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
use gpui::{Div, Entity, Window, div, prelude::*, px};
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

    fn button_count(&self) -> usize {
        match self {
            Self::Choose {
                folders,
                can_create,
                ..
            } => folders.len() + usize::from(*can_create) + 1,
            _ => 2,
        }
    }
}

impl AppShell {
    pub(super) fn invalidate_source_dialog(&mut self, id: &SourceId) {
        if self.dialog.as_ref().and_then(Dialog::source_id) == Some(id) {
            self.dialog = None;
            self.dialog_gen += 1;
            self.focus_dialog = true;
        }
    }

    fn dialog_current(&self, generation: u64) -> bool {
        let Some(dialog) = &self.dialog else {
            return false;
        };
        generation == self.dialog_gen
            && dialog.source_id().is_none_or(|id| {
                self.explore.mutation.is_none()
                    && self
                        .sources
                        .as_ref()
                        .is_some_and(|m| Some(m.cache_generation(id)) == self.dialog_epoch)
                    && if matches!(dialog, Dialog::Replace { .. }) {
                        self.history.current() == &Route::Settings
                            && self.explore.installed.iter().any(|r| &r.id == id)
                    } else {
                        self.can_sync_source_favorites(id)
                    }
            })
    }

    pub(super) fn open_dialog(&mut self, dialog: Dialog, cx: &mut Context<Self>) {
        self.context_menu.dismiss();
        self.settings.close_picker();
        self.mode_menu.dismiss();
        self.dropdown.open = None;
        self.dialog_gen += 1;
        self.dialog_epoch = dialog
            .source_id()
            .and_then(|id| self.sources.as_ref().map(|m| m.cache_generation(id)));
        self.dialog_buttons = (0..dialog.button_count())
            .map(|_| cx.focus_handle().tab_stop(true))
            .collect();
        self.dialog = Some(dialog);
        self.focus_dialog = true;
        cx.notify();
    }

    pub(super) fn dismiss_dialog(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.dialog = None;
        window.focus(&self.focus_handle(), cx);
        cx.notify();
    }

    pub(super) fn cycle_dialog_focus(
        &self,
        reverse: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let fields: &[&Entity<Input>] = match &self.dialog {
            Some(Dialog::Import { name, url }) => &[name, url],
            Some(Dialog::Create { name, .. }) => &[name],
            None => {
                window.focus(&self.focus_handle(), cx);
                return;
            }
            _ => &[],
        };
        let count = fields.len() + self.dialog_buttons.len();
        let current = fields
            .iter()
            .position(|field| field.read(cx).is_focused(window))
            .or_else(|| {
                self.dialog_buttons
                    .iter()
                    .position(|handle| handle.is_focused(window))
                    .map(|index| fields.len() + index)
            });
        let next = if reverse {
            (current.unwrap_or(0) + count - 1) % count
        } else {
            current.map_or(0, |index| (index + 1) % count)
        };
        if let Some(field) = fields.get(next) {
            field.update(cx, |input, cx| input.focus_and_select_all(window, cx));
        } else {
            window.focus(&self.dialog_buttons[next - fields.len()], cx);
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
        if !self.dialog_current(self.dialog_gen) {
            self.dialog = None;
            cx.notify();
            return;
        }
        let Some(dialog) = self.dialog.take() else {
            return;
        };
        match dialog {
            Dialog::Import { name, url } => {
                let label = name.read(cx).text.trim().to_owned();
                let address = AppConfig::catalog_url(&url.read(cx).text);
                if let Some(address) = address.filter(|_| !label.is_empty()) {
                    if self
                        .config
                        .custom_catalogs
                        .iter()
                        .any(|entry| AppConfig::catalog_url(&entry.url).as_ref() == Some(&address))
                    {
                        self.dialog = Some(Dialog::Import { name, url });
                        self.toast.show("此仓库地址已添加。".into(), cx);
                    } else {
                        self.add_catalog(label, address, cx);
                    }
                } else {
                    self.dialog = Some(Dialog::Import { name, url });
                    self.toast.show(
                        "请填写仓库名称和不含登录信息的 HTTP 或 HTTPS 索引地址。".into(),
                        cx,
                    );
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
                if label.is_empty() {
                    self.dialog = Some(Dialog::Create {
                        source,
                        name,
                        pending,
                    });
                    self.toast.show("请输入收藏夹名称。".into(), cx);
                } else {
                    self.create_folder(source, label, pending, cx);
                }
            }
            Dialog::DeleteFolder { source, folder } => self.delete_folder(source, folder.id, cx),
            Dialog::Choose { .. } => {}
        }
        cx.notify();
    }

    fn confirm_dialog(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.submit_dialog(cx);
        if self.dialog.is_none() {
            window.focus(&self.focus_handle(), cx);
        }
    }

    pub(super) fn dialog_view(
        &self,
        palette: ThemePalette,
        window: &Window,
        cx: &Context<Self>,
    ) -> Option<Div> {
        let generation = self.dialog_gen;
        let buttons = &self.dialog_buttons;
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
        let (title, subtitle, body, confirm) = match self.dialog.as_ref()? {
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
            Dialog::Choose {
                comic,
                folders,
                can_create,
            } => {
                let pending = comic.clone();
                let body = body
                    .children(folders.iter().enumerate().map(|(i, folder)| {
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
                                shell.commit_favorite(target.clone(), Some(id.clone()), true, cx);
                            }),
                        )
                        .track_focus(&buttons[i])
                        .h(CONTROL_HEIGHT)
                        .px(px(10.))
                        .text_size(gpui::rems(crate::theme::TEXT_CONTROL))
                        .child(div().min_w_0().truncate().child(folder.name.clone()))
                    }))
                    .when(*can_create, |el| {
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
                            .track_focus(&buttons[folders.len()]),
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
                .track_focus(&buttons[buttons.len() - 1 - usize::from(confirm.is_some())]),
            )
            .when_some(confirm, |el, label| {
                el.child(
                    primary_button(
                        "modal-confirm",
                        label,
                        palette,
                        true,
                        cx.listener(|shell, _, window, cx| shell.confirm_dialog(window, cx)),
                    )
                    .track_focus(&buttons[buttons.len() - 1])
                    .h(CONTROL_HEIGHT)
                    .px(px(12.))
                    .child(label),
                )
            });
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
