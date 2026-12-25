use super::{AppShell, Input, input, pages};
use crate::{
    sources::{Change, ImportOutcome, SourceManager, newer_version},
    theme::{TEXT_CONTROL, ThemePalette},
    ui::{ContextMenu, ContextMenuExt, button, icon, primary_button},
    views::persistence::timestamp,
};
use gpui::{
    Bounds, CursorStyle, Div, Entity, MouseButton, MouseMoveEvent, MouseUpEvent, PathPromptOptions,
    Pixels, Window, canvas, div, prelude::*, px, rems,
};
use koma_core::{
    InstalledSourceRecord, SourceCatalogEntry, SourceId, SourceSettingKind, SourceSettingSpec,
};
use serde_json::Value;
use std::{cell::RefCell, collections::HashMap, rc::Rc};

#[derive(Default)]
pub(in crate::views) struct SourceSettings {
    panel: Option<Panel>,
    panel_job: Option<gpui::Task<()>>,
    replacement: Option<Replacement>,
    message: Option<String>,
    drag: Option<SourceDrag>,
    row_bounds: Rc<RefCell<Vec<Bounds<Pixels>>>>,
}

struct SourceDrag {
    from: usize,
    target: usize,
}

impl SourceSettings {
    fn drag_target(&self, y: Pixels) -> Option<usize> {
        let bounds = self.row_bounds.borrow();
        let last = bounds.len().checked_sub(1)?;
        Some(bounds.partition_point(|row| row.bottom() < y).min(last))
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
        self.settings.sources.drag = None;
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
                if let Some(r) = record {
                    if let Some(existing) = state.installed.iter_mut().find(|item| item.id == id) {
                        *existing = r;
                    } else {
                        state.installed.push(r);
                    }
                } else {
                    state.installed.retain(|r| r.id != id);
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
        self.settings.sources.message = None;
        self.mutate_source(
            cx,
            move |manager| manager.reorder(&order),
            move |shell, result, _| match result {
                Ok(rows) => shell.explore.installed = rows,
                Err(e) => {
                    shell.explore.installed = previous;
                    shell.settings.sources.message = Some(format!("保存漫画源排序失败。{e}"));
                }
            },
        );
    }

    fn source_drag_events(&self, cx: &Context<Self>) -> impl IntoElement {
        let dragging = self.settings.sources.drag.is_some();
        let moved = cx.listener(|shell, event: &MouseMoveEvent, _, cx| {
            let state = &mut shell.settings.sources;
            if state.drag.is_none() {
                return;
            }
            if !event.dragging() {
                state.drag = None;
                cx.notify();
            } else if let Some(target) = state.drag_target(event.position.y)
                && let Some(drag) = &mut state.drag
                && drag.target != target
            {
                drag.target = target;
                cx.notify();
            }
        });
        let released = cx.listener(|shell, event: &MouseUpEvent, _, cx| {
            let state = &mut shell.settings.sources;
            if event.button == MouseButton::Left
                && let Some(drag) = state.drag.take()
            {
                if let Some(target) = state.drag_target(event.position.y) {
                    shell.reorder_source(drag.from, target, cx);
                }
                cx.notify();
            }
        });
        canvas(
            |_, _, _| (),
            move |_, (), window, _| {
                if dragging {
                    window.set_window_cursor_style(CursorStyle::ClosedHand);
                }
                window.on_mouse_event(move |event: &MouseMoveEvent, phase, window, cx| {
                    if phase.capture() {
                        moved(event, window, cx);
                    }
                });
                window.on_mouse_event(move |event: &MouseUpEvent, phase, window, cx| {
                    if phase.capture() {
                        released(event, window, cx);
                    }
                });
            },
        )
        .absolute()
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
        if self.settings.picker_open() {
            return;
        }
        let state = &mut self.settings.sources;
        if state.drag.take().is_some() {
            cx.stop_propagation();
            cx.notify();
            return;
        }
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
                let bounds = state.row_bounds.clone();
                rows = rows.on_children_prepainted(move |children, _, _| {
                    *bounds.borrow_mut() = children;
                });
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
        let action = cx.listener(move |shell, _, _, cx| {
            shell.change_source(Change::Toggle(toggle.clone()), cx);
        });
        let switch = if r.enabled {
            primary_button(("toggle", i), label, palette, enabled, action).justify_end()
        } else {
            button(("toggle", i), label, palette, enabled, action)
                .bg(palette.surface)
                .border_1()
                .border_color(palette.rule_strong)
        }
        .w(px(34.))
        .h(px(20.))
        .px(px(if r.enabled { 3. } else { 2. }))
        .child(div().size(px(14.)).rounded_full().bg(if r.enabled {
            palette.paper
        } else {
            palette.muted
        }));

        let drag = self.settings.sources.drag.as_ref();
        let grip = div()
            .flex()
            .flex_none()
            .size(px(24.))
            .items_center()
            .justify_center()
            .rounded_full()
            .when(enabled && self.explore.installed.len() > 1, |el| {
                el.cursor(CursorStyle::OpenHand)
                    .hover(move |s| s.bg(palette.hover))
                    .on_mouse_down(
                        MouseButton::Left,
                        cx.listener(move |shell, _, _, cx| {
                            shell.settings.sources.drag = Some(SourceDrag { from: i, target: i });
                            cx.stop_propagation();
                            cx.notify();
                        }),
                    )
            })
            .child(icon("M4 9h16 M4 15h16", palette.muted, 16.));
        let row = row()
            .rounded(px(10.))
            .when(drag.is_some_and(|d| d.target == i), |el| {
                el.bg(palette.hover)
            })
            .when(drag.is_some_and(|d| d.from == i), |el| el.opacity(0.55))
            .child(grip)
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
            )
            .child(switch)
            .when(enabled, |el| {
                let target = r.clone();
                el.context_menu(cx, move |_, position| {
                    let record = target.clone();
                    ContextMenu::new(position).item("卸载", move |shell, _, cx| {
                        shell.change_source(Change::Remove(record.clone()), cx);
                    })
                })
            });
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
        if installed.is_none_or(|r| newer_version(&entry.version, &r.version)) {
            let overwrite = installed.is_some();
            let label = if overwrite { "更新" } else { "安装" };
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
                .h(px(26.))
                .px(px(12.))
                .bg(palette.surface)
                .child(label),
            );
        }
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
                .h(px(26.))
                .px(px(12.))
                .child("卸载"),
            )
        })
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
    fn drag_targets_follow_scrolled_rows_of_different_heights() {
        let state = SourceSettings::default();
        assert_eq!(state.drag_target(px(0.)), None);
        *state.row_bounds.borrow_mut() = [(-20., 38.), (24., 72.), (102., 38.)]
            .map(|(top, height)| {
                Bounds::new(
                    gpui::point(px(0.), px(top)),
                    gpui::size(px(200.), px(height)),
                )
            })
            .into();
        for (y, target) in [
            (-60., 0),
            (10., 0),
            (35., 1),
            (90., 1),
            (118., 2),
            (200., 2),
        ] {
            assert_eq!(state.drag_target(px(y)), Some(target));
        }
    }

    #[test]
    fn reorder_updates_explore_immediately_and_rolls_back_a_failed_save() -> anyhow::Result<()> {
        let root = std::env::temp_dir().join(format!("koma-reorder-{}", std::process::id()));
        let paths = AppPaths::under_root(&root);
        paths.ensure_all()?;
        let db = koma_storage::LibraryDb::open(paths.library_db(), paths.favorite_images_dir())?;
        for (sort_order, key) in [(0, "a"), (1, "b"), (2, "c")] {
            db.upsert_installed_source(&InstalledSourceRecord {
                id: SourceId(key.into()),
                name: key.into(),
                script_file: format!("{key}.js"),
                version: "1".into(),
                source_url: None,
                enabled: false,
                added_at_unix: 1,
                sort_order,
            })?;
        }
        gpui_platform::headless().run(move |cx| {
            let store = ConfigStore::new(paths.config_file());
            let shell = cx.new(|cx| AppShell::new(AppConfig::default(), store, &paths, cx));
            cx.spawn(async move |cx| {
                if let Some(start) = shell.update(cx, |s, _| s.persistence.pending.take()) {
                    start.await;
                }
                let save = shell.update(cx, |s, cx| {
                    s.reorder_source(1, 1, cx);
                    assert!(s.explore.mutation.is_none());
                    s.reorder_source(0, 2, cx);
                    assert_eq!(
                        s.explore
                            .installed
                            .iter()
                            .map(|r| r.id.0.as_str())
                            .collect::<Vec<_>>(),
                        ["b", "c", "a"]
                    );
                    s.explore.mutation.take()
                });
                if let Some(save) = save {
                    save.await;
                }
                let (sorted, failed) = shell.update(cx, |s, cx| {
                    let sorted = s.explore.installed.clone();
                    assert_eq!(sorted[2].sort_order, 2);
                    assert_eq!(db.list_installed_sources().ok(), Some(sorted.clone()));
                    assert!(matches!(db.remove_installed_source("a"), Ok(true)));
                    s.reorder_source(2, 0, cx);
                    assert_eq!(s.explore.installed[0].id.0, "a");
                    (sorted, s.explore.mutation.take())
                });
                if let Some(failed) = failed {
                    failed.await;
                }
                shell.update(cx, |s, _| {
                    assert!(s.settings.sources.message.is_some());
                    assert_eq!(s.explore.installed, sorted);
                });
                shell.update(cx, AppShell::close_services).await;
                cx.update(|cx| cx.quit());
            })
            .detach();
        });
        std::fs::remove_dir_all(root)?;
        Ok(())
    }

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
