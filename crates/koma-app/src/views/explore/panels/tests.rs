use super::drag::{ROW_GAP, compute_reordered_layout};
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
            s.popover =
                crate::views::shell::ActivePopover::Mode(crate::views::mode_picker::ModeMenu::Main);
            s.show_catalog(cx);
            assert!(!s.popover.is_open());
            s.import_dialog(cx);
            assert!(s.dialog.take_focus_request());
            let Some(Dialog::Import { name, url }) = s.dialog.current() else {
                panic!("missing import dialog")
            };
            let input = url.clone();
            name.update(cx, |field, cx| field.set_text("示例".into(), cx));
            input.update(cx, |field, cx| field.set_text("file:///bad".into(), cx));
            s.submit_dialog(cx);
            assert_eq!(s.config.custom_catalogs, []);
            assert!(s.toast.message.is_some());
            assert!(s.dialog.current().is_some());
            let url = "https://example.org/repo/index.json";
            input.update(cx, |field, cx| field.set_text(format!(" {url} "), cx));
            s.submit_dialog(cx);
            assert!(s.dialog.current().is_none());
            assert_eq!(s.config.custom_catalogs[0].url, url);
            s.import_dialog(cx);
            let Some(Dialog::Import { name, url }) = s.dialog.current() else {
                panic!("missing dialog")
            };
            name.update(cx, |field, cx| field.set_text("重复".into(), cx));
            url.update(cx, |field, cx| {
                field.set_text("https://EXAMPLE.org:443/repo/index.json#same".into(), cx);
            });
            s.submit_dialog(cx);
            assert!(s.dialog.current().is_some());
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
            assert!(s.dialog.current().is_none());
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
    use crate::{router::Route, views::test_source as info};
    let Ok(root) = tempfile::tempdir() else {
        panic!("temp dir")
    };
    let paths = AppPaths::under_root(root.path());
    let a = SourceId("alpha".into());
    let b = SourceId("beta".into());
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
fn mutations_respect_newer_selections_and_shutdown_persists_the_last_install() -> anyhow::Result<()>
{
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
                        assert!(matches!(s.dialog.current(), Some(Dialog::Replace { .. })));
                        s.on_source_auth_changed(&SourceId("demo".into()), cx);
                    }
                    assert!(s.dialog.current().is_none());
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
                s.popover = crate::views::shell::ActivePopover::Dropdown(
                    crate::views::dropdown::DropdownKind::Source,
                );
                let _ = s.running_head(
                    &s.explore.loaded[&id],
                    ThemePalette::from(s.config.theme),
                    cx,
                );
                s.activate_source(None, cx);
                assert!(!s.popover.is_open());
                s.popover = crate::views::shell::ActivePopover::Mode(
                    crate::views::mode_picker::ModeMenu::Continuous,
                );
                s.open_source_settings(id.clone(), cx);
                assert!(!s.popover.is_open());
                s.settings.sources.panel_job.take()
            });
            if let Some(opening) = opening {
                opening.await;
            }
            let (input, first) = shell.update(cx, |s, cx| {
                assert!(s.explore.active.is_none());
                let Some(Panel::Settings { fields, values, .. }) = &s.settings.sources.panel else {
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
                let Some(Panel::Settings { fields, values, .. }) = &s.settings.sources.panel else {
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

#[gpui::test]
fn escape_preserves_catalog_account_and_setting_edits_and_busy_enter_is_ignored(
    cx: &mut gpui::TestAppContext,
) {
    use crate::router::Route;
    use koma_core::{CatalogSource, SourceSettingKind, SourceSettingSpec};
    let Ok(root) = tempfile::tempdir() else {
        panic!("temp directory")
    };
    let paths = AppPaths::under_root(root.path());
    let (shell, cx) = cx.add_window_view(|window, cx| {
        let mut s = AppShell::new(
            AppConfig::default(),
            ConfigStore::new(paths.config_file()),
            &paths,
            cx,
        );
        s.persistence.pending = None;
        window.focus(&s.focus_handle(), cx);
        s.history.navigate(Route::Settings);
        s.config.custom_catalogs.push(CatalogSource {
            id: "demo".into(),
            name: "Demo".into(),
            url: "https://demo.invalid/index.json".into(),
        });
        s.config.active_catalog = Some("demo".into());
        s.show_catalog(cx);
        s.settings.sources.panel_job = None;
        s
    });
    let filter = shell.read_with(cx, |s, _| {
        let Some(Panel::Catalog { filter, .. }) = &s.settings.sources.panel else {
            panic!("catalog")
        };
        filter.clone()
    });
    let check_escape = |field: &Entity<Input>, cx: &mut gpui::VisualTestContext| {
        cx.run_until_parked();
        cx.update(|window, cx| {
            field.update(cx, |input, cx| {
                input.focus_and_select_all(window, cx);
                input.replace(None, "未保存", true, None, cx);
            });
        });
        cx.run_until_parked();
        cx.simulate_keystrokes("escape");
        cx.update(|window, cx| {
            let input = field.read(cx);
            assert!(input.is_focused(window) && !input.composing());
            assert_eq!(input.text, "未保存");
            assert!(shell.read(cx).settings.sources.has_panel());
        });
        cx.simulate_keystrokes("escape");
        cx.update(|window, cx| {
            assert!(!field.read(cx).is_focused(window));
            assert_eq!(field.read(cx).text, "未保存");
            assert!(shell.read(cx).settings.sources.has_panel());
        });
    };
    check_escape(&filter, cx);
    cx.simulate_keystrokes("escape");
    let (account, password, setting) = shell.update(cx, |s, cx| {
        assert!(!s.settings.sources.has_panel());
        let id = SourceId("demo".into());
        let mut info = crate::views::test_source(&id);
        info.account.has_password_login = true;
        info.settings.push(SourceSettingSpec {
            key: "base".into(),
            title: "地址".into(),
            kind: SourceSettingKind::Input { validator: None },
            default_value: Value::Null,
        });
        s.explore.loaded.insert(id.clone(), info);
        let user = Input::new(String::new(), cx);
        let pass = Input::password(String::new(), cx);
        let field = Input::new(String::new(), cx);
        s.settings.sources.panel = Some(Panel::Settings {
            id,
            values: HashMap::from([("base".into(), Value::Null)]),
            fields: HashMap::from([("base".into(), field.clone())]),
            account_user: Some(user.clone()),
            account_pass: Some(pass.clone()),
            cookie_inputs: vec![],
        });
        cx.notify();
        (user, pass, field)
    });
    cx.run_until_parked();
    cx.update(|window, _| window.activate_window());
    cx.run_until_parked();
    cx.update(|window, cx| account.update(cx, |input, cx| input.focus(window, cx)));
    cx.run_until_parked();
    cx.simulate_keystrokes("tab");
    cx.update(|window, cx| {
        assert!(password.read(cx).is_focused(window));
        assert!(password.read(cx).blinking());
        assert!(!account.read(cx).blinking());
    });
    for field in [&account, &password, &setting] {
        check_escape(field, cx);
    }
    cx.update(|window, cx| {
        setting.update(cx, |input, cx| input.focus(window, cx));
        shell.update(cx, |s, cx| {
            s.explore.mutation = Some(gpui::Task::ready(()));
            cx.notify();
        });
    });
    cx.run_until_parked();
    cx.simulate_keystrokes("enter enter");
    shell.update(cx, |s, _| {
        assert_eq!(s.explore.mutation_gen, 0);
        s.explore.mutation = None;
    });
    cx.simulate_keystrokes("enter");
    assert_eq!(shell.read_with(cx, |s, _| s.explore.mutation_gen), 1);
}
