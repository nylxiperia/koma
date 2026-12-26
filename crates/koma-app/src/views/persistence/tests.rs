use super::*;
use koma_core::{ChapterId, SourceId};

fn progress(book: &str, page_index: usize) -> ReadingProgress {
    ReadingProgress {
        comic_title: None,
        chapter_title: None,
        cover: None,
        total_pages: None,
        comic_id: ComicId {
            source_id: SourceId::local(),
            raw_id: book.into(),
        },
        chapter_id: ChapterId("chapter".into()),
        page_index,
        scroll_fraction: 0.25,
        updated_at_unix: 1,
    }
}

#[gpui::test]
fn history_delete_invalidates_waiting_and_in_flight_resumes(cx: &mut gpui::TestAppContext) {
    if let Err(error) = exercise_pending_history(cx) {
        panic!("pending history: {error:#}");
    }
}

fn exercise_pending_history(cx: &mut gpui::TestAppContext) -> anyhow::Result<()> {
    use crate::{router::Route, views::detail::OpenTarget};
    use koma_storage::ConfigStore;
    let root = tempfile::tempdir()?;
    let paths = AppPaths::under_root(root.path());
    paths.ensure_all()?;
    let db = LibraryDb::open(paths.library_db(), paths.favorite_images_dir())?;
    let book = root.path().join("Book");
    std::fs::create_dir_all(book.join("chapter"))?;
    image::RgbaImage::new(4, 6).save(book.join("chapter/1.png"))?;
    let row = progress(&book.to_string_lossy(), 0);
    let id = row.comic_id.clone();
    let shell = cx.new(|cx| {
        let mut shell = AppShell::new(
            koma_core::AppConfig::default(),
            ConfigStore::new(paths.config_file()),
            &paths,
            cx,
        );
        shell.persistence.pending = None;
        assert!(shell.persistence.db.set(Ok(db.clone())).is_ok());
        shell.history.navigate(Route::History);
        shell
    });
    for clear in [false, true] {
        for waiting in [false, true] {
            db.upsert_reading_progress(&row)?;
            shell.update(cx, |s, cx| {
                s.reading_progress.insert(id.clone(), row.clone());
                if waiting {
                    s.explore.restoring.insert(id.source_id.clone());
                }
                s.load_detail(id.clone(), OpenTarget::Browse, cx);
                assert_eq!(s.waiting_for_source.is_some(), waiting);
                if !waiting {
                    // Let the callback run even after the shell drops its task handle.
                    let Some(job) = s.opening.take() else {
                        panic!("pending detail")
                    };
                    job.detach();
                }
                s.remove_history((!clear).then(|| id.clone()), cx);
                s.explore.restoring.clear();
                assert!(s.waiting_for_source.is_none() && s.opening_comic.is_none());
            });
            cx.run_until_parked();
            shell.read_with(cx, |s, _| {
                assert_eq!(s.history.current(), &Route::History);
                assert!(s.reader.is_none() && s.detail.is_none());
                assert!(!s.reading_progress.contains_key(&id));
            });
            assert_eq!(db.get_reading_progress(&id)?, None);
        }
    }
    Ok(())
}

#[cfg(debug_assertions)]
#[gpui::test]
fn history_opens_detail_and_resumes_with_manual_chapter_navigation(cx: &mut gpui::TestAppContext) {
    if let Err(error) = exercise_history(cx) {
        panic!("history interaction failed: {error:#}");
    }
}

#[cfg(debug_assertions)]
fn exercise_history(cx: &mut gpui::TestAppContext) -> anyhow::Result<()> {
    use crate::{router::Route, views::dialogs::Dialog};
    use anyhow::Context as _;
    use gpui::{Modifiers, point, px};
    use koma_core::{AppConfig, SidebarTab};
    use koma_storage::ConfigStore;
    let root = tempfile::tempdir()?;
    let paths = AppPaths::under_root(root.path());
    paths.ensure_all()?;
    let db = LibraryDb::open(paths.library_db(), paths.favorite_images_dir())?;
    let book = root.path().join("Book");
    for (chapter, count) in [("A", 3), ("B", 2), ("C", 1)] {
        let folder = book.join(chapter);
        std::fs::create_dir_all(&folder)?;
        for n in 0..count {
            image::RgbaImage::new(4, 6).save(folder.join(format!("{n}.png")))?;
        }
    }
    let mut row = progress(&book.to_string_lossy(), 2);
    row.chapter_id = ChapterId("A".into());
    db.upsert_reading_progress(&row)?;
    let id = row.comic_id.clone();
    let (shell, cx) = cx.add_window_view(|window, cx| {
        let config = AppConfig {
            last_tab: SidebarTab::History,
            ..AppConfig::default()
        };
        let mut shell = AppShell::new(config, ConfigStore::new(paths.config_file()), &paths, cx);
        shell.persistence.pending = None;
        assert!(shell.persistence.db.set(Ok(db.clone())).is_ok());
        shell.reading_progress.insert(id.clone(), row);
        window.focus(&shell.focus_handle(), cx);
        shell
    });
    let modifiers = Modifiers::none();
    let card = cx.debug_bounds("history-0").context("card")?;
    cx.simulate_mouse_down(card.center(), gpui::MouseButton::Right, modifiers);
    cx.simulate_mouse_up(card.center(), gpui::MouseButton::Right, modifiers);
    shell.read_with(cx, |s, _| assert_eq!(s.context_menu.labels(), ["移出历史"]));
    cx.simulate_keystrokes("escape");
    cx.simulate_click(card.center(), modifiers);
    shell.read_with(cx, |s, _| {
        assert_eq!(s.history.current(), &Route::ComicDetail(id.clone()));
        assert!(s.reader.is_none());
    });
    let read = cx.debug_bounds("detail-read").context("resume")?;
    cx.simulate_click(read.center(), modifiers);
    let position = |cx: &mut gpui::VisualTestContext| {
        shell.read_with(cx, |s, _| {
            assert_eq!(s.history.active_sidebar_route(), &Route::History);
            assert_eq!(s.config.last_tab, SidebarTab::History);
            let p = &s.reading_progress[&id];
            assert!(s.reader.is_some());
            assert_eq!(p.comic_title.as_deref(), Some("Book"));
            assert!(p.cover.is_some());
            assert_eq!(p.chapter_title.as_ref(), Some(&p.chapter_id.0));
            (p.chapter_id.0.clone(), p.page_index, p.total_pages)
        })
    };
    let last = ("A".to_owned(), 2, Some(3));
    let first = ("B".to_owned(), 0, Some(2));
    assert_eq!(position(cx), last);
    let flip = cx.debug_bounds("direction").context("flip")?;
    cx.simulate_click(flip.center(), modifiers);
    assert_eq!(position(cx), last);
    assert_eq!(
        db.list_all_comic_reading_directions()?[&id],
        ReadingDirection::Rtl
    );
    let left = point(px(50.), px(250.));
    let mode = cx.debug_bounds("reading-mode").context("reader mode")?;
    cx.simulate_click(mode.center(), modifiers);
    assert!(cx.debug_bounds("reading-mode-menu").is_some());
    cx.simulate_click(left, modifiers);
    assert!(cx.debug_bounds("reading-mode-menu").is_none());
    cx.simulate_click(left, modifiers);
    cx.simulate_keystrokes("left left");
    assert_eq!(position(cx), last);
    let next = cx.debug_bounds("下一章").context("next")?;
    cx.simulate_click(next.center(), modifiers);
    assert_eq!(position(cx), first);
    cx.simulate_keystrokes("right right");
    assert_eq!(position(cx), first);
    shell.update(cx, |s, cx| {
        s.set_comic_reading_mode(ReadingMode::HorizontalContinuous, cx);
    });
    cx.run_until_parked();
    for _ in 0..3 {
        cx.simulate_event(gpui::ScrollEvent {
            position: left,
            delta: gpui::ScrollDelta::Pixels(point(px(-180.), px(0.))),
            ..gpui::ScrollEvent::default()
        });
    }
    assert_eq!(position(cx), first);
    let prev = cx.debug_bounds("上一章").context("previous")?;
    cx.simulate_click(prev.center(), modifiers);
    cx.simulate_keystrokes("escape");
    assert!(shell.read_with(cx, |s, _| s.history.current()
        == &Route::ComicDetail(id.clone())));
    shell.update(cx, |s, cx| {
        s.history.back();
        s.load_route(cx);
    });
    cx.run_until_parked();
    assert!(shell.read_with(cx, |s, _| s.history.current() == &Route::History));
    let saved = db.get_reading_progress(&id)?.context("saved")?;
    assert_eq!(saved.total_pages, Some(3));
    assert!(saved.cover.is_some());
    let clear = cx.debug_bounds("clear-history").context("clear")?;
    cx.simulate_click(clear.center(), modifiers);
    assert!(shell.read_with(cx, |s, _| matches!(s.dialog, Some(Dialog::ClearHistory))));
    assert!(db.get_reading_progress(&id)?.is_some());
    cx.simulate_keystrokes("escape");
    shell.update(cx, |s, cx| {
        assert!(s.dialog.is_none());
        s.record_progress(saved);
        s.flush_progress(cx);
        s.remove_history(Some(id.clone()), cx);
        s.record_progress(progress("other", 1));
        s.flush_progress(cx);
    });
    cx.run_until_parked();
    assert_eq!(db.get_reading_progress(&id)?, None);
    assert_eq!(db.list_all_reading_progress()?.len(), 1);
    cx.simulate_click(clear.center(), modifiers);
    shell.update(cx, AppShell::submit_dialog);
    cx.run_until_parked();
    assert_eq!(db.list_all_reading_progress()?, []);
    assert!(shell.read_with(cx, |s, _| s.reading_progress.is_empty()));
    Ok(())
}

#[test]
fn settings_refresh_and_clear_both_cache_layers() -> anyhow::Result<()> {
    use koma_core::{AppConfig, PageLocation};
    use koma_storage::ConfigStore;
    let root = tempfile::tempdir()?;
    let paths = AppPaths::under_root(root.path());
    paths.ensure_all()?;
    let file = root.path().join("page.png");
    image::RgbaImage::new(2, 2).save(&file)?;
    let page = PageLocation::LocalFile {
        path: file.to_string_lossy().into_owned(),
    };
    DiskCache::open(&paths.cache_dir, 4096)?.put("sample", b"abc")?;
    gpui_platform::headless().run(move |cx| {
        let store = ConfigStore::new(paths.config_file());
        let config = AppConfig {
            last_tab: koma_core::SidebarTab::Settings,
            ..AppConfig::default()
        };
        let shell = cx.new(|cx| AppShell::new(config, store, &paths, cx));
        cx.spawn(async move |cx| {
            if let Some(startup) = shell.update(cx, |s, _| s.persistence.pending.take()) {
                startup.await;
            }
            let stats = shell.update(cx, |s, _| s.persistence.cache_job.take());
            if let Some(stats) = stats {
                stats.await;
            }
            let clear = shell.update(cx, |s, cx| {
                assert_eq!(
                    s.persistence.cache_stats.map(|stats| stats.total_bytes),
                    Some(3)
                );
                s.media.mount_local_page(page.clone());
                assert!(matches!(s.media.get(&page), Some(Ok(_))));
                s.clear_image_cache(cx);
                assert!(s.media.get(&page).is_none());
                // A frame can repopulate L1 before the clear completion runs.
                s.media.mount_local_page(page.clone());
                assert!(s.media.get(&page).is_some());
                s.persistence.cache_job.take()
            });
            if let Some(clear) = clear {
                clear.await;
            }
            shell.update(cx, |s, _| {
                assert!(s.media.get(&page).is_none());
                assert_eq!(s.persistence.cache_stats, Some(DiskCacheStats::default()));
            });
            shell.update(cx, AppShell::close_services).await;
            cx.update(|cx| cx.quit());
        })
        .detach();
    });
    Ok(())
}

#[test]
fn shutdown_waits_for_startup_and_saves_the_early_reader_position() -> anyhow::Result<()> {
    use koma_core::AppConfig;
    use koma_storage::{AppPaths, ConfigStore};

    let root = std::env::temp_dir().join(format!(
        "koma-startup-{}-{}",
        std::process::id(),
        timestamp()
    ));
    std::fs::create_dir(&root)?;
    let paths = AppPaths::under_root(&root);
    let db = LibraryDb::open(paths.library_db(), paths.favorite_images_dir())?;
    db.upsert_reading_progress(&progress("book", 1))?;
    db.upsert_reading_progress(&progress("other", 3))?;
    for book in ["book", "other"] {
        db.upsert_comic_reading_mode(
            &progress(book, 0).comic_id,
            ReadingMode::HorizontalContinuous,
            1,
        )?;
    }

    gpui_platform::headless().run(move |cx| {
        let store = ConfigStore::new(paths.config_file());
        let shell = cx.new(|cx| AppShell::new(AppConfig::default(), store, &paths, cx));
        // Queue shutdown before the startup task can publish its snapshot.
        let pending = shell.update(cx, |shell, cx| {
            shell.comic_reading_modes.insert(
                progress("book", 0).comic_id,
                ReadingMode::VerticalContinuous,
            );
            shell.record_progress(progress("book", 2));
            shell.take_pending_saves(cx)
        });
        cx.spawn(async move |cx| {
            pending.await;
            cx.update(|cx| {
                let shell = shell.read(cx);
                assert!(shell.persistence.dirty_progress.is_empty());
                assert_eq!(
                    shell.comic_reading_modes[&progress("book", 0).comic_id],
                    ReadingMode::VerticalContinuous
                );
                assert_eq!(
                    shell.comic_reading_modes[&progress("other", 0).comic_id],
                    ReadingMode::HorizontalContinuous
                );
                for expected in [progress("book", 2), progress("other", 3)] {
                    assert_eq!(
                        shell.reading_progress.get(&expected.comic_id),
                        Some(&expected)
                    );
                }
                cx.quit();
            });
        })
        .detach();
    });
    let expected = progress("book", 2);
    assert_eq!(db.get_reading_progress(&expected.comic_id)?, Some(expected));
    drop(db);
    std::fs::remove_dir_all(root)?;
    Ok(())
}

#[test]
fn next_flush_retries_only_failed_positions_without_another_page_turn() {
    let mut persistence = Persistence::default();
    let positions = [progress("first", 2), progress("second", 5)]
        .into_iter()
        .map(|row| (row.comic_id.clone(), row))
        .collect::<HashMap<_, _>>();
    for id in positions.keys() {
        persistence.mark_dirty(id.clone());
    }
    let result = write_progress(persistence.progress_batch(&positions), |row| {
        if row.comic_id.raw_id == "first" {
            Err(koma_storage::StorageError::DatabaseLockPoisoned)
        } else {
            Ok(())
        }
    });
    persistence.complete_progress(result);
    assert!(persistence.notice.is_some());
    let retry = persistence.progress_batch(&positions);
    assert_eq!(retry.len(), 1);
    assert_eq!(retry[0].1, progress("first", 2));
    persistence.complete_progress(write_progress(retry, |_| Ok(())));
    assert!(persistence.dirty_progress.is_empty());
}

#[test]
fn earlier_completion_cannot_clear_newer_position() {
    let mut persistence = Persistence::default();
    let id = progress("book", 1).comic_id;
    let mut positions = HashMap::from([(id.clone(), progress("book", 1))]);
    persistence.mark_dirty(id.clone());
    let first = persistence.progress_batch(&positions);
    positions.insert(id.clone(), progress("book", 2));
    persistence.mark_dirty(id);
    persistence.complete_progress(write_progress(first, |_| Ok(())));
    let latest = persistence.progress_batch(&positions);
    assert_eq!(latest.len(), 1);
    assert_eq!(latest[0].1.page_index, 2);
    persistence.complete_progress(write_progress(latest, |_| Ok(())));
    assert!(persistence.dirty_progress.is_empty());
}
