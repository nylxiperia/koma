use super::{AppShell, Input, input, pages};
use crate::{
    sources::{Change, ImportOutcome, SourceManager, newer_version},
    theme::{TEXT_CONTROL, ThemePalette},
    ui::button,
    views::persistence::timestamp,
};
use gpui::{Div, Entity, PathPromptOptions, Window, div, prelude::*, px, rems};
use koma_core::{
    InstalledSourceRecord, SourceCatalogEntry, SourceId, SourceSettingKind, SourceSettingSpec,
};
use serde_json::Value;
use std::collections::HashMap;

#[derive(Default)]
pub(in crate::views) struct SourceSettings {
    panel: Option<Panel>,
    panel_job: Option<gpui::Task<()>>,
    replacement: Option<Replacement>,
    message: Option<String>,
}

impl SourceSettings {
    pub(in crate::views) fn is_catalog(&self) -> bool {
        matches!(self.panel, Some(Panel::Catalog { .. }))
    }

    pub(in crate::views) fn has_panel(&self) -> bool {
        self.panel.is_some()
    }

    pub(in crate::views) fn reset(&mut self) {
        *self = Self::default();
    }
}

struct Replacement {
    existing_name: String,
    incoming_name: String,
    incoming_version: String,
    source_id: SourceId,
    script: String,
}

enum Panel {
    Catalog {
        filter: Entity<Input>,
        entries: Vec<SourceCatalogEntry>,
    },
    Settings {
        id: SourceId,
        values: HashMap<String, Value>,
        fields: HashMap<String, Entity<Input>>,
    },
}

impl AppShell {
    pub(in crate::views) fn restore_sources(
        &mut self,
        manager: SourceManager,
        records: Vec<InstalledSourceRecord>,
        cx: &mut Context<Self>,
    ) {
        self.sources = Some(manager.clone());
        self.media
            .set_sources(Some(manager), self.config.decode_cache_mib, cx);
        for record in records.iter().filter(|r| r.enabled) {
            let record = record.clone();
            let id = record.id.clone();
            let name = record.name.clone();
            self.explore.restoring.insert(id.clone());
            self.source_job(
                cx,
                move |m| m.restore(&record),
                move |shell, result, cx| {
                    shell.explore.restoring.remove(&id);
                    if shell
                        .waiting_for_source
                        .as_ref()
                        .is_some_and(|(comic, _)| comic.source_id == id)
                        && let Some((comic, target)) = shell.waiting_for_source.take()
                    {
                        shell.load_detail(comic, target, cx);
                    }
                    match result {
                        Ok(info) => {
                            shell.explore.loaded.insert(id.clone(), info);
                            if shell.explore.active.is_none() {
                                shell.select_source(Some(id), cx);
                            }
                        }
                        Err(e) => {
                            let message = format!("无法加载「{name}」。{e}");
                            eprintln!("{message}");
                            shell.explore.broken.insert(id, message);
                        }
                    }
                },
            )
            .detach();
        }
        self.explore.installed = records;
    }

    fn choose_script(&mut self, cx: &mut Context<Self>) {
        self.settings.sources.replacement = None;
        self.settings.sources.message = None;
        let prompt = cx.prompt_for_paths(PathPromptOptions {
            directories: false,
            files: true,
            multiple: false,
            prompt: Some("导入本地漫画源 (.js)".into()),
        });
        cx.spawn(async move |shell, cx| {
            let selected = prompt
                .await
                .map_err(|e| e.to_string())
                .and_then(|r| r.map_err(|e| e.to_string()));
            if let Err(e) = shell.update(cx, |shell, cx| {
                match selected {
                    Ok(Some(paths)) => {
                        if let Some(path) = paths.into_iter().next() {
                            shell.change_source(Change::Import(path), cx);
                        }
                    }
                    Ok(None) => return,
                    Err(e) => shell.settings.sources.message = Some(e),
                }
                cx.notify();
            }) {
                eprintln!("Choosing script: {e}");
            }
        })
        .detach();
    }

    fn change_source(&mut self, change: Change, cx: &mut Context<Self>) {
        if self.explore.mutation.is_some() {
            return;
        }
        self.settings.sources.message = None;
        self.settings.sources.replacement = None;
        let pending = self.explore.restoring.clone();
        self.mutate_source(
            cx,
            move |m| m.change(change, timestamp(), &pending),
            |shell, result, cx| {
                let state = &mut shell.explore;
                let (id, record, info) = match result {
                    Ok(ImportOutcome::NeedsReplaceConfirmation {
                        existing_name,
                        incoming_name,
                        incoming_version,
                        source_id,
                        script,
                    }) => {
                        shell.settings.sources.reset();
                        shell.settings.sources.replacement = Some(Replacement {
                            existing_name,
                            incoming_name,
                            incoming_version,
                            source_id,
                            script,
                        });
                        return;
                    }
                    Ok(ImportOutcome::Loaded(r, info)) => (r.id.clone(), Some(r), Some(info)),
                    Ok(ImportOutcome::Disabled(r)) => (r.id.clone(), Some(r), None),
                    Ok(ImportOutcome::Removed(id)) => (id, None, None),
                    Err(e) => {
                        shell.settings.sources.message = Some(format!("漫画源操作失败。{e}"));
                        return;
                    }
                };
                state.broken.remove(&id);
                state.loaded.remove(&id);
                state.installed.retain(|r| r.id != id);
                if let Some(r) = record {
                    state.installed.insert(0, r);
                }
                shell.media.reset(shell.config.decode_cache_mib, cx);
                if let Some(info) = info {
                    state.loaded.insert(id.clone(), info);
                    shell.select_source(Some(id), cx);
                } else if state.active.as_ref() == Some(&id) {
                    let next = state
                        .installed
                        .iter()
                        .find(|r| state.loaded.contains_key(&r.id))
                        .map(|r| r.id.clone());
                    shell.select_source(next, cx);
                }
            },
        );
    }

    fn replacement_bar(
        &self,
        replacement: &Replacement,
        palette: ThemePalette,
        cx: &Context<Self>,
    ) -> Div {
        let warning = format!(
            "已存在同键漫画源「{}」，替换后新脚本将继承其设置与数据。",
            replacement.existing_name
        );
        row()
            .border_t_1()
            .border_b_1()
            .border_color(palette.rule)
            .py(px(10.))
            .flex_wrap()
            .child(
                div()
                    .flex()
                    .flex_col()
                    .flex_1()
                    .min_w(px(180.))
                    .gap(px(4.))
                    .child(warning)
                    .child(div().text_color(palette.muted).truncate().child(format!(
                        "{}  {}  ·  {}",
                        replacement.incoming_name,
                        replacement.incoming_version,
                        replacement.source_id.0
                    ))),
            )
            .child(
                button(
                    "confirm-replace",
                    "确认替换",
                    palette,
                    self.explore.mutation.is_none(),
                    cx.listener(|shell, _, _, cx| {
                        if let Some(pending) = shell.settings.sources.replacement.take() {
                            shell.change_source(
                                Change::Replace {
                                    source_id: pending.source_id,
                                    script: pending.script,
                                },
                                cx,
                            );
                        }
                    }),
                )
                .h(px(26.))
                .px(px(10.))
                .bg(palette.surface)
                .child("确认替换"),
            )
            .child(pages::pill(
                "cancel-replace",
                "取消",
                false,
                palette,
                cx.listener(|shell, _, _, cx| {
                    shell.settings.sources.replacement = None;
                    cx.notify();
                }),
            ))
    }

    pub(in crate::views) fn escape_sources(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let state = &mut self.settings.sources;
        if state.replacement.take().is_none() {
            if state.panel.is_none() {
                return;
            }
            state.reset();
        }
        window.focus(&self.focus_handle(), cx);
        cx.stop_propagation();
        cx.notify();
    }

    pub(in crate::views) fn show_catalog(&mut self, cx: &mut Context<Self>) {
        let filter = match self.settings.sources.panel.take() {
            Some(Panel::Catalog { filter, .. }) => filter,
            _ => Input::new(String::new(), cx),
        };
        self.settings.sources.reset();
        self.settings.sources.panel = Some(Panel::Catalog {
            filter,
            entries: vec![],
        });
        self.settings.sources.panel_job =
            Some(
                self.source_job(cx, SourceManager::catalog, |shell, result, _| {
                    let state = &mut shell.settings.sources;
                    state.panel_job = None;
                    if let Some(Panel::Catalog { entries, .. }) = &mut state.panel {
                        match result {
                            Ok(rows) => *entries = rows,
                            Err(e) => state.message = Some(format!("无法加载在线漫画源仓库。{e}")),
                        }
                    }
                }),
            );
        cx.notify();
    }

    fn show_settings(&mut self, id: SourceId, cx: &mut Context<Self>) {
        self.settings.sources.reset();
        self.settings.sources.panel = Some(Panel::Settings {
            id: id.clone(),
            values: HashMap::new(),
            fields: HashMap::new(),
        });
        self.settings.sources.panel_job = Some(self.source_job(
            cx,
            move |m| m.settings(&id),
            |shell, result, cx| {
                let state = &mut shell.settings.sources;
                state.panel_job = None;
                match result {
                    Ok(saved) => {
                        if let Some(Panel::Settings { values, fields, id }) = &mut state.panel {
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
                    Err(e) => state.message = Some(format!("读取源设置失败。{e}")),
                }
            },
        ));
        cx.notify();
    }

    fn save_setting(&mut self, key: String, value: Option<Value>, cx: &mut Context<Self>) {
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
        self.settings.sources.message = None;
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
                        shell.media.reset(shell.config.decode_cache_mib, cx);
                        if shell.explore.active.as_ref() == Some(&id) {
                            shell.explore.browser.started = false;
                            shell.start_exploring(cx);
                        }
                    }
                    Err(e) => state.message = Some(format!("源设置操作失败。{e}")),
                }
            },
        );
    }

    pub(in crate::views) fn source_settings_page(
        &self,
        palette: ThemePalette,
        window: Option<&Window>,
        cx: &Context<Self>,
    ) -> gpui::Stateful<Div> {
        let state = &self.settings.sources;
        let mut column = div()
            .flex()
            .flex_none()
            .flex_col()
            .w_full()
            .max_w(px(600.))
            .gap(px(16.));
        let back = pages::pill(
            "close-panel",
            "← 返回",
            false,
            palette,
            cx.listener(|shell, _, window, cx| shell.escape_sources(window, cx)),
        );
        let mut header = div().flex().flex_wrap().items_center().gap(px(8.));
        let viewport_id = match &state.panel {
            None => {
                let enabled = self.explore.mutation.is_none() && self.sources.is_some();
                for (label, action) in [
                    (
                        "在线仓库",
                        Self::show_catalog as fn(&mut Self, &mut Context<Self>),
                    ),
                    ("导入本地源 (.js)", Self::choose_script),
                ] {
                    header = header.child(
                        button(
                            label,
                            label,
                            palette,
                            enabled,
                            cx.listener(move |shell, _, _, cx| action(shell, cx)),
                        )
                        .h(px(26.))
                        .px(px(11.))
                        .text_size(rems(TEXT_CONTROL))
                        .child(label),
                    );
                }
                "installed-sources"
            }
            Some(Panel::Catalog { .. }) => {
                header = header.child(back);
                "source-catalog"
            }
            Some(Panel::Settings { id, .. }) => {
                header = header.child(back);
                if let Some(info) = self.explore.loaded.get(id) {
                    header = header.child(
                        pages::heading(self, info.descriptor.name.clone())
                            .min_w_0()
                            .truncate(),
                    );
                }
                "source-settings"
            }
        };
        column = column.child(header);
        if let Some(replacement) = &state.replacement {
            column = column.child(self.replacement_bar(replacement, palette, cx));
        }
        if self.explore.mutation.is_some() {
            column = column.child(
                div()
                    .text_size(rems(TEXT_CONTROL))
                    .text_color(palette.muted)
                    .child("正在保存…"),
            );
        }
        column = column.children(state.message.clone());
        let mut rows = div()
            .flex()
            .flex_col()
            .flex_none()
            .w_full()
            .max_w(px(600.))
            .gap(px(6.));
        if self.settings.sources.panel_job.is_some() {
            rows = rows.child(
                div()
                    .text_color(palette.muted)
                    .text_size(rems(TEXT_CONTROL))
                    .child("正在加载…"),
            );
        }
        match &state.panel {
            None => {
                for (i, record) in self.explore.installed.iter().enumerate() {
                    rows = rows.child(self.managed_row(record, i, palette, cx));
                }
            }
            Some(Panel::Catalog { filter, entries }) => {
                column = column.child(div().flex().child(input::field(
                    filter,
                    "搜索漫画源…",
                    palette,
                    window,
                    cx,
                    |_, _, _| {},
                )));
                let q = filter.read(cx).text.trim().to_lowercase();
                for (i, entry) in entries.iter().enumerate() {
                    if [
                        &entry.name,
                        &entry.key,
                        entry.description.as_deref().unwrap_or_default(),
                    ]
                    .iter()
                    .any(|v| v.to_lowercase().contains(&q))
                    {
                        rows = rows.child(self.catalog_row(entry, i, palette, cx));
                    }
                }
            }
            Some(Panel::Settings { id, values, fields }) => {
                if let Some(info) = self.explore.loaded.get(id) {
                    for spec in &info.settings {
                        if let Some(value) = values.get(&spec.key) {
                            rows = rows.child(self.setting_row(
                                spec,
                                value,
                                fields.get(&spec.key),
                                palette,
                                window,
                                cx,
                            ));
                        }
                    }
                }
            }
        }
        if state.panel.is_none() {
            return column.id(viewport_id).child(rows);
        }
        div()
            .id(viewport_id)
            .flex()
            .flex_col()
            .flex_1()
            .min_h_0()
            .w_full()
            .items_center()
            .gap(px(16.))
            .child(column)
            .child(
                div()
                    .id("source-rows")
                    .flex()
                    .flex_col()
                    .flex_1()
                    .min_h_0()
                    .w_full()
                    .items_center()
                    .overflow_y_scroll()
                    .pb(px(56.))
                    .child(rows),
            )
    }

    fn managed_row(
        &self,
        r: &InstalledSourceRecord,
        i: usize,
        palette: ThemePalette,
        cx: &Context<Self>,
    ) -> Div {
        let ready = !self.explore.restoring.contains(&r.id);
        let enabled = ready && self.explore.mutation.is_none();
        let id = r.id.clone();
        let toggle = r.clone();
        let remove = r.clone();
        let label = if !ready {
            "加载中…"
        } else if r.enabled {
            "停用"
        } else {
            "启用"
        };
        let configurable = self
            .explore
            .loaded
            .get(&id)
            .is_some_and(|info| !info.settings.is_empty());
        let row = row()
            .child(source_title(&r.name, &r.version, palette))
            .child(
                button(
                    ("settings", i),
                    "设置",
                    palette,
                    enabled && configurable,
                    cx.listener(move |shell, _, _, cx| shell.show_settings(id.clone(), cx)),
                )
                .h(px(26.))
                .px(px(10.))
                .child("设置"),
            );
        let row = row
            .child(
                button(
                    ("toggle", i),
                    label,
                    palette,
                    enabled,
                    cx.listener(move |shell, _, _, cx| {
                        shell.change_source(Change::Toggle(toggle.clone()), cx);
                    }),
                )
                .h(px(26.))
                .px(px(10.))
                .child(label),
            )
            .child(
                button(
                    ("remove-source", i),
                    "移除",
                    palette,
                    enabled,
                    cx.listener(move |shell, _, _, cx| {
                        shell.change_source(Change::Remove(remove.clone()), cx);
                    }),
                )
                .h(px(26.))
                .px(px(10.))
                .child("移除"),
            );
        div()
            .child(row)
            .children(self.explore.broken.get(&r.id).cloned())
    }

    fn catalog_row(
        &self,
        entry: &SourceCatalogEntry,
        i: usize,
        palette: ThemePalette,
        cx: &Context<Self>,
    ) -> Div {
        let installed = self.explore.installed.iter().find(|r| r.id.0 == entry.key);
        let (label, enabled) = match installed {
            None => ("安装", true),
            Some(r) if newer_version(&entry.version, &r.version) => ("更新", true),
            _ => ("已安装", false),
        };
        let overwrite = installed.is_some();
        let target = entry.clone();
        row()
            .child(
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
            )
            .child(
                button(
                    ("install", i),
                    label,
                    palette,
                    enabled && self.explore.mutation.is_none(),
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
                .h(px(26.))
                .px(px(12.))
                .bg(palette.surface)
                .child(label),
            )
    }

    fn setting_row(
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
            .h(px(26.))
            .px(px(12.))
            .bg(palette.surface)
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

fn row() -> Div {
    div()
        .flex()
        .flex_none()
        .items_center()
        .gap(px(8.))
        .min_h(px(38.))
        .py(px(5.))
        .text_size(rems(TEXT_CONTROL))
}

fn source_title(name: &str, version: &str, palette: ThemePalette) -> Div {
    div()
        .flex()
        .items_center()
        .min_w_0()
        .flex_1()
        .gap(px(12.))
        .child(
            div()
                .truncate()
                .text_size(rems(crate::theme::TEXT_BODY))
                .child(name.to_owned()),
        )
        .child(div().text_color(palette.muted).child(version.to_owned()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use koma_core::AppConfig;
    use koma_storage::{AppPaths, ConfigStore};

    #[test]
    fn older_setting_save_preserves_new_edits_and_queued_saves() -> anyhow::Result<()> {
        let root = std::env::temp_dir().join(format!("koma-setting-{}", std::process::id()));
        let paths = AppPaths::under_root(&root);
        paths.ensure_all()?;
        let script = root.join("demo.js");
        std::fs::write(
            &script,
            r#"class Demo extends ComicSource {
            key="demo"
            name="Demo"
            version="1"
            settings={base:{type:"input", default:""}}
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
                let opening = shell.update(cx, |s, cx| {
                    assert!(
                        s.explore.loaded.contains_key(&id),
                        "{:?}",
                        s.settings.sources.message
                    );
                    s.explore.picker_open = true;
                    let _ = s.running_head(
                        &s.explore.loaded[&id],
                        ThemePalette::from(s.config.theme),
                        cx,
                    );
                    s.select_source(None, cx);
                    assert!(!s.explore.picker_open);
                    s.show_settings(id.clone(), cx);
                    s.settings.sources.panel_job.take()
                });
                if let Some(opening) = opening {
                    opening.await;
                }
                let (input, first) = shell.update(cx, |s, cx| {
                    assert!(s.explore.active.is_none());
                    let Some(Panel::Settings { fields, values, .. }) = &s.settings.sources.panel
                    else {
                        panic!("settings not loaded")
                    };
                    assert_eq!(values["base"], "");
                    let input = fields["base"].clone();
                    input.update(cx, |field, cx| field.replace(None, "A", false, None, cx));
                    s.save_setting("base".into(), Some(Value::from("A")), cx);
                    input.update(cx, |field, cx| field.replace(None, "B", false, None, cx));
                    (input, s.explore.mutation.take())
                });
                if let Some(first) = first {
                    first.await;
                }
                let tail = shell.update(cx, |s, cx| {
                    let Some(Panel::Settings { fields, values, .. }) = &s.settings.sources.panel
                    else {
                        panic!("settings closed")
                    };
                    assert_eq!(values["base"], "A");
                    assert_eq!(fields["base"].read(cx).text, "AB");
                    s.save_setting("base".into(), Some(Value::from("AB")), cx);
                    input.update(cx, |field, cx| field.replace(None, "C", false, None, cx));
                    s.save_setting("base".into(), Some(Value::from("ABC")), cx);
                    s.explore.mutation.take()
                });
                if let Some(tail) = tail {
                    tail.await;
                }
                shell.update(cx, |s, cx| {
                    assert_eq!(input.read(cx).text, "ABC");
                    let saved = s.sources.as_ref().and_then(|m| m.settings(&id).ok());
                    assert_eq!(
                        saved.and_then(|mut m| m.remove("base")),
                        Some(Value::from("ABC"))
                    );
                    cx.quit();
                });
            })
            .detach();
        });
        std::fs::remove_dir_all(root)?;
        Ok(())
    }
}
