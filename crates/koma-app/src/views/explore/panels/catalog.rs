use super::{AppShell, Input, Panel, input, pages, row, source_title};
use crate::{
    sources::{Change, newer_version},
    theme::ThemePalette,
    ui::{CONTROL_HEIGHT, button},
};
use gpui::{Div, Entity, Window, div, prelude::*, px};
use koma_core::{
    InstalledSourceRecord, SourceCatalogEntry, SourceId, SourceSettingKind, SourceSettingSpec,
};
use serde_json::Value;
use std::{cell::RefCell, collections::HashMap};

impl AppShell {
    pub(in crate::views) fn active_remote_catalog(&self) -> Option<&koma_core::CatalogSource> {
        let active = self.config.active_catalog.as_deref()?;
        if active == "local" {
            return None;
        }
        self.config.custom_catalogs.iter().find(|c| c.id == active)
    }

    pub(super) fn update_catalog_urls(&self) -> Vec<String> {
        let active = self.active_remote_catalog();
        active
            .into_iter()
            .chain(
                self.config
                    .custom_catalogs
                    .iter()
                    .filter(|c| active.is_none_or(|a| a.id != c.id)),
            )
            .map(|c| c.url.clone())
            .collect()
    }

    pub(in crate::views) fn show_catalog(&mut self, cx: &mut Context<Self>) {
        self.close_popovers();
        let url = self.active_remote_catalog().map(|c| c.url.clone());
        let filter = match self.settings.sources.panel.take() {
            Some(Panel::Catalog { filter, .. }) => filter,
            _ => Input::new(String::new(), cx),
        };
        self.settings.sources.reset();
        self.settings.sources.panel = Some(Panel::Catalog {
            filter,
            entries: vec![],
            search_keys: vec![],
            filtered_cache: RefCell::new((None, Vec::new())),
        });
        let Some(url) = url else {
            cx.notify();
            return;
        };
        self.settings.sources.panel_job = Some(self.source_job(
            cx,
            move |manager| manager.catalog(&url),
            |shell, result, cx| {
                let state = &mut shell.settings.sources;
                state.panel_job = None;
                if let Some(Panel::Catalog {
                    entries,
                    search_keys,
                    filtered_cache,
                    ..
                }) = &mut state.panel
                {
                    match result {
                        Ok(rows) => {
                            *search_keys = rows
                                .iter()
                                .map(|entry| {
                                    let desc = entry.description.as_deref().unwrap_or_default();
                                    format!("{}\0{}\0{desc}", entry.name, entry.key).to_lowercase()
                                })
                                .collect();
                            *entries = rows;
                            let mut cache = filtered_cache.borrow_mut();
                            cache.0 = None;
                            cache.1.clear();
                        }
                        Err(e) => shell.toast.show(format!("无法加载在线漫画源仓库。{e}"), cx),
                    }
                }
            },
        ));
        cx.notify();
    }

    pub(in crate::views) fn open_source_settings(&mut self, id: SourceId, cx: &mut Context<Self>) {
        self.close_popovers();
        self.settings.sources.reset();
        let (account_user, account_pass, cookie_inputs) =
            self.explore
                .loaded
                .get(&id)
                .map_or((None, None, Vec::new()), |info| {
                    let (u, p) = if info.account.has_password_login {
                        (
                            Some(Input::new(String::new(), cx)),
                            Some(Input::password(String::new(), cx)),
                        )
                    } else {
                        (None, None)
                    };
                    let cookies = info
                        .account
                        .cookie_fields
                        .iter()
                        .map(|name| (name.clone(), Input::password(String::new(), cx)))
                        .collect();
                    (u, p, cookies)
                });
        self.settings.sources.panel = Some(Panel::Settings {
            id: id.clone(),
            values: HashMap::new(),
            fields: HashMap::new(),
            account_user,
            account_pass,
            cookie_inputs,
        });
        self.settings.sources.panel_job = Some(self.source_job(
            cx,
            move |m| m.settings(&id),
            |shell, result, cx| {
                let state = &mut shell.settings.sources;
                state.panel_job = None;
                match result {
                    Ok(saved) => {
                        if let Some(Panel::Settings {
                            values, fields, id, ..
                        }) = &mut state.panel
                        {
                            if let Some(info) = shell.explore.loaded.get(id) {
                                for spec in &info.settings {
                                    if matches!(spec.kind, SourceSettingKind::Input { .. })
                                        && let Some(value) = saved.get(&spec.key)
                                    {
                                        fields.insert(
                                            spec.key.clone(),
                                            Input::new(value_text(value), cx),
                                        );
                                    }
                                }
                            }
                            *values = saved;
                        }
                    }
                    Err(e) => shell.toast.show(format!("读取源设置失败。{e}"), cx),
                }
            },
        ));
        cx.notify();
    }

    pub(super) fn save_setting(
        &mut self,
        key: String,
        value: Option<Value>,
        cx: &mut Context<Self>,
    ) {
        let Some(Panel::Settings { id, fields, .. }) = &self.settings.sources.panel else {
            return;
        };
        let id = id.clone();
        let source = id.clone();
        // Callbacks may update other fields. Bind the snapshot to the input entity
        // as well as its edit generation so a reopened panel cannot be overwritten.
        let submitted: HashMap<_, _> = fields
            .values()
            .map(|field| (field.entity_id(), field.read(cx).edit_gen))
            .collect();
        self.mutate_source(
            cx,
            move |m| {
                m.set(&source, &key, value.as_ref())?;
                m.settings(&source)
            },
            move |shell, result, cx| {
                let state = &mut shell.settings.sources;
                match result {
                    Ok(saved) => {
                        if let Some(Panel::Settings {
                            id: current,
                            values,
                            fields,
                            ..
                        }) = &mut state.panel
                            && *current == id
                        {
                            for (key, field) in fields {
                                if let Some(value) = saved.get(key)
                                    && values.get(key) != Some(value)
                                    && let Some(&submitted_gen) = submitted.get(&field.entity_id())
                                {
                                    field.update(cx, |input, cx| {
                                        input.sync_saved(submitted_gen, value_text(value), cx);
                                    });
                                }
                            }
                            *values = saved;
                        }
                        shell.invalidate_source_dialog(&id);
                        shell.media.invalidate_source(&id, cx);
                        if shell.explore.active.as_ref() == Some(&id) {
                            shell.explore.browser.started = false;
                            shell.start_exploring(cx);
                        }
                    }
                    Err(e) => shell.toast.show(format!("源设置操作失败。{e}"), cx),
                }
            },
        );
    }

    pub(super) fn catalog_row(
        &self,
        entry: &SourceCatalogEntry,
        installed: Option<&InstalledSourceRecord>,
        i: usize,
        palette: ThemePalette,
        cx: &Context<Self>,
    ) -> Div {
        let enabled = self.explore.mutation.is_none()
            && installed.is_none_or(|r| !self.explore.restoring.contains(&r.id));
        let mut row = row().child(
            div()
                .flex()
                .flex_1()
                .min_w_0()
                .flex_col()
                .gap(px(5.))
                .child(source_title(&entry.name, &entry.version, palette))
                .when_some(entry.description.clone(), |el, text| {
                    el.child(div().text_color(palette.muted).child(text))
                }),
        );
        let label = match installed {
            None => "安装",
            Some(r) if newer_version(&entry.version, &r.version) => "更新",
            Some(_) => "检查更新",
        };
        let overwrite = installed.is_some();
        let target = entry.clone();
        row = row.child(
            button(
                ("install", i),
                label,
                palette,
                enabled,
                cx.listener(move |shell, _, _, cx| {
                    shell.change_source(
                        Change::Install {
                            entry: target.clone(),
                            overwrite,
                        },
                        cx,
                    );
                }),
            )
            .h(CONTROL_HEIGHT)
            .px(px(12.))
            .child(label),
        );
        row.when_some(installed, |row, r| {
            let record = r.clone();
            row.child(
                button(
                    ("uninstall", i),
                    "卸载",
                    palette,
                    enabled,
                    cx.listener(move |shell, _, _, cx| {
                        shell.change_source(Change::Remove(record.clone()), cx);
                    }),
                )
                .h(CONTROL_HEIGHT)
                .px(px(12.))
                .child("卸载"),
            )
        })
    }

    pub(super) fn setting_row(
        &self,
        spec: &SourceSettingSpec,
        value: &Value,
        field: Option<&Entity<Input>>,
        palette: ThemePalette,
        window: Option<&Window>,
        cx: &Context<Self>,
    ) -> Div {
        let key = spec.key.clone();
        let row = row().child(div().flex_1().min_w_0().child(spec.title.clone()));
        let (label, next) = match &spec.kind {
            SourceSettingKind::Select { options } => {
                if options.is_empty() {
                    return row;
                }
                let current = value_text(value);
                let index = options.iter().position(|o| o.value == current);
                let label = index.map_or(current, |i| options[i].label.clone());
                let option = &options[index.map_or(0, |i| (i + 1) % options.len())];
                (label, Some(Value::String(option.value.clone())))
            }
            SourceSettingKind::Switch => {
                let on = value.as_bool().unwrap_or(false);
                (
                    if on { "开" } else { "关" }.to_owned(),
                    Some(Value::Bool(!on)),
                )
            }
            SourceSettingKind::Callback { button_text } => (button_text.clone(), None),
            SourceSettingKind::Input { .. } => {
                let Some(field) = field else { return row };
                let input = field.clone();
                let submit = key.clone();
                let row = row.child(input::field(
                    field,
                    "",
                    palette,
                    window,
                    cx,
                    move |s, _, cx| {
                        let text = input.read(cx).text.clone();
                        s.save_setting(submit.clone(), Some(Value::String(text)), cx);
                    },
                ));
                let input = field.clone();
                return row.child(pages::pill(
                    format!("save-{key}"),
                    "保存",
                    false,
                    palette,
                    cx.listener(move |s, _, _, cx| {
                        let text = input.read(cx).text.clone();
                        s.save_setting(key.clone(), Some(Value::String(text)), cx);
                    }),
                ));
            }
        };
        row.child(
            button(
                format!("setting-{key}"),
                label.clone(),
                palette,
                self.explore.mutation.is_none(),
                cx.listener(move |s, _, _, cx| s.save_setting(key.clone(), next.clone(), cx)),
            )
            .h(CONTROL_HEIGHT)
            .px(px(12.))
            .child(label),
        )
    }
}

fn value_text(value: &Value) -> String {
    match value {
        Value::Null => String::new(),
        Value::String(s) => s.clone(),
        _ => value.to_string(),
    }
}
