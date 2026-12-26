use super::{AppShell, Input, input, pages};
use crate::views::dialogs::Dialog;
use crate::{
    sources::{Change, ImportOutcome, SourceManager, newer_version},
    theme::{TEXT_CONTROL, ThemePalette},
    ui::{CONTROL_HEIGHT, ContextMenu, ContextMenuExt, button, icon, primary_button, scrollbar},
    views::persistence::timestamp,
};
use gpui::{
    Animation, AnimationExt, Bounds, BoxShadow, CursorStyle, Div, Entity, MouseButton,
    MouseDownEvent, MouseMoveEvent, MouseUpEvent, PathPromptOptions, Pixels, Rgba, ScrollHandle,
    Window, canvas, div, ease_in_out, prelude::*, px, rems,
};
use koma_core::{
    InstalledSourceRecord, SourceCatalogEntry, SourceId, SourceSettingKind, SourceSettingSpec,
};
use serde_json::Value;
use std::{
    cell::RefCell,
    collections::HashMap,
    rc::Rc,
    time::{Duration, Instant},
};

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

const SHIFT_ANIM_MS: u64 = 160;
const ROW_GAP: f32 = 6.;

#[derive(Default)]
pub(in crate::views) struct SourceSettings {
    panel: Option<Panel>,
    scroll: ScrollHandle,
    panel_job: Option<gpui::Task<()>>,
    drag: Option<SourceDrag>,
    row_bounds: Rc<RefCell<Vec<Bounds<Pixels>>>>,
}

struct SourceDrag {
    from: usize,
    target: usize,
    pointer_y: Pixels,
    grab_offset_y: Pixels,
    row_origin_x: Pixels,
    row_width: Pixels,
    row_height: Pixels,
    shifts: Vec<(f32, f32)>,
    guide_y: (f32, f32),
    anim_gen: u64,
    moved_at: Instant,
}

/// Compute non-overlapping visual shifts for every non-dragged row plus the
/// highlight guide's top offset relative to row 0, honoring variable row heights.
fn compute_reordered_layout(
    bounds: &[Bounds<Pixels>],
    from: usize,
    target: usize,
) -> (Vec<f32>, f32) {
    let n = bounds.len();
    let mut shifts = vec![0.; n];
    if n == 0 || from >= n || target >= n {
        return (shifts, 0.);
    }
    let first_top = f32::from(bounds[0].origin.y);
    let mut order: Vec<usize> = (0..n).filter(|&idx| idx != from).collect();
    order.insert(target, from);

    let mut cursor_y = 0.;
    let mut guide_y = 0.;
    for (slot_pos, &orig_idx) in order.iter().enumerate() {
        if slot_pos > 0 {
            cursor_y += ROW_GAP;
        }
        if orig_idx == from {
            guide_y = cursor_y;
        } else {
            let orig_rel_y = f32::from(bounds[orig_idx].origin.y) - first_top;
            shifts[orig_idx] = cursor_y - orig_rel_y;
        }
        cursor_y += f32::from(bounds[orig_idx].size.height);
    }
    (shifts, guide_y)
}

impl SourceDrag {
    fn start(from: usize, pointer_y: Pixels, slot_bounds: &[Bounds<Pixels>]) -> Self {
        let (row_origin_x, row_width, row_height, grab_offset_y, guide_start) = slot_bounds
            .get(from)
            .map_or((px(0.), px(600.), px(38.), px(19.), 0.), |b| {
                let first_y = slot_bounds.first().map_or(b.origin.y, |f| f.origin.y);
                (
                    b.origin.x,
                    b.size.width,
                    b.size.height,
                    pointer_y - b.origin.y,
                    f32::from(b.origin.y - first_y),
                )
            });
        let shifts = vec![(0., 0.); slot_bounds.len()];
        Self {
            from,
            target: from,
            pointer_y,
            grab_offset_y,
            row_origin_x,
            row_width,
            row_height,
            shifts,
            guide_y: (guide_start, guide_start),
            anim_gen: 0,
            moved_at: Instant::now(),
        }
    }

    fn retarget(&mut self, next_target: usize, slot_bounds: &[Bounds<Pixels>]) {
        if self.target == next_target {
            return;
        }
        let progress =
            (self.moved_at.elapsed().as_secs_f32() / (SHIFT_ANIM_MS as f32 / 1000.)).clamp(0., 1.);
        let eased = ease_in_out(progress);
        let (desired_shifts, desired_guide) =
            compute_reordered_layout(slot_bounds, self.from, next_target);
        if self.shifts.len() != desired_shifts.len() {
            self.shifts.resize(desired_shifts.len(), (0., 0.));
        }
        for (pair, desired) in self.shifts.iter_mut().zip(desired_shifts) {
            let current = pair.0 + (pair.1 - pair.0) * eased;
            *pair = (current, desired);
        }
        let current_guide = self.guide_y.0 + (self.guide_y.1 - self.guide_y.0) * eased;
        self.guide_y = (current_guide, desired_guide);
        self.target = next_target;
        self.anim_gen += 1;
        self.moved_at = Instant::now();
    }

    fn floating_top(&self, slot_bounds: &[Bounds<Pixels>]) -> Pixels {
        let raw = self.pointer_y - self.grab_offset_y;
        let (Some(first), Some(last)) = (slot_bounds.first(), slot_bounds.last()) else {
            return raw;
        };
        let min_y = first.origin.y - px(24.);
        let max_y = (last.bottom() - self.row_height + px(24.)).max(min_y);
        raw.clamp(min_y, max_y)
    }
}

fn target_in_bounds(bounds: &[Bounds<Pixels>], y: Pixels) -> Option<usize> {
    let last = bounds.len().checked_sub(1)?;
    Some(bounds.partition_point(|row| row.bottom() < y).min(last))
}

impl SourceSettings {
    #[cfg(test)]
    fn drag_target(&self, y: Pixels) -> Option<usize> {
        let bounds = self.row_bounds.borrow();
        target_in_bounds(&bounds, y)
    }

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

    fn source_drag_events(&self, cx: &Context<Self>) -> impl IntoElement {
        let dragging = self.settings.sources.drag.is_some();
        let moved = cx.listener(|shell, event: &MouseMoveEvent, _, cx| {
            let state = &mut shell.settings.sources;
            if state.drag.is_none() {
                return;
            }
            if event.dragging() {
                let bounds = state.row_bounds.borrow().clone();
                let target = target_in_bounds(&bounds, event.position.y);
                if let Some(drag) = &mut state.drag {
                    drag.pointer_y = event.position.y;
                    if let Some(slot) = bounds.get(drag.from) {
                        drag.row_origin_x = slot.origin.x;
                        drag.row_width = slot.size.width;
                    }
                    if let Some(target) = target {
                        drag.retarget(target, &bounds);
                    }
                    cx.notify();
                }
            } else {
                state.drag = None;
                cx.notify();
            }
        });
        let released = cx.listener(|shell, event: &MouseUpEvent, _, cx| {
            let state = &mut shell.settings.sources;
            if event.button == MouseButton::Left
                && let Some(drag) = state.drag.take()
            {
                let bounds = state.row_bounds.borrow().clone();
                let target = target_in_bounds(&bounds, event.position.y).unwrap_or(drag.target);
                shell.reorder_source(drag.from, target, cx);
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

    fn on_source_auth_changed(&mut self, id: &SourceId, cx: &mut Context<Self>) {
        self.invalidate_source_dialog(id);
        self.media.invalidate_source(id, cx);
        self.gallery.clear_source_remote_ids(id);
        if self.explore.active.as_ref() == Some(id) {
            self.explore.browser.reset_results();
            self.explore.browser.started = false;
            self.start_exploring(cx);
            self.gallery.reset_remote();
            self.start_favorites(cx);
        }
        cx.notify();
    }

    pub(in crate::views) fn active_remote_catalog(&self) -> Option<&koma_core::CatalogSource> {
        let active = self.config.active_catalog.as_deref()?;
        if active == "local" {
            return None;
        }
        self.config.custom_catalogs.iter().find(|c| c.id == active)
    }

    fn update_catalog_urls(&self) -> Vec<String> {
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
        self.dropdown.open = None;
        self.settings.close_picker();
        let url = self.active_remote_catalog().map(|c| c.url.clone());
        let filter = match self.settings.sources.panel.take() {
            Some(Panel::Catalog { filter, .. }) => filter,
            _ => Input::new(String::new(), cx),
        };
        self.settings.sources.reset();
        self.mode_menu.dismiss();
        self.settings.sources.panel = Some(Panel::Catalog {
            filter,
            entries: vec![],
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
                if let Some(Panel::Catalog { entries, .. }) = &mut state.panel {
                    match result {
                        Ok(rows) => *entries = rows,
                        Err(e) => shell.toast.show(format!("无法加载在线漫画源仓库。{e}"), cx),
                    }
                }
            },
        ));
        cx.notify();
    }

    pub(in crate::views) fn open_source_settings(&mut self, id: SourceId, cx: &mut Context<Self>) {
        self.settings.close_picker();
        self.dropdown.open = None;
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
        self.mode_menu.dismiss();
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

    pub(in crate::views) fn login_source_password(
        &mut self,
        id: SourceId,
        username: &str,
        password: String,
        cx: &mut Context<Self>,
    ) {
        if self.explore.mutation.is_some() {
            return;
        }
        let username = username.trim().to_owned();
        if username.is_empty() || password.is_empty() {
            self.toast.show("请输入账号和密码。".into(), cx);
            cx.notify();
            return;
        }
        let source = id.clone();
        self.mutate_source(
            cx,
            move |m| m.login(&source, &username, &password),
            move |shell, result, cx| match result {
                Ok(status) => {
                    if let Some(info) = shell.explore.loaded.get_mut(&id) {
                        info.account_status = status;
                    }
                    if let Some(Panel::Settings {
                        id: current,
                        account_pass,
                        ..
                    }) = &shell.settings.sources.panel
                        && *current == id
                        && let Some(pass) = account_pass
                    {
                        pass.update(cx, |input, cx| input.set_text(String::new(), cx));
                    }
                    shell.on_source_auth_changed(&id, cx);
                }
                Err(e) => {
                    let msg = format!("登录失败。{e}");
                    shell.toast.show(msg, cx);
                }
            },
        );
    }

    pub(in crate::views) fn login_source_cookies(
        &mut self,
        id: SourceId,
        values: Vec<String>,
        cx: &mut Context<Self>,
    ) {
        if self.explore.mutation.is_some() {
            return;
        }
        if values.iter().all(|v| v.trim().is_empty()) {
            let msg = "请输入 Cookie 值。".to_owned();
            self.toast.show(msg, cx);
            cx.notify();
            return;
        }
        let source = id.clone();
        self.mutate_source(
            cx,
            move |m| m.login_with_cookies(&source, values),
            move |shell, result, cx| match result {
                Ok(status) => {
                    if let Some(info) = shell.explore.loaded.get_mut(&id) {
                        info.account_status = status;
                    }
                    if let Some(Panel::Settings {
                        id: current,
                        cookie_inputs,
                        ..
                    }) = &shell.settings.sources.panel
                        && *current == id
                    {
                        for (_, field) in cookie_inputs {
                            field.update(cx, |input, cx| input.set_text(String::new(), cx));
                        }
                    }
                    shell.on_source_auth_changed(&id, cx);
                }
                Err(e) => {
                    let msg = format!("Cookie 登录失败。{e}");
                    shell.toast.show(msg, cx);
                }
            },
        );
    }

    pub(in crate::views) fn logout_source(&mut self, id: SourceId, cx: &mut Context<Self>) {
        if self.explore.mutation.is_some() {
            return;
        }
        let source = id.clone();
        self.mutate_source(
            cx,
            move |m| m.logout(&source),
            move |shell, result, cx| match result {
                Ok((status, remote_err)) => {
                    if let Some(info) = shell.explore.loaded.get_mut(&id) {
                        info.account_status = status;
                    }
                    if let Some(Panel::Settings {
                        id: current,
                        account_pass,
                        cookie_inputs,
                        ..
                    }) = &shell.settings.sources.panel
                        && *current == id
                    {
                        if let Some(pass) = account_pass {
                            pass.update(cx, |input, cx| input.set_text(String::new(), cx));
                        }
                        for (_, field) in cookie_inputs {
                            field.update(cx, |input, cx| input.set_text(String::new(), cx));
                        }
                    }
                    shell.on_source_auth_changed(&id, cx);
                    if let Some(err) = remote_err {
                        let msg = format!("已清除本地登录态，但远端退出失败。{err}");
                        shell.toast.show(msg, cx);
                    }
                }
                Err(e) => {
                    let msg = format!("退出登录失败。{e}");
                    shell.toast.show(msg, cx);
                }
            },
        );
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
                let bounds = state.row_bounds.clone();
                let drag = state.drag.as_ref();
                let row_count = self.explore.installed.len();
                rows = rows
                    .relative()
                    .on_children_prepainted(move |mut children, _, _| {
                        // Only capture static row slots (exclude the highlight guide overlay if present).
                        children.truncate(row_count);
                        *bounds.borrow_mut() = children;
                    });
                for (i, record) in self.explore.installed.iter().enumerate() {
                    rows = rows.child(self.managed_row_slot(record, i, drag, palette, cx));
                }
                if let Some(drag) = drag
                    && drag.from < self.explore.installed.len()
                {
                    let (guide_start, guide_end) = drag.guide_y;
                    let guide_height = drag.row_height;
                    let guide = div()
                        .w_full()
                        .h(guide_height)
                        .rounded(px(10.))
                        .bg(Rgba {
                            a: 0.12,
                            ..palette.accent
                        })
                        .border_1()
                        .border_color(palette.accent);
                    let guide = if (guide_start - guide_end).abs() > 0.5 {
                        guide
                            .with_animation(
                                ("source-guide", drag.anim_gen),
                                Animation::new(Duration::from_millis(SHIFT_ANIM_MS))
                                    .with_easing(ease_in_out),
                                move |el, delta| {
                                    let y = guide_start + (guide_end - guide_start) * delta;
                                    el.absolute().left_0().right_0().top(px(y))
                                },
                            )
                            .into_any_element()
                    } else {
                        guide
                            .absolute()
                            .left_0()
                            .right_0()
                            .top(px(guide_end))
                            .into_any_element()
                    };
                    rows = rows.child(guide);
                }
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
            Some(Panel::Catalog { filter, entries }) => {
                column = column.child(div().flex().max_w(px(480.)).child(input::field(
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

    #[allow(clippy::too_many_arguments)]
    fn source_account_section(
        &self,
        id: &SourceId,
        info: &crate::sources::SourceInfo,
        user_input: Option<&Entity<Input>>,
        pass_input: Option<&Entity<Input>>,
        cookie_inputs: &[(String, Entity<Input>)],
        palette: ThemePalette,
        window: Option<&Window>,
        cx: &Context<Self>,
    ) -> Option<Div> {
        let account = &info.account;
        if !account.has_password_login && cookie_inputs.is_empty() && !account.has_webview_login {
            return None;
        }
        let busy = self.explore.mutation.is_some();
        let mut box_el = div()
            .flex()
            .flex_col()
            .gap(px(10.))
            .p(px(12.))
            .mb(px(8.))
            .rounded(px(10.))
            .bg(palette.surface)
            .text_size(rems(TEXT_CONTROL));
        if info.account_status.logged_in {
            let status_text = match &info.account_status.username {
                Some(name) => format!("已登录账号：{name}"),
                None => "已登录账号".to_owned(),
            };
            let source_id = id.clone();
            box_el = box_el.child(
                div()
                    .flex()
                    .items_center()
                    .gap(px(10.))
                    .child(div().flex_1().min_w_0().truncate().child(status_text))
                    .child(
                        button(
                            "source-logout",
                            "退出登录",
                            palette,
                            !busy,
                            cx.listener(move |shell, _, _, cx| {
                                shell.logout_source(source_id.clone(), cx);
                            }),
                        )
                        .h(CONTROL_HEIGHT)
                        .px(px(12.))
                        .child("退出登录"),
                    ),
            );
        } else if let (Some(u), Some(p)) = (user_input, pass_input) {
            let u_submit = u.clone();
            let p_submit = p.clone();
            let id_submit = id.clone();
            let u_btn = u.clone();
            let p_btn = p.clone();
            let id_btn = id.clone();
            box_el = box_el
                .child(
                    div()
                        .text_color(palette.muted)
                        .child("登录账号以同步云端收藏"),
                )
                .child(
                    div()
                        .flex()
                        .flex_wrap()
                        .items_center()
                        .gap(px(8.))
                        .child(input::field(
                            u,
                            "账号 / 邮箱",
                            palette,
                            window,
                            cx,
                            |_, _, _| {},
                        ))
                        .child(input::field(
                            p,
                            "密码",
                            palette,
                            window,
                            cx,
                            move |shell, _, cx| {
                                let user = u_submit.read(cx).text.clone();
                                let pass = p_submit.read(cx).text.clone();
                                shell.login_source_password(id_submit.clone(), &user, pass, cx);
                            },
                        ))
                        .child(
                            primary_button(
                                "source-login",
                                "登录",
                                palette,
                                !busy,
                                cx.listener(move |shell, _, _, cx| {
                                    let user = u_btn.read(cx).text.clone();
                                    let pass = p_btn.read(cx).text.clone();
                                    shell.login_source_password(id_btn.clone(), &user, pass, cx);
                                }),
                            )
                            .h(CONTROL_HEIGHT)
                            .px(px(12.))
                            .child("登录"),
                        ),
                );
        } else if !cookie_inputs.is_empty() {
            box_el = box_el.child(
                div()
                    .text_color(palette.muted)
                    .child("使用 Cookie 登录以同步云端收藏"),
            );
            for (name, field_entity) in cookie_inputs {
                box_el = box_el.child(
                    div()
                        .flex()
                        .items_center()
                        .gap(px(8.))
                        .child(
                            div()
                                .w(px(120.))
                                .flex_none()
                                .truncate()
                                .text_color(palette.muted)
                                .child(name.clone()),
                        )
                        .child(input::field(
                            field_entity,
                            "输入值",
                            palette,
                            window,
                            cx,
                            |_, _, _| {},
                        )),
                );
            }
            let entities: Vec<_> = cookie_inputs.iter().map(|(_, e)| e.clone()).collect();
            let id_btn = id.clone();
            box_el = box_el.child(
                div().flex().justify_end().child(
                    primary_button(
                        "source-cookie-login",
                        "验证并登录",
                        palette,
                        !busy,
                        cx.listener(move |shell, _, _, cx| {
                            let vals = entities.iter().map(|e| e.read(cx).text.clone()).collect();
                            shell.login_source_cookies(id_btn.clone(), vals, cx);
                        }),
                    )
                    .h(CONTROL_HEIGHT)
                    .px(px(12.))
                    .child("验证并登录"),
                ),
            );
        } else {
            box_el = box_el.child(
                div()
                    .text_color(palette.muted)
                    .child("此漫画源仅支持网页端登录，暂不支持自动同步云端收藏。"),
            );
        }
        Some(box_el)
    }

    /// Window-coordinate overlay for the dragged source row so it floats above
    /// scroll containers without double-applying the settings column's origin.
    pub(in crate::views) fn source_drag_overlay(
        &self,
        palette: ThemePalette,
        cx: &Context<Self>,
    ) -> Option<Div> {
        let drag = self.settings.sources.drag.as_ref()?;
        let record = self.explore.installed.get(drag.from)?;
        let bounds = self.settings.sources.row_bounds.borrow();
        let top = drag.floating_top(&bounds);
        let card = self
            .managed_row_body(record, drag.from, true, palette, cx)
            .px(px(6.))
            .bg(palette.elevated)
            .rounded(px(10.))
            .border_1()
            .border_color(palette.accent)
            .shadow(vec![
                BoxShadow::new(px(0.), px(8.), palette.shadow.into()).blur_radius(px(22.)),
            ]);
        Some(
            div()
                .absolute()
                .left(drag.row_origin_x)
                .top(top)
                .w(drag.row_width)
                .child(card),
        )
    }

    fn managed_row_slot(
        &self,
        r: &InstalledSourceRecord,
        i: usize,
        drag: Option<&SourceDrag>,
        palette: ThemePalette,
        cx: &Context<Self>,
    ) -> gpui::AnyElement {
        let is_dragged = drag.is_some_and(|d| d.from == i);
        let body = div()
            .child(self.managed_row_body(r, i, false, palette, cx))
            .when(self.explore.broken.contains_key(&r.id), |el| {
                el.child("加载失败")
            });
        // Wrap in a stationary outer slot div so `row_bounds` always measures
        // the true scrolled slot positions independently of the animated body.
        let inner = if is_dragged {
            body.opacity(0.).into_any_element()
        } else if let Some(drag) = drag
            && let Some(&(start_y, end_y)) = drag.shifts.get(i)
        {
            if (start_y - end_y).abs() > 0.5 {
                body.with_animation(
                    ("source-shift", (drag.anim_gen << 16) | (i as u64 & 0xffff)),
                    Animation::new(Duration::from_millis(SHIFT_ANIM_MS)).with_easing(ease_in_out),
                    move |el, delta| {
                        let y = start_y + (end_y - start_y) * delta;
                        el.relative().top(px(y))
                    },
                )
                .into_any_element()
            } else if end_y.abs() > 0.5 {
                body.relative().top(px(end_y)).into_any_element()
            } else {
                body.into_any_element()
            }
        } else {
            body.into_any_element()
        };
        div().w_full().child(inner).into_any_element()
    }

    fn managed_row_body(
        &self,
        r: &InstalledSourceRecord,
        i: usize,
        floating: bool,
        palette: ThemePalette,
        cx: &Context<Self>,
    ) -> Div {
        let ready = !self.explore.restoring.contains(&r.id);
        let enabled = !floating && ready && self.explore.mutation.is_none();
        let id = r.id.clone();
        let toggle = r.clone();
        let label = if !ready {
            "加载中…"
        } else if r.enabled {
            "停用"
        } else {
            "启用"
        };
        let configurable = self.explore.loaded.get(&id).is_some_and(|info| {
            !info.settings.is_empty()
                || info.account.has_password_login
                || !info.account.cookie_fields.is_empty()
                || info.account.has_webview_login
        });
        let action = cx.listener(move |shell, _, _, cx| {
            shell.change_source(Change::Toggle(toggle.clone()), cx);
        });
        let toggle_id = if floating {
            ("toggle-float", i)
        } else {
            ("toggle", i)
        };
        let switch = if r.enabled {
            button(toggle_id, label, palette, enabled, action)
                .bg(palette.hover)
                .justify_end()
        } else {
            button(toggle_id, label, palette, enabled, action)
                .border_1()
                .border_color(palette.rule_strong)
        }
        .w(px(34.))
        .h(px(20.))
        .px(px(if r.enabled { 3. } else { 2. }))
        .child(div().size(px(14.)).rounded_full().bg(if r.enabled {
            palette.ink
        } else {
            palette.muted
        }));

        let grip_color = if floating {
            palette.accent
        } else {
            palette.muted
        };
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
                        cx.listener(move |shell, event: &MouseDownEvent, _, cx| {
                            let bounds = shell.settings.sources.row_bounds.borrow();
                            shell.settings.sources.drag =
                                Some(SourceDrag::start(i, event.position.y, &bounds));
                            cx.stop_propagation();
                            cx.notify();
                        }),
                    )
            })
            .child(icon("M4 9h16 M4 15h16", grip_color, 16.));
        let settings_id = if floating {
            ("settings-float", i)
        } else {
            ("settings", i)
        };
        row()
            .rounded(px(10.))
            .child(grip)
            .child(source_title(&r.name, &r.version, palette))
            .child(
                button(
                    settings_id,
                    "设置",
                    palette,
                    enabled && configurable,
                    cx.listener(move |shell, _, _, cx| shell.open_source_settings(id.clone(), cx)),
                )
                .h(CONTROL_HEIGHT)
                .px(px(10.))
                .child("设置"),
            )
            .child(switch)
            .when(enabled, |el| {
                let target = r.clone();
                el.context_menu(cx, move |shell, position| {
                    let record = target.clone();
                    let mut menu = ContextMenu::new(position);
                    if record.source_url.is_some() || !shell.config.custom_catalogs.is_empty() {
                        let check = record.clone();
                        menu = menu.item("检查更新", move |shell, _, cx| {
                            shell.change_source(
                                Change::CheckUpdate {
                                    record: check.clone(),
                                    catalog_urls: shell.update_catalog_urls(),
                                },
                                cx,
                            );
                        });
                    }
                    menu.item("卸载", move |shell, _, cx| {
                        shell.change_source(Change::Remove(record.clone()), cx);
                    })
                })
            })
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
    fn catalog_applies_valid_urls_and_restores_default() -> anyhow::Result<()> {
        let dir = tempfile::tempdir()?;
        let paths = AppPaths::under_root(dir.path());
        paths.ensure_all()?;
        gpui_platform::headless().run(move |cx| {
            let store = ConfigStore::new(paths.config_file());
            let shell = cx.new(|cx| AppShell::new(AppConfig::default(), store, &paths, cx));
            // Run before startup installs the source manager so no requests leave the test.
            shell.update(cx, |s, cx| {
                s.mode_menu = crate::views::mode_picker::ModeMenu::Main;
                s.show_catalog(cx);
                assert!(!s.mode_menu.dismiss());
                s.import_dialog(cx);
                assert_eq!(s.dialog_buttons.len(), 2);
                let Some(Dialog::Import { name, url }) = &s.dialog else {
                    panic!("missing import dialog")
                };
                let input = url.clone();
                name.update(cx, |field, cx| field.set_text("示例".into(), cx));
                input.update(cx, |field, cx| field.set_text("file:///bad".into(), cx));
                s.submit_dialog(cx);
                assert_eq!(s.config.custom_catalogs, []);
                assert!(s.toast.message.is_some());
                assert!(s.dialog.is_some());
                let url = "https://example.org/repo/index.json";
                input.update(cx, |field, cx| field.set_text(format!(" {url} "), cx));
                s.submit_dialog(cx);
                assert!(s.dialog.is_none());
                assert_eq!(s.config.custom_catalogs[0].url, url);
                s.import_dialog(cx);
                let Some(Dialog::Import { name, url }) = &s.dialog else {
                    panic!("missing dialog")
                };
                name.update(cx, |field, cx| field.set_text("重复".into(), cx));
                url.update(cx, |field, cx| {
                    field.set_text("https://EXAMPLE.org:443/repo/index.json#same".into(), cx);
                });
                s.submit_dialog(cx);
                assert!(s.dialog.is_some());
                assert_eq!(s.config.custom_catalogs.len(), 1);
                let id = s.config.custom_catalogs[0].id.clone();
                assert_eq!(s.config.active_catalog.as_ref(), Some(&id));
                let _ = s.source_settings_page(ThemePalette::from(s.config.theme), None, cx);
                s.open_dialog(
                    Dialog::DeleteCatalog {
                        id,
                        name: "示例".into(),
                    },
                    cx,
                );
                s.submit_dialog(cx);
                assert!(s.config.active_catalog.is_none());
                assert_eq!(s.config.custom_catalogs, []);
                s.import_dialog(cx);
                s.dismiss_overlays();
                assert!(s.dialog.is_none());
                s.toast.dismiss();
                assert!(s.toast.message.is_none());
            });
            cx.spawn(async move |cx| {
                shell.update(cx, AppShell::take_pending_saves).await;
                shell.update(cx, AppShell::close_services).await;
                cx.update(|cx| cx.quit());
            })
            .detach();
        });
        Ok(())
    }

    #[test]
    fn variable_height_reorder_layout_never_overlaps() {
        let bounds = [(-20., 38.), (24., 72.), (102., 38.)].map(|(top, height)| {
            Bounds::new(
                gpui::point(px(0.), px(top)),
                gpui::size(px(200.), px(height)),
            )
        });
        // Drag first row (38px) to the end (index 2).
        let (shifts, guide_y) = compute_reordered_layout(&bounds, 0, 2);
        // Reordered tops relative to row 0 (-20): row 1 at 0..72, row 2 at 78..116, guide at 122..160.
        assert!((shifts[1] - (-44.)).abs() < f32::EPSILON);
        assert!((shifts[2] - (-44.)).abs() < f32::EPSILON);
        assert!((guide_y - 122.).abs() < f32::EPSILON);
        let row1_top = (24. - (-20.)) + shifts[1];
        let row1_bottom = row1_top + 72.;
        let row2_top = (102. - (-20.)) + shifts[2];
        let row2_bottom = row2_top + 38.;
        assert!(row1_bottom + ROW_GAP <= row2_top + f32::EPSILON);
        assert!(row2_bottom + ROW_GAP <= guide_y + f32::EPSILON);
    }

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

    #[cfg(debug_assertions)]
    #[gpui::test]
    fn manual_picker_works_while_preferred_source_restores(cx: &mut gpui::TestAppContext) {
        use crate::{router::Route, sources::SourceInfo};
        use koma_core::{SourceDescriptor, SourceKind};
        let Ok(root) = tempfile::tempdir() else {
            panic!("temp dir")
        };
        let paths = AppPaths::under_root(root.path());
        let a = SourceId("alpha".into());
        let b = SourceId("beta".into());
        let info = |id: &SourceId| SourceInfo {
            descriptor: SourceDescriptor {
                id: id.clone(),
                name: id.0.clone(),
                version: "1".into(),
                kind: SourceKind::VeneraJs,
                capabilities: koma_core::SourceCapabilities::default(),
            },
            settings: vec![],
            pages: vec![],
            search: vec![],
            account: koma_core::SourceAccountSpec::default(),
            account_status: crate::sources::AccountStatus::default(),
        };
        let (shell, cx) = cx.add_window_view(|window, cx| {
            let config = AppConfig {
                active_source: Some(a.0.clone()),
                ..AppConfig::default()
            };
            let mut s = AppShell::new(config, ConfigStore::new(paths.config_file()), &paths, cx);
            s.persistence.pending = None;
            for id in [&a, &b] {
                s.explore.installed.push(InstalledSourceRecord {
                    id: id.clone(),
                    name: id.0.clone(),
                    version: "1".into(),
                    script_file: format!("{}.js", id.0),
                    source_url: None,
                    enabled: true,
                    added_at_unix: 1,
                    sort_order: 0,
                });
            }
            s.explore.restoring.insert(a.clone());
            s.explore.loaded.insert(b.clone(), info(&b));
            s.select_restored_source(cx);
            s.navigate(Route::Explore, window, cx);
            s
        });
        assert!(shell.read_with(cx, |s, _| s.explore.active.is_none()));
        assert!(cx.debug_bounds("source-picker").is_some());
        shell.update(cx, |s, cx| {
            s.history.navigate(Route::Favorites);
            s.load_route(cx);
        });
        cx.run_until_parked();
        let Some(trigger) = cx.debug_bounds("source-picker") else {
            panic!("favorites picker")
        };
        cx.simulate_click(trigger.center(), gpui::Modifiers::none());
        let Some(menu) = cx.debug_bounds("source-popover") else {
            panic!("choices")
        };
        cx.simulate_click(
            menu.origin + gpui::point(px(24.), px(18.)),
            gpui::Modifiers::none(),
        );
        shell.update(cx, |s, cx| {
            assert_eq!(s.explore.active.as_ref(), Some(&b));
            s.explore.restoring.remove(&a);
            s.explore.loaded.insert(a.clone(), info(&a));
            s.select_restored_source(cx);
            assert_eq!(s.explore.active.as_ref(), Some(&b));
            assert_eq!(s.config.active_source.as_deref(), Some("beta"));

            // If the active source is removed while another restore is pending,
            // a failed last restore must clear the obsolete preference.
            s.explore.loaded.clear();
            s.explore.installed.retain(|r| r.id != b);
            s.explore.restoring.insert(a.clone());
            s.activate_source(None, cx);
            assert_eq!(s.config.active_source.as_deref(), Some("beta"));
            s.explore.restoring.remove(&a);
            s.select_restored_source(cx);
            assert_eq!(s.config.active_source, None);
        });
    }

    #[test]
    fn mutations_respect_newer_selections_and_shutdown_persists_the_last_install()
    -> anyhow::Result<()> {
        let root = tempfile::tempdir()?;
        let paths = AppPaths::under_root(root.path());
        paths.ensure_all()?;
        let script = |name: &str| root.path().join(format!("{name}.js"));
        for name in ["alpha", "beta", "gamma", "delta"] {
            std::fs::write(
                script(name),
                format!(
                    r#"class Demo extends ComicSource {{
                key="{name}"
                name="{name}"
                version="1"
            }}"#
                ),
            )?;
        }
        let files = ["alpha", "beta", "gamma", "delta"].map(script);
        let store = ConfigStore::new(paths.config_file());
        let saved = store.clone();
        gpui_platform::headless().run(move |cx| {
            let shell = cx.new(|cx| AppShell::new(AppConfig::default(), store, &paths, cx));
            cx.spawn(async move |cx| {
                if let Some(start) = shell.update(cx, |s, _| s.persistence.pending.take()) {
                    start.await;
                }
                let [a, b, c, d] = files;
                for script in [a, b] {
                    if let Some(task) = shell.update(cx, |s, cx| {
                        s.change_source(Change::Import(script), cx);
                        s.explore.mutation.take()
                    }) {
                        task.await;
                    }
                }
                if let Some(task) = shell.update(cx, |s, cx| {
                    s.change_source(Change::Import(c), cx);
                    s.select_source(Some(SourceId("alpha".into())), cx);
                    s.explore.mutation.take()
                }) {
                    task.await;
                }
                shell
                    .update(cx, |s, cx| {
                        assert!(s.explore.loaded.contains_key(&SourceId("gamma".into())));
                        assert_eq!(s.config.active_source.as_deref(), Some("alpha"));
                        s.change_source(Change::Import(d), cx);
                        s.take_pending_saves(cx)
                    })
                    .await;
                shell.update(cx, AppShell::close_services).await;
                cx.update(|cx| cx.quit());
            })
            .detach();
        });
        assert_eq!(saved.load()?.active_source.as_deref(), Some("delta"));
        Ok(())
    }

    #[test]
    fn preferred_source_waits_for_restore_then_falls_back_in_installed_order() {
        let [a, b, c] = ["a", "b", "c"].map(|key| SourceId(key.into()));
        let mut records = [&c, &a, &b].map(|id| InstalledSourceRecord {
            id: id.clone(),
            name: id.0.clone(),
            version: "1".into(),
            script_file: String::new(),
            source_url: None,
            enabled: true,
            added_at_unix: 1,
            sort_order: 0,
        });
        let choose =
            |rows: &[InstalledSourceRecord], key, pending: &[SourceId], ready: &[&SourceId]| {
                restored_source(rows, key, &pending.iter().cloned().collect(), |id| {
                    ready.contains(&id)
                })
            };
        assert_eq!(
            choose(&records, Some("a"), &[a.clone(), c.clone()], &[&b]),
            None
        );
        assert_eq!(
            choose(&records, Some("a"), std::slice::from_ref(&c), &[&a, &b]),
            Some(a.clone())
        );
        assert_eq!(choose(&records, Some("a"), &[], &[&b]), Some(b.clone()));
        assert_eq!(
            choose(&records, None, std::slice::from_ref(&c), &[&b]),
            None
        );
        assert_eq!(
            choose(&records, Some("missing"), &[], &[&b, &c]),
            Some(c.clone())
        );
        records[1].enabled = false;
        assert_eq!(choose(&records, Some("a"), &[], &[&a, &b]), Some(b));
    }

    #[test]
    fn up_to_date_notice_prefixes_only_bare_versions() {
        for version in ["2", "v2", "V2"] {
            assert_eq!(
                update_notice("Demo", version),
                format!(
                    "「Demo」已是最新版本（{}2）。",
                    if version == "V2" { "V" } else { "v" }
                )
            );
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
                    assert!(s.toast.message.is_some());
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
    fn replacement_confirmation_expires_on_navigation_or_source_change() -> anyhow::Result<()> {
        use crate::router::Route;
        let dir = tempfile::tempdir()?;
        let paths = AppPaths::under_root(dir.path());
        paths.ensure_all()?;
        let script = dir.path().join("demo.js");
        std::fs::write(
            &script,
            r#"class Demo extends ComicSource {
            key="demo"
            name="Demo"
            version="1"
        }"#,
        )?;
        gpui_platform::headless().run(move |cx| {
            let store = ConfigStore::new(paths.config_file());
            let shell = cx.new(|cx| AppShell::new(AppConfig::default(), store, &paths, cx));
            cx.spawn(async move |cx| {
                if let Some(start) = shell.update(cx, |s, _| s.persistence.pending.take()) {
                    start.await;
                }
                for step in 0..3 {
                    if let Some(import) = shell.update(cx, |s, cx| {
                        s.history.navigate(Route::Settings);
                        s.change_source(Change::Import(script.clone()), cx);
                        if step == 1 {
                            s.history.navigate(Route::Favorites);
                            s.dismiss_overlays();
                            s.history.navigate(Route::Settings);
                        }
                        s.explore.mutation.take()
                    }) {
                        import.await;
                    }
                    shell.update(cx, |s, cx| {
                        if step == 2 {
                            assert!(matches!(s.dialog, Some(Dialog::Replace { .. })));
                            s.on_source_auth_changed(&SourceId("demo".into()), cx);
                        }
                        assert!(s.dialog.is_none());
                    });
                }
                shell.update(cx, AppShell::close_services).await;
                cx.update(|cx| cx.quit());
            })
            .detach();
        });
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
                    assert!(s.explore.loaded.contains_key(&id), "{:?}", s.toast.message);
                    s.dropdown.open = Some(crate::views::dropdown::DropdownKind::Source);
                    let _ = s.running_head(
                        &s.explore.loaded[&id],
                        ThemePalette::from(s.config.theme),
                        cx,
                    );
                    s.activate_source(None, cx);
                    assert!(s.dropdown.open.is_none());
                    s.mode_menu = crate::views::mode_picker::ModeMenu::Continuous;
                    s.open_source_settings(id.clone(), cx);
                    assert!(!s.mode_menu.dismiss());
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
