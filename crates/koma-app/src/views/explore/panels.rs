mod account;
mod catalog;
mod drag;
#[cfg(test)]
mod tests;

use super::{AppShell, Input, input, pages};
use crate::{
    sources::{Change, ImportOutcome, SourceManager},
    theme::{TEXT_CONTROL, ThemePalette},
    ui::{CONTROL_HEIGHT, button, primary_button, scrollbar},
    views::{dialogs::Dialog, persistence::timestamp},
};
use drag::SourceDrag;
use gpui::{
    Bounds, Div, Entity, PathPromptOptions, Pixels, ScrollHandle, Window, div, prelude::*, px, rems,
};
use koma_core::{InstalledSourceRecord, SourceCatalogEntry, SourceId};
use serde_json::Value;
use std::{cell::RefCell, collections::HashMap, rc::Rc};

fn update_notice(name: &str, version: &str) -> String {
    let version = version.trim();
    let prefix = if version.starts_with(['v', 'V']) {
        ""
    } else {
        "v"
    };
    format!("「{name}」已是最新版本（{prefix}{version}）。")
}

// Wait for higher-priority candidates to settle so worker scheduling
// cannot change either the selection or the persisted fallback.
fn restored_source(
    records: &[InstalledSourceRecord],
    preferred: Option<&str>,
    restoring: &std::collections::HashSet<SourceId>,
    loaded: impl Fn(&SourceId) -> bool,
) -> Option<SourceId> {
    let candidates = records
        .iter()
        .filter(|r| r.enabled && (restoring.contains(&r.id) || loaded(&r.id)));
    let winner = candidates.min_by_key(|r| Some(r.id.0.as_str()) != preferred)?;
    loaded(&winner.id).then(|| winner.id.clone())
}

#[derive(Default)]
pub(in crate::views) struct SourceSettings {
    panel: Option<Panel>,
    scroll: ScrollHandle,
    panel_job: Option<gpui::Task<()>>,
    drag: Option<SourceDrag>,
    row_bounds: Rc<RefCell<Vec<Bounds<Pixels>>>>,
}

impl SourceSettings {
    pub(in crate::views) fn is_dragging(&self) -> bool {
        self.drag.is_some()
    }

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

enum Panel {
    Catalog {
        filter: Entity<Input>,
        entries: Vec<SourceCatalogEntry>,
        search_keys: Vec<String>,
        filtered_cache: RefCell<(Option<u64>, Vec<usize>)>,
    },
    Settings {
        id: SourceId,
        values: HashMap<String, Value>,
        fields: HashMap<String, Entity<Input>>,
        account_user: Option<Entity<Input>>,
        account_pass: Option<Entity<Input>>,
        cookie_inputs: Vec<(String, Entity<Input>)>,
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
        self.media.set_sources(
            Some(manager),
            self.persistence.disk_cache.clone(),
            self.config.decode_cache_mib,
            cx,
        );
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
                            // A disk-only lookup could have preceded cookie validation.
                            shell.media.invalidate_source(&id, cx);
                            shell.invalidate_source_dialog(&id);
                            shell.explore.loaded.insert(id.clone(), info);
                        }
                        Err(e) => {
                            let message = format!("无法加载「{name}」。{e}");
                            eprintln!("{message}");
                            shell.toast.show(message.clone(), cx);
                            shell.explore.broken.insert(id, message);
                        }
                    }
                    shell.select_restored_source(cx);
                },
            )
            .detach();
        }
        self.explore.installed = records;
        self.select_restored_source(cx);
    }

    fn select_restored_source(&mut self, cx: &mut Context<Self>) {
        let state = &self.explore;
        if state.active.is_some() {
            return;
        }
        let preferred = self.config.active_source.as_deref();
        let next = restored_source(&state.installed, preferred, &state.restoring, |id| {
            state.loaded.contains_key(id)
        });
        if next.is_some()
            || (state.restoring.is_empty()
                && preferred.is_some()
                && !state
                    .installed
                    .iter()
                    .any(|r| r.enabled && Some(r.id.0.as_str()) == preferred))
        {
            self.activate_source(next, cx);
        }
    }

    fn choose_script(&mut self, cx: &mut Context<Self>) {
        if self.explore.mutation.is_some() {
            self.toast.show("漫画源正在保存，请稍后再试。".into(), cx);
            return;
        }
        self.dropdown.open = None;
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
                    Err(e) => shell.toast.show(e, cx),
                }
                cx.notify();
            }) {
                eprintln!("Choosing script: {e}");
            }
        })
        .detach();
    }

    pub(in crate::views) fn change_source(&mut self, change: Change, cx: &mut Context<Self>) {
        if self.explore.mutation.is_some() {
            return;
        }
        self.settings.sources.drag = None;
        let dialog_gen = self.dialog_gen;
        let check_update = matches!(
            change,
            Change::CheckUpdate { .. } | Change::ConfirmUpdate { .. }
        );
        let checked_record = match &change {
            Change::CheckUpdate { record, .. } => Some(record.clone()),
            _ => None,
        };
        let operation = self.explore.mutation_gen + 1;
        let selection_gen = self.explore.source_selection_gen;
        let pending = self.explore.restoring.clone();
        self.mutate_source(
            cx,
            move |m| m.change(change, timestamp(), &pending),
            move |shell, result, cx| {
                let state = &mut shell.explore;
                let (id, record, info) = match result {
                    Ok(ImportOutcome::UpToDate { name, version }) => {
                        shell.toast.show(update_notice(&name, &version), cx);
                        return;
                    }
                    Ok(ImportOutcome::NeedsReplaceConfirmation {
                        existing_name,
                        incoming_name,
                        incoming_version,
                        catalog,
                        source_id,
                        script,
                    }) => {
                        if shell.history.current() != &crate::router::Route::Settings
                            || state.mutation_gen != operation
                            || shell.dialog_gen != dialog_gen
                            || shell.dialog.is_some()
                        {
                            return;
                        }
                        let existing = state
                            .installed
                            .iter()
                            .find(|r| r.id == source_id)
                            .map_or_else(
                                || existing_name.clone(),
                                |r| {
                                    format!(
                                        "{} · {}\n{}",
                                        existing_name,
                                        r.version,
                                        r.source_url.as_deref().unwrap_or("本地导入")
                                    )
                                },
                            );
                        let incoming = format!(
                            "{incoming_name} · {incoming_version}\n{}",
                            catalog
                                .as_ref()
                                .map(|entry| entry.catalog_url.as_str())
                                .or_else(|| checked_record.as_ref()?.source_url.as_deref())
                                .unwrap_or("本地导入")
                        );
                        let change = if let Some(record) = checked_record {
                            Change::ConfirmUpdate {
                                record,
                                script,
                                catalog,
                            }
                        } else {
                            Change::Replace {
                                source_id,
                                script,
                                catalog,
                            }
                        };
                        shell.open_dialog(
                            Dialog::Replace {
                                existing,
                                incoming,
                                change: Box::new(change),
                            },
                            cx,
                        );
                        return;
                    }
                    Ok(ImportOutcome::Loaded(r, info)) => (r.id.clone(), Some(r), Some(*info)),
                    Ok(ImportOutcome::Disabled(r)) => (r.id.clone(), Some(r), None),
                    Ok(ImportOutcome::Removed(id)) => (id, None, None),
                    Err(e) => {
                        shell.toast.show(format!("漫画源操作失败。{e}"), cx);
                        return;
                    }
                };
                shell.invalidate_source_dialog(&id);
                let state = &mut shell.explore;
                state.broken.remove(&id);
                state.loaded.remove(&id);
                if let Some(r) = record {
                    if let Some(existing) = state.installed.iter_mut().find(|item| item.id == id) {
                        *existing = r;
                    } else {
                        state.installed.push(r);
                    }
                } else {
                    state.installed.retain(|r| r.id != id);
                }
                shell.gallery.clear_source_remote_ids(&id);
                shell.media.invalidate_source(&id, cx);
                if let Some(info) = info {
                    state.loaded.insert(id.clone(), info);
                    if (!check_update && state.source_selection_gen == selection_gen)
                        || state.active.as_ref() == Some(&id)
                        || (state.active.is_none() && state.restoring.is_empty())
                    {
                        shell.activate_source(Some(id.clone()), cx);
                    }
                } else if state.active.as_ref() == Some(&id) {
                    let next = state
                        .installed
                        .iter()
                        .find(|r| state.loaded.contains_key(&r.id))
                        .map(|r| r.id.clone());
                    shell.activate_source(next, cx);
                } else {
                    shell.select_restored_source(cx);
                }
            },
        );
    }

    fn reorder_source(&mut self, from: usize, target: usize, cx: &mut Context<Self>) {
        let rows = &mut self.explore.installed;
        if self.explore.mutation.is_some()
            || from == target
            || from >= rows.len()
            || target >= rows.len()
        {
            return;
        }
        let previous = rows.clone();
        let record = rows.remove(from);
        rows.insert(target, record);
        let order: Vec<_> = rows.iter().map(|r| r.id.clone()).collect();
        self.mutate_source(
            cx,
            move |manager| manager.reorder(&order),
            move |shell, result, cx| match result {
                Ok(rows) => shell.explore.installed = rows,
                Err(e) => {
                    shell.explore.installed = previous;
                    shell.toast.show(format!("保存漫画源排序失败。{e}"), cx);
                }
            },
        );
    }

    pub(in crate::views) fn escape_sources(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.settings.picker_open() {
            return;
        }
        let state = &mut self.settings.sources;
        if state.drag.take().is_some() {
            cx.stop_propagation();
            cx.notify();
            return;
        }
        if state.panel.is_none() {
            return;
        }
        state.reset();
        window.focus(&self.focus_handle(), cx);
        cx.stop_propagation();
        cx.notify();
    }

    pub(in crate::views) fn source_settings_page(
        &self,
        palette: ThemePalette,
        window: Option<&Window>,
        cx: &Context<Self>,
    ) -> gpui::Stateful<Div> {
        let state = &self.settings.sources;
        let mut column = div().flex().flex_none().flex_col().w_full().gap(px(16.));
        let back = pages::pill(
            "close-panel",
            "← 返回",
            false,
            palette,
            cx.listener(|shell, _, window, cx| shell.escape_sources(window, cx)),
        );
        let mut header = pages::header_row();
        let viewport_id = match &state.panel {
            None => {
                let enabled = self.explore.mutation.is_none() && self.sources.is_some();
                let label = "浏览源 / 仓库";
                header = header.child(
                    button(
                        "browse-catalog",
                        label,
                        palette,
                        enabled,
                        cx.listener(|shell, _, _, cx| shell.show_catalog(cx)),
                    )
                    .h(CONTROL_HEIGHT)
                    .px(px(11.))
                    .text_size(rems(TEXT_CONTROL))
                    .child(label),
                );
                "installed-sources"
            }
            Some(Panel::Catalog { .. }) => {
                header = header
                    .child(back)
                    .child(self.catalog_picker(palette, cx))
                    .child(pages::pill(
                        "add-source",
                        "添加源 / 仓库",
                        false,
                        palette,
                        cx.listener(|shell, _, _, cx| shell.import_dialog(cx)),
                    ));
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
        if self.explore.mutation.is_some() {
            column = column.child(
                div()
                    .text_size(rems(TEXT_CONTROL))
                    .text_color(palette.muted)
                    .child("正在保存…"),
            );
        }
        let mut rows = div().flex().flex_col().flex_none().w_full().gap(px(6.));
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
                rows = self.managed_rows(rows, palette, cx);
            }
            Some(Panel::Catalog { .. }) if self.active_remote_catalog().is_none() => {
                column = column.child(
                    pages::header_row().child(
                        primary_button(
                            "local-import",
                            "导入 .js 文件",
                            palette,
                            true,
                            cx.listener(|shell, _, _, cx| shell.choose_script(cx)),
                        )
                        .h(CONTROL_HEIGHT)
                        .px(px(12.))
                        .text_size(rems(TEXT_CONTROL))
                        .child("导入 .js 文件"),
                    ),
                );
                let mut empty = true;
                for record in self
                    .explore
                    .installed
                    .iter()
                    .filter(|r| r.source_url.is_none())
                {
                    empty = false;
                    let status = if !record.enabled {
                        "已停用"
                    } else if self.explore.loaded.contains_key(&record.id) {
                        "已启用"
                    } else if self.explore.broken.contains_key(&record.id) {
                        "加载失败"
                    } else {
                        "正在加载…"
                    };
                    rows = rows.child(
                        row()
                            .child(source_title(&record.name, &record.version, palette))
                            .child(div().text_color(palette.muted).child(status)),
                    );
                }
                if empty {
                    rows =
                        rows.child(div().text_color(palette.muted).child(
                            "暂未导入本地脚本，也可点击上方「添加源 / 仓库」导入在线仓库。",
                        ));
                }
            }
            Some(Panel::Catalog {
                filter,
                entries,
                search_keys,
                filtered_cache,
            }) => {
                column = column.child(div().flex().max_w(px(480.)).child(input::field(
                    filter,
                    "搜索漫画源…",
                    palette,
                    window,
                    cx,
                    |_, _, _| {},
                )));
                let installed_by_key: HashMap<&str, &InstalledSourceRecord> = self
                    .explore
                    .installed
                    .iter()
                    .map(|record| (record.id.0.as_str(), record))
                    .collect();
                let filter_value = filter.read(cx);
                let mut cache = filtered_cache.borrow_mut();
                if cache.0 != Some(filter_value.edit_gen) {
                    let q = filter_value.text.trim().to_lowercase();
                    cache.1.clear();
                    for (i, entry) in entries.iter().enumerate() {
                        let matched = if q.is_empty() {
                            true
                        } else if let Some(key) = search_keys.get(i) {
                            key.contains(&q)
                        } else {
                            [
                                entry.name.as_str(),
                                entry.key.as_str(),
                                entry.description.as_deref().unwrap_or_default(),
                            ]
                            .iter()
                            .any(|v| v.to_lowercase().contains(&q))
                        };
                        if matched {
                            cache.1.push(i);
                        }
                    }
                    cache.0 = Some(filter_value.edit_gen);
                }
                for &i in &cache.1 {
                    let entry = &entries[i];
                    let installed = installed_by_key.get(entry.key.as_str()).copied();
                    rows = rows.child(self.catalog_row(entry, installed, i, palette, cx));
                }
            }
            Some(Panel::Settings {
                id,
                values,
                fields,
                account_user,
                account_pass,
                cookie_inputs,
            }) => {
                if let Some(info) = self.explore.loaded.get(id) {
                    if let Some(account_card) = self.source_account_section(
                        id,
                        info,
                        account_user.as_ref(),
                        account_pass.as_ref(),
                        cookie_inputs,
                        palette,
                        window,
                        cx,
                    ) {
                        rows = rows.child(account_card);
                    }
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
            return column
                .id(viewport_id)
                .child(rows)
                .child(self.source_drag_events(cx));
        }
        div()
            .id(viewport_id)
            .flex()
            .flex_col()
            .flex_1()
            .min_h_0()
            .w_full()
            .items_start()
            .gap(px(16.))
            .child(column.pr(pages::PAGE_PAD_RIGHT))
            .child(
                div()
                    .id("source-rows")
                    .track_scroll(&state.scroll)
                    .flex()
                    .flex_col()
                    .flex_1()
                    .min_h_0()
                    .w_full()
                    .items_start()
                    .overflow_y_scroll()
                    .pr(pages::PAGE_PAD_RIGHT)
                    .pb(px(56.))
                    .child(rows),
            )
            .child(scrollbar("source-rows-scrollbar", &state.scroll, palette))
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
