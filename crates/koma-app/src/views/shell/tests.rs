use super::*;
use koma_core::{ChapterId, DownloadStatus, DownloadTask, PageLocation, PageRef, SourceId};
use koma_storage::{LibraryDb, downloads::DownloadStore};

#[cfg(debug_assertions)]
#[gpui::test]
fn list_backdrops_absorb_outside_clicks(cx: &mut gpui::TestAppContext) {
    use crate::views::dropdown::DropdownKind;
    use gpui::{Modifiers, MouseButton, point};
    let Ok(root) = tempfile::tempdir() else {
        panic!("temp directory")
    };
    let paths = AppPaths::under_root(root.path());
    let (shell, cx) = cx.add_window_view(|window, cx| {
        let config = AppConfig {
            last_tab: koma_core::SidebarTab::Settings,
            ..AppConfig::default()
        };
        let mut shell = AppShell::new(config, ConfigStore::new(paths.config_file()), &paths, cx);
        shell.persistence.pending = None;
        window.focus(&shell.focus_handle(), cx);
        shell
    });
    let sidebar = point(px(24.), px(18.));
    let modifiers = Modifiers::none();
    for button in [MouseButton::Left, MouseButton::Middle, MouseButton::Right] {
        shell.update(cx, |s, cx| {
            s.popover = crate::views::shell::ActivePopover::Dropdown(DropdownKind::Style);
            cx.notify();
        });
        cx.run_until_parked();
        assert!(cx.debug_bounds("source-popover").is_some());
        cx.simulate_mouse_down(sidebar, button, modifiers);
        cx.simulate_mouse_up(sidebar, button, modifiers);
        shell.read_with(cx, |s, _| {
            assert!(!s.popover.is_open());
            assert!(!s.config.sidebar_collapsed);
        });
    }
    let wheel = |position| gpui::ScrollEvent {
        position,
        delta: gpui::ScrollDelta::Lines(point(0., -1.)),
        ..gpui::ScrollEvent::default()
    };
    let Some(mode) = cx.debug_bounds("reading-mode") else {
        panic!("reading mode")
    };
    cx.simulate_click(mode.center(), modifiers);
    let Some(main) = cx.debug_bounds("reading-mode-menu") else {
        panic!("main panel")
    };
    cx.simulate_event(wheel(main.center()));
    assert!(shell.read_with(cx, |s, _| !s.popover.is_open()));
    cx.simulate_click(mode.center(), modifiers);
    cx.simulate_click(main.origin + point(px(28.), px(45.)), modifiers);
    assert!(cx.debug_bounds("continuous-menu").is_some());
    cx.simulate_click(sidebar, modifiers);
    shell.read_with(cx, |s, _| {
        assert!(!s.popover.is_open());
        assert!(!s.config.sidebar_collapsed);
    });
    cx.simulate_click(mode.center(), modifiers);
    cx.simulate_click(main.origin + point(px(28.), px(45.)), modifiers);
    let Some(side) = cx.debug_bounds("continuous-menu") else {
        panic!("submenu")
    };
    cx.simulate_click(side.origin + point(px(24.), px(18.)), modifiers);
    shell.read_with(cx, |s, _| {
        assert!(!s.popover.is_open());
        assert_eq!(
            s.config.default_reading_mode,
            ReadingMode::HorizontalContinuous
        );
    });
    let Some(font) = cx.debug_bounds("font-trigger") else {
        panic!("font trigger")
    };
    cx.simulate_click(font.center(), modifiers);
    let Some(panel) = cx.debug_bounds("font-picker") else {
        panic!("font panel")
    };
    cx.simulate_click(panel.origin + point(px(20.), px(18.)), modifiers);
    assert!(shell.read_with(cx, |s, _| matches!(s.popover, ActivePopover::Font(_))));
    cx.simulate_click(sidebar, modifiers);
    shell.read_with(cx, |s, _| {
        assert!(!matches!(s.popover, ActivePopover::Font(_)));
        assert!(!s.config.sidebar_collapsed);
    });
    shell.update(cx, |s, cx| {
        s.popover = crate::views::shell::ActivePopover::Dropdown(DropdownKind::Style);
        s.context_menu = ui::ContextMenu::new(point(px(600.), px(300.)))
            .item("test", |_, _, _| panic!("unexpected action"));
        cx.notify();
    });
    cx.run_until_parked();
    let Some(menu) = cx.debug_bounds("source-popover") else {
        panic!("dropdown")
    };
    cx.simulate_click(menu.origin + point(px(12.), px(45.)), modifiers);
    shell.read_with(cx, |s, _| {
        assert!(!s.context_menu.is_open() && !s.popover.is_open());
        assert_eq!(s.config.theme_style, koma_core::ThemeStyle::Monochrome);
    });
    // Exercise the real stacked catalog menu and its destructive confirmation.
    shell.update(cx, |s, cx| {
        s.config.custom_catalogs.push(koma_core::CatalogSource {
            id: "test".into(),
            name: "Test".into(),
            url: "https://demo/index.json".into(),
        });
        s.show_catalog(cx);
        s.popover = crate::views::shell::ActivePopover::Dropdown(DropdownKind::Catalog);
        cx.notify();
    });
    cx.run_until_parked();
    let Some(catalog) = cx.debug_bounds("source-popover") else {
        panic!("catalog")
    };
    let row = catalog.origin + point(px(24.), px(18.));
    cx.simulate_mouse_down(row, MouseButton::Right, modifiers);
    cx.simulate_mouse_up(row, MouseButton::Right, modifiers);
    let Some(context) = cx.debug_bounds("context-menu") else {
        panic!("context")
    };
    cx.simulate_event(wheel(context.center()));
    assert!(shell.read_with(cx, |s, _| !s.context_menu.is_open()));
    shell.update(cx, |s, cx| {
        s.popover = crate::views::shell::ActivePopover::Dropdown(DropdownKind::Catalog);
        cx.notify();
    });
    cx.run_until_parked();
    cx.simulate_mouse_down(row, MouseButton::Right, modifiers);
    cx.simulate_mouse_up(row, MouseButton::Right, modifiers);
    cx.simulate_click(context.center(), modifiers);
    shell.read_with(cx, |s, _| {
        assert!(matches!(
            s.dialog.current(),
            Some(crate::views::dialogs::Dialog::DeleteCatalog { .. })
        ));
        assert!(!s.context_menu.is_open() && !s.popover.is_open());
    });
    cx.simulate_keystrokes("escape");
    for scroll in [true, false] {
        shell.update(cx, |s, cx| {
            s.popover = crate::views::shell::ActivePopover::Dropdown(DropdownKind::Catalog);
            cx.notify();
        });
        cx.run_until_parked();
        if scroll {
            cx.simulate_event(gpui::ScrollEvent {
                position: sidebar,
                delta: gpui::ScrollDelta::Lines(point(0., -1.)),
                ..gpui::ScrollEvent::default()
            });
        } else {
            cx.simulate_keystrokes("escape");
        }
        assert!(shell.read_with(cx, |s, _| !s.popover.is_open()
            && s.dialog.current().is_none()));
    }
    // A normal click on the exact same control must work after dismissal.
    cx.simulate_click(sidebar, modifiers);
    assert!(shell.read_with(cx, |s, _| s.config.sidebar_collapsed));
}

#[test]
fn restart_restores_window_and_only_top_level_navigation() -> anyhow::Result<()> {
    use koma_core::SidebarTab;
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
            favorites={loadComics:()=>({comics:[{id:"book",title:"Book"}],maxPage:1})}
        }"#,
    )?;
    let db = LibraryDb::open(paths.library_db(), paths.favorite_images_dir())?;
    let manager = SourceManager::new(db, &paths.sources_dir())?;
    manager.change(
        crate::sources::Change::Import(script),
        1,
        &std::collections::HashSet::new(),
    )?;
    drop(manager);
    gpui_platform::headless().run(move |cx| {
        let store = ConfigStore::new(paths.config_file());
        let shell = cx.new(|cx| AppShell::new(AppConfig::default(), store.clone(), &paths, cx));
        cx.spawn(async move |cx| {
            if let Some(start) = shell.update(cx, |s, _| s.persistence.pending.take()) {
                start.await;
            }
            let id = ComicId {
                source_id: SourceId("demo".into()),
                raw_id: "book".into(),
            };
            let state = WindowState {
                width: 930.,
                height: 610.,
                maximized: true,
            };
            let save = shell.update(cx, |s, cx| {
                s.history.navigate(Route::Downloads);
                s.remember_sidebar_tab(cx);
                s.history.navigate(Route::Favorites);
                s.remember_sidebar_tab(cx);
                s.history.navigate(Route::ComicDetail(id.clone()));
                s.history.navigate(Route::Reader {
                    comic_id: id.clone(),
                    chapter_id: ChapterId("1".into()),
                });
                s.remember_sidebar_tab(cx);
                s.pending_window = Some(state);
                s.take_pending_saves(cx)
            });
            save.await;
            shell.update(cx, AppShell::close_services).await;
            drop(shell);
            let Ok(saved) = store.load() else {
                panic!("missing config")
            };
            assert_eq!(saved.window, Some(state));
            assert_eq!(saved.last_tab, SidebarTab::Favorites);
            let restored = cx.update(|cx| cx.new(|cx| AppShell::new(saved, store, &paths, cx)));
            if let Some(start) = restored.update(cx, |s, _| s.persistence.pending.take()) {
                start.await;
            }
            let start = std::time::Instant::now();
            while !cx.update(|cx| restored.read(cx).gallery.has_remote_favorite(&id)) {
                assert!(start.elapsed() < std::time::Duration::from_secs(10));
                cx.background_executor()
                    .timer(std::time::Duration::from_millis(10))
                    .await;
            }
            restored.update(cx, |s, _| {
                assert_eq!(s.history.current(), &Route::Favorites);
                assert!(!s.history.can_go_back() && !s.history.can_go_forward());
                assert!(s.reader.is_none() && s.detail.is_none() && s.downloads.is_some());
                assert!(!s.settings.sources.is_catalog());
            });
            restored.update(cx, AppShell::close_services).await;
            cx.update(|cx| cx.quit());
        })
        .detach();
    });
    Ok(())
}

#[test]
fn headless_refresh_appears_only_on_supported_routes_and_spins_on_click() -> anyhow::Result<()> {
    let root = std::env::temp_dir().join(format!("koma-refresh-{}", std::process::id()));
    let paths = AppPaths::under_root(&root);
    paths.ensure_all()?;
    gpui_platform::headless().run(move |cx| {
        let store = ConfigStore::new(paths.config_file());
        let shell = cx.new(|cx| AppShell::new(AppConfig::default(), store, &paths, cx));
        shell.update(cx, |s, cx| {
            let palette = ThemePalette::from(s.config.theme);
            let comic_id = ComicId {
                source_id: SourceId("demo".into()),
                raw_id: "test".into(),
            };
            s.history.navigate(Route::ComicDetail(comic_id.clone()));
            assert_eq!(s.refresh_generation(), Some(0));
            let _ = ui::refresh_button(0, palette, cx);
            for generation in 1..=2 {
                assert!(s.start_refresh());
                assert_eq!(s.refresh_generation(), Some(generation));
                let _ = ui::refresh_button(generation, palette, cx);
            }
            s.dismiss_overlays();
            assert_eq!(s.refresh_generation(), Some(0));
            for route in [
                Route::Reader {
                    comic_id,
                    chapter_id: ChapterId("1".into()),
                },
                Route::Favorites,
                Route::Downloads,
                Route::Explore,
                Route::Settings,
            ] {
                s.history.navigate(route);
                assert_eq!(s.refresh_generation(), None);
                assert!(!s.start_refresh());
            }
            assert_eq!(s.refresh_spin_gen, 2);
            // Without a custom online catalog, the catalog panel shows local imports only.
            s.show_catalog(cx);
            assert_eq!(s.refresh_generation(), None);
            s.config.custom_catalogs.push(koma_core::CatalogSource {
                id: "custom-1".into(),
                name: "示例仓库".into(),
                url: "https://example.invalid/index.json".into(),
            });
            s.config.active_catalog = Some("custom-1".into());
            assert_eq!(s.refresh_generation(), Some(0));
            let _ = s.source_settings_page(palette, None, cx);
            s.settings.sources.reset();
            assert_eq!(s.refresh_generation(), None);
        });
        cx.spawn(async move |cx| {
            if let Some(task) = shell.update(cx, |s, _| s.persistence.pending.take()) {
                task.await;
            }
            shell.update(cx, AppShell::close_services).await;
            cx.update(|cx| cx.quit());
        })
        .detach();
    });
    std::fs::remove_dir_all(root)?;
    Ok(())
}

#[test]
fn partial_download_preserves_progress_and_opens_explicitly_after_source_init_failure()
-> anyhow::Result<()> {
    let root = std::env::temp_dir().join(format!("koma-offline-reader-{}", std::process::id()));
    std::fs::create_dir(&root)?;
    let paths = AppPaths::under_root(&root);
    let db = LibraryDb::open(paths.library_db(), paths.favorite_images_dir())?;
    std::fs::write(paths.sources_dir(), b"not a directory")?;
    let files = DownloadStore::open(&paths.downloads_dir())?;
    let comic_id = ComicId {
        source_id: SourceId("missing".into()),
        raw_id: "book".into(),
    };
    let chapter_id = ChapterId("ep".into());
    let mut task = DownloadTask {
        local_dir: files
            .chapter_dir(&comic_id, &chapter_id)
            .to_string_lossy()
            .into_owned(),
        comic_id: comic_id.clone(),
        chapter_id: chapter_id.clone(),
        comic_title: "Book".into(),
        chapter_title: "First chapter".into(),
        total_pages: 1,
        completed_pages: 0,
        status: DownloadStatus::Downloading,
        error: None,
        updated_at_unix: 1,
    };
    let mut manifest = files.prepare(
        &mut task,
        &[PageRef {
            index: 0,
            location: PageLocation::RemoteUrl {
                source_id: comic_id.source_id.clone(),
                url: "https://demo/0".into(),
            },
            width: None,
            height: None,
        }],
    )?;
    let mut encoded = std::io::Cursor::new(Vec::new());
    image::RgbaImage::new(2, 1).write_to(&mut encoded, image::ImageFormat::Png)?;
    files.save_page(&task, &mut manifest, 0, encoded.get_ref())?;
    task.status = DownloadStatus::Completed;
    task.completed_pages = 1;
    db.upsert_download_task(&task)?;
    let saved = ReadingProgress {
        comic_title: None,
        chapter_title: None,
        cover: None,
        total_pages: None,
        comic_id: comic_id.clone(),
        chapter_id: ChapterId("undownloaded".into()),
        page_index: 8,
        scroll_fraction: 0.4,
        updated_at_unix: 1,
    };
    db.upsert_reading_progress(&saved)?;
    db.upsert_comic_reading_mode(&comic_id, ReadingMode::VerticalContinuous, 1)?;
    let saved_id = comic_id.clone();
    gpui_platform::headless().run(move |cx| {
        let store = ConfigStore::new(paths.config_file());
        let shell = cx.new(|cx| AppShell::new(AppConfig::default(), store, &paths, cx));
        cx.spawn(async move |cx| {
            if let Some(startup) = shell.update(cx, |s, _| s.persistence.pending.take()) {
                startup.await;
            }
            let fallback = shell.update(cx, |s, cx| {
                assert!(s.sources.is_none());
                assert!(s.downloads.as_ref().is_some_and(|m| m.tasks().len() == 1));
                s.explore.restoring.insert(comic_id.source_id.clone());
                for target in [
                    OpenTarget::Page(saved.chapter_id.clone(), 8),
                    OpenTarget::Browse,
                ] {
                    s.load_detail(comic_id.clone(), target.clone(), cx);
                    assert!(s.open.take_task().is_none());
                    assert!(
                        matches!(&s.open.state, crate::views::detail::OpenState::WaitingForSource {target:t,..} if *t == target)
                    );
                }
                s.explore.restoring.clear();
                s.settle_source_open(cx);
                s.open.take_task()
            });
            if let Some(fallback) = fallback {
                fallback.await;
            }
            let opening = shell.update(cx, |s, cx| {
                assert_eq!(s.history.current(), &Route::ComicDetail(comic_id.clone()));
                assert!(s.reader.is_none() && s.open_status().is_none());
                assert_eq!(s.reading_progress.get(&comic_id), Some(&saved));
                s.history.navigate(Route::Downloads);
                s.load_route(cx);
                s.history.navigate(Route::Reader {
                    comic_id,
                    chapter_id,
                });
                s.load_route(cx);
                s.open.take_task()
            });
            if let Some(opening) = opening {
                opening.await;
            }
            let pending = shell.update(cx, |s, cx| {
                assert_eq!(
                    s.reader.as_ref().map(ReaderView::mode),
                    Some(ReadingMode::VerticalContinuous)
                );
                s.change_config(cx, |c| {
                    c.default_reading_mode = ReadingMode::HorizontalContinuous;
                });
                assert_eq!(
                    s.reader.as_ref().map(ReaderView::mode),
                    Some(ReadingMode::VerticalContinuous)
                );
                s.set_comic_reading_mode(ReadingMode::VerticalPaged, cx);
                assert_eq!(
                    s.reader.as_ref().map(ReaderView::mode),
                    Some(ReadingMode::VerticalPaged)
                );
                assert_eq!(
                    s.config.default_reading_mode,
                    ReadingMode::HorizontalContinuous
                );
                assert!(s.detail.as_ref().is_some_and(|d| {
                    d.summary.title == "Book"
                        && s.downloads
                            .as_ref()
                            .is_some_and(|m| m.is_downloaded(&d.summary.id, &d.chapters[0].id))
                }));
                s.take_pending_saves(cx)
            });
            pending.await;
            shell.update(cx, AppShell::close_services).await;
            cx.update(|cx| cx.quit());
        })
        .detach();
    });
    assert!(
        db.get_reading_progress(&saved_id)?
            .is_some_and(|p| p.chapter_id == task.chapter_id)
    );
    assert_eq!(
        db.get_comic_reading_mode(&saved_id)?,
        Some(ReadingMode::VerticalPaged)
    );
    drop(db);
    std::fs::remove_dir_all(root)?;
    Ok(())
}

#[gpui::test]
fn explorer_validation_errors_reach_the_shell_without_launching(cx: &mut gpui::TestAppContext) {
    let Ok(root) = tempfile::tempdir() else {
        panic!("temp directory")
    };
    let paths = AppPaths::under_root(root.path());
    let shell = cx.new(|cx| {
        let mut s = AppShell::new(
            AppConfig::default(),
            ConfigStore::new(paths.config_file()),
            &paths,
            cx,
        );
        s.persistence.pending = None;
        s
    });
    let missing = root.path().join("not-created");
    shell.update(cx, |_, cx| {
        AppShell::open_in_explorer(move || Ok(missing), true, cx);
    });
    cx.run_until_parked();
    shell.read_with(cx, |s, _| {
        assert!(
            s.toast
                .message
                .as_ref()
                .is_some_and(|m| m.contains("无法在资源管理器中打开"))
        );
    });
    assert!(!root.path().join("not-created").exists());
}
