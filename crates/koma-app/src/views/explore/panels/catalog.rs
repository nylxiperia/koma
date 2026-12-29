use super::{AppShell, Input, Panel, input, row, source_title};
use crate::{
    sources::{Change, SourceManager, newer_version},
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
        let Some(Panel::Settings { id, .. }) = &self.settings.sources.panel else {
            return;
        };
        self.mutate_source_state(
            id.clone(),
            false,
            cx,
            move |m, source| m.set(source, &key, value.as_ref()),
            |shell, result, cx| {
                if let Err(e) = result {
                    shell.toast.show(format!("源设置操作失败。{e}"), cx);
                }
            },
        );
    }

    // JS can commit settings or credentials before throwing. Return the
    // persisted snapshot independently of the operation's success or failure.
    pub(super) fn mutate_source_state<T: Send + 'static>(
        &mut self,
        id: SourceId,
        auth: bool,
        cx: &mut Context<Self>,
        work: impl FnOnce(&SourceManager, &SourceId) -> anyhow::Result<T> + Send + 'static,
        apply: impl FnOnce(&mut Self, anyhow::Result<T>, &mut Context<Self>) + 'static,
    ) {
        let source = id.clone();
        let password_login = self
            .explore
            .loaded
            .get(&id)
            .is_some_and(|info| info.account.has_password_login);
        // Preserve edits made after submission, including on a reopened panel.
        let submitted: HashMap<_, _> = match &self.settings.sources.panel {
            Some(Panel::Settings {
                id: current,
                fields,
                ..
            }) if *current == id => fields
                .values()
                .map(|field| (field.entity_id(), field.read(cx).edit_gen))
                .collect(),
            _ => HashMap::new(),
        };
        self.mutate_source(
            cx,
            move |m| {
                let before = m.cache_generation(&source);
                let result = work(m, &source);
                let status = m.account_status_from_db(&source, password_login);
                let saved = m.settings(&source);
                Ok((result, status, saved, before != m.cache_generation(&source)))
            },
            move |shell, snapshot, cx| {
                let result = snapshot.and_then(|(result, status, saved, changed)| {
                    let mut auth_changed = auth;
                    if let Some(info) = shell.explore.loaded.get_mut(&id) {
                        auth_changed |= status != info.account_status;
                        info.account_status = status;
                    }
                    if let Err(error) = &saved {
                        shell.toast.show(format!("读取源设置失败。{error}"), cx);
                    }
                    if let Ok(saved) = saved
                        && let Some(Panel::Settings {
                            id: current,
                            values,
                            fields,
                            ..
                        }) = &mut shell.settings.sources.panel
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
                    if auth_changed {
                        shell.on_source_auth_changed(&id, cx);
                    } else if changed || result.is_ok() {
                        shell.invalidate_source_dialog(&id);
                        shell.media.invalidate_source(&id, cx);
                        if shell.explore.active.as_ref() == Some(&id) {
                            shell.explore.browser.started = false;
                            shell.start_exploring(cx);
                        }
                    }
                    result
                });
                apply(shell, result, cx);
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

    fn submit_setting_input(&mut self, key: &str, input: &Entity<Input>, cx: &mut Context<Self>) {
        if self.explore.mutation.is_none() {
            let text = input.read(cx).text.clone();
            self.save_setting(key.to_owned(), Some(Value::String(text)), cx);
        }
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
                        s.submit_setting_input(&submit, &input, cx);
                    },
                ));
                let input = field.clone();
                return row.child(
                    button(
                        format!("save-{key}"),
                        "保存",
                        palette,
                        self.explore.mutation.is_none(),
                        cx.listener(move |s, _, _, cx| {
                            s.submit_setting_input(&key, &input, cx);
                        }),
                    )
                    .px(px(11.))
                    .h(CONTROL_HEIGHT)
                    .text_size(gpui::rems(crate::theme::TEXT_CONTROL))
                    .text_color(palette.muted)
                    .child("保存"),
                );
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

#[cfg(test)]
#[test]
fn sources_panel_reconciles_saved_fields_and_account_before_reporting_errors() -> anyhow::Result<()>
{
    use koma_core::AppConfig;
    use koma_storage::{AppPaths, ConfigStore};

    let root = tempfile::tempdir()?;
    let paths = AppPaths::under_root(root.path());
    paths.ensure_all()?;
    let script = root.path().join("demo.js");
    std::fs::write(
        &script,
        r#"class Demo extends ComicSource {
        key="demo"
        name="Demo"
        version="1"
        account={login:()=>{
            this.saveSetting("base","login");
            this.saveData("token","saved");
            throw "login error";
        }}
        settings={
            base:{type:"input",default:""},
            reset:{type:"callback",callback:()=>{
                this.saveSetting("base","reset");
                this.deleteData("token");
                throw "reset error";
            }}
        }
    }"#,
    )?;
    gpui_platform::headless().run(move |cx| {
        let store = ConfigStore::new(paths.config_file());
        let shell = cx.new(|cx| AppShell::new(AppConfig::default(), store, &paths, cx));
        cx.spawn(async move |cx| {
            if let Some(start) = shell.update(cx, |s, _| s.persistence.pending.take()) {
                start.await;
            }
            if let Some(import) = shell.update(cx, |s, cx| {
                s.change_source(Change::Import(script), cx);
                s.explore.mutation.take()
            }) {
                import.await;
            }
            let id = SourceId("demo".into());
            if let Some(load) = shell.update(cx, |s, cx| {
                s.open_source_settings(id.clone(), cx);
                s.settings.sources.panel_job.take()
            }) {
                load.await;
            }
            for (field, logged_in, error) in [
                ("login", true, "login error"),
                ("reset", false, "reset error"),
            ] {
                if let Some(task) = shell.update(cx, |s, cx| {
                    if logged_in {
                        s.login_source_password(id.clone(), "alice", "test".into(), cx);
                    } else {
                        s.save_setting("reset".into(), None, cx);
                    }
                    s.explore.mutation.take()
                }) {
                    task.await;
                }
                shell.update(cx, |s, cx| {
                    let Some(Panel::Settings { fields, values, .. }) = &s.settings.sources.panel
                    else {
                        panic!("settings closed")
                    };
                    assert_eq!(values["base"], field);
                    assert_eq!(fields["base"].read(cx).text, field);
                    assert_eq!(s.explore.loaded[&id].account_status.logged_in, logged_in);
                    assert!(
                        s.toast
                            .message
                            .as_ref()
                            .is_some_and(|msg| msg.contains(error)),
                        "{:?}",
                        s.toast.message
                    );
                });
            }
            shell.update(cx, |_, cx| cx.quit());
        })
        .detach();
    });
    Ok(())
}
