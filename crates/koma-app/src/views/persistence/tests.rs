use super::*;
use koma_core::{ChapterId, SourceId};

fn progress(book: &str, page_index: usize) -> ReadingProgress {
    ReadingProgress {
        comic_title: None,
        chapter_title: None,
        cover: None,
        total_pages: None,
        comic_id: ComicId {
            source_id: SourceId("demo".into()),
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
        shell.persistence.snapshot_state = SnapshotState::Ready;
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
                assert_eq!(
                    matches!(s.open.state, OpenState::WaitingForSource { .. }),
                    waiting
                );
                if !waiting {
                    // Let the callback run even after the shell drops its task handle.
                    let Some(job) = s.open.take_task() else {
                        panic!("pending detail")
                    };
                    job.detach();
                }
                s.remove_history((!clear).then(|| id.clone()), cx);
                s.explore.restoring.clear();
                assert!(s.open.comic().is_none());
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

fn seed_offline_chapter(
    paths: &AppPaths,
    db: &LibraryDb,
    comic_id: &ComicId,
    comic_title: &str,
    chapter_id: &str,
    order: usize,
    page_count: usize,
) -> anyhow::Result<()> {
    use koma_core::{Chapter, DownloadStatus, DownloadTask, PageRef};
    use koma_storage::downloads::DownloadStore;

    let mut png = Vec::new();
    image::RgbaImage::new(4, 6)
        .write_to(&mut std::io::Cursor::new(&mut png), image::ImageFormat::Png)?;
    let store = DownloadStore::open(&paths.downloads_dir())?;
    let chapter = Chapter {
        id: ChapterId(chapter_id.into()),
        title: chapter_id.into(),
        group: None,
        order,
        page_count: Some(page_count),
    };
    let mut task = DownloadTask {
        comic_id: comic_id.clone(),
        chapter_id: chapter.id.clone(),
        comic_title: comic_title.into(),
        chapter_title: chapter.title.clone(),
        total_pages: page_count,
        completed_pages: 0,
        status: DownloadStatus::Queued,
        local_dir: String::new(),
        error: None,
        updated_at_unix: 1,
    };
    task.local_dir = store
        .chapter_dir(&task.comic_id, &task.chapter_id)
        .to_string_lossy()
        .into_owned();
    store.record_chapter(&task, &chapter)?;
    let pages: Vec<PageRef> = (0..page_count)
        .map(|index| PageRef {
            index,
            location: PageLocation::RemoteUrl {
                source_id: comic_id.source_id.clone(),
                url: format!("https://example.invalid/{chapter_id}/{index}.png"),
            },
            width: None,
            height: None,
        })
        .collect();
    let mut files = store.prepare(&mut task, &pages)?;
    for index in 0..page_count {
        store.save_page(&task, &mut files, index, &png)?;
    }
    assert!(files.is_completed());
    task.completed_pages = page_count;
    task.status = DownloadStatus::Completed;
    db.upsert_download_task(&task)?;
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
    use crate::{downloads::DownloadManager, router::Route, views::dialogs::Dialog};
    use anyhow::Context as _;
    use gpui::{Modifiers, point, px};
    use koma_core::{AppConfig, SidebarTab};
    use koma_storage::ConfigStore;
    let root = tempfile::tempdir()?;
    let paths = AppPaths::under_root(root.path());
    paths.ensure_all()?;
    let db = LibraryDb::open(paths.library_db(), paths.favorite_images_dir())?;
    let mut row = progress("book", 2);
    row.chapter_id = ChapterId("A".into());
    row.comic_title = Some("Book".into());
    row.cover = Some(PageLocation::RemoteUrl {
        source_id: row.comic_id.source_id.clone(),
        url: "https://example.invalid/book/cover.png".into(),
    });
    let id = row.comic_id.clone();
    for (order, (chapter, count)) in [("A", 3), ("B", 2), ("C", 1)].into_iter().enumerate() {
        seed_offline_chapter(&paths, &db, &id, "Book", chapter, order, count)?;
    }
    db.upsert_reading_progress(&row)?;
    let started = DownloadManager::start(db.clone(), &paths.downloads_dir(), None)?;
    let (shell, cx) = cx.add_window_view(|window, cx| {
        let config = AppConfig {
            last_tab: SidebarTab::History,
            ..AppConfig::default()
        };
        let mut shell = AppShell::new(config, ConfigStore::new(paths.config_file()), &paths, cx);
        shell.persistence.pending = None;
        shell.persistence.snapshot_state = SnapshotState::Ready;
        assert!(shell.persistence.db.set(Ok(db.clone())).is_ok());
        shell.downloads = Some(started.manager);
        shell.persistence.download_worker = Some(started.worker);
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
    assert!(shell.read_with(cx, |s, _| matches!(
        s.dialog.current(),
        Some(Dialog::ClearHistory)
    )));
    assert!(db.get_reading_progress(&id)?.is_some());
    cx.simulate_keystrokes("escape");
    shell.update(cx, |s, cx| {
        assert!(s.dialog.current().is_none());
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

#[test]
fn early_offline_browse_during_snapshot_loading_preserves_saved_page_50() -> anyhow::Result<()> {
    use crate::views::detail::OpenTarget;
    use koma_core::AppConfig;
    use koma_storage::ConfigStore;

    let root = tempfile::tempdir()?;
    let paths = AppPaths::under_root(root.path());
    paths.ensure_all()?;
    let saved = progress("single-chapter-book", 50);
    let id = saved.comic_id.clone();
    {
        let db = LibraryDb::open(paths.library_db(), paths.favorite_images_dir())?;
        seed_offline_chapter(&paths, &db, &id, "SingleChapterBook", "chapter", 0, 55)?;
        db.upsert_reading_progress(&saved)?;
    }

    let paths_for_ui = paths.clone();
    let id_for_ui = id.clone();
    gpui_platform::headless().run(move |cx| {
        let store = ConfigStore::new(paths_for_ui.config_file());
        let shell = cx.new(|cx| {
            let mut shell = AppShell::new(AppConfig::default(), store, &paths_for_ui, cx);
            // Pause the initial DB snapshot so we can deterministically exercise
            // Browse while SnapshotState is still Loading.
            shell.persistence.pending = None;
            shell
        });
        cx.spawn(async move |cx| {
            shell.update(cx, |s, cx| {
                assert_eq!(s.persistence.snapshot_state, SnapshotState::Loading);
                s.load_detail(id_for_ui.clone(), OpenTarget::Browse, cx);
                assert!(s.open.take_task().is_none());
                assert!(s.reader.is_none());
                assert!(!s.reading_progress.contains_key(&id_for_ui));
                assert!(s.persistence.dirty_progress.is_empty());
                assert!(matches!(&s.open.state, OpenState::WaitingForSnapshot {comic,..} if *comic == id_for_ui));
                assert!(s.open_status().is_some());
                s.start_database(&paths_for_ui, cx);
            });
            if let Some(startup) = shell.update(cx, |s, _| s.persistence.pending.take()) {
                startup.await;
            }
            // Wait for resumed load_detail and subsequent load_pages tasks.
            while let Some(opening) = shell.update(cx, |s, _| s.open.take_task()) {
                opening.await;
            }
            shell.update(cx, |s, _| {
                assert_eq!(s.persistence.snapshot_state, SnapshotState::Ready);
                assert!(!matches!(s.open.state, OpenState::WaitingForSnapshot { .. }));
                assert_eq!(
                    s.reader.as_ref().map(|r| r.progress().page_index),
                    Some(50)
                );
                assert_eq!(
                    s.reading_progress.get(&id_for_ui).map(|p| p.page_index),
                    Some(50)
                );
            });
            shell.update(cx, AppShell::take_pending_saves).await;
            shell.update(cx, AppShell::close_services).await;
            cx.update(|cx| cx.quit());
        })
        .detach();
    });

    let db = LibraryDb::open(paths.library_db(), paths.favorite_images_dir())?;
    assert_eq!(
        db.get_reading_progress(&id)?.map(|p| p.page_index),
        Some(50)
    );
    Ok(())
}

#[gpui::test]
fn startup_errors_preserve_all_messages_and_bind_disk_cache_when_sources_fail(
    cx: &mut gpui::TestAppContext,
) {
    if let Err(error) = exercise_startup_errors_and_cache(cx) {
        panic!("startup errors and cache: {error:#}");
    }
}

fn exercise_startup_errors_and_cache(cx: &mut gpui::TestAppContext) -> anyhow::Result<()> {
    use crate::views::detail::OpenTarget;
    use koma_core::AppConfig;
    use koma_storage::{ConfigStore, StorageError};

    let mut persistence = Persistence::default();
    persistence.report("错误 A");
    persistence.report("错误 B");
    persistence.report("错误 A");
    persistence.report("   ");
    persistence.report("错误 C\n错误 B");
    assert_eq!(
        persistence.notice.as_deref(),
        Some("错误 A\n错误 B\n错误 C")
    );

    let root = tempfile::tempdir()?;
    let paths = AppPaths::under_root(root.path());
    paths.ensure_all()?;
    let disk_cache = DiskCache::open(&paths.cache_dir, 4096)?;

    let shell = cx.new(|cx| {
        let mut shell = AppShell::new(
            AppConfig::default(),
            ConfigStore::new(paths.config_file()),
            &paths,
            cx,
        );
        shell.persistence.pending = None;
        shell
    });

    let comic = progress("missing-book", 0).comic_id;
    shell.update(cx, |s, cx| {
        s.load_detail(comic.clone(), OpenTarget::Browse, cx);
        assert!(matches!(s.open.state, OpenState::WaitingForSnapshot { .. }));
        s.merge_library(
            LibrarySnapshot {
                disk_cache: Ok(disk_cache),
                downloads: Err(anyhow::anyhow!("dl-boom")),
                sources: Err(anyhow::anyhow!("src-boom")),
                directions: Err(StorageError::DatabaseLockPoisoned),
                modes: Ok(HashMap::new()),
                progress: Err(StorageError::DatabaseLockPoisoned),
                images: Ok(Vec::new()),
            },
            cx,
        );
        assert_eq!(s.persistence.snapshot_state, SnapshotState::Failed);
        assert!(!matches!(
            s.open.state,
            OpenState::WaitingForSnapshot { .. }
        ));
        let Some(notice) = s.persistence.notice.as_deref() else {
            panic!("expected startup error notice")
        };
        assert!(notice.contains("下载队列初始化失败。dl-boom"), "{notice}");
        assert!(notice.contains("漫画源初始化失败。src-boom"), "{notice}");
        assert!(notice.contains("无法读取漫画阅读方向。"), "{notice}");
        assert!(notice.contains("无法读取阅读进度。"), "{notice}");
        let Some(cache) = s.persistence.disk_cache.as_ref() else {
            panic!("expected disk_cache to be retained")
        };
        // Persistence and MediaWindow's pipeline must both hold the Arc<DiskCache>.
        assert_eq!(Arc::strong_count(cache), 2);
    });
    cx.run_until_parked();
    Ok(())
}

#[gpui::test]
fn transient_remote_covers_are_not_persisted_to_reading_history(cx: &mut gpui::TestAppContext) {
    if let Err(error) = exercise_cover_persistence(cx) {
        panic!("cover persistence: {error:#}");
    }
}

fn exercise_cover_persistence(cx: &mut gpui::TestAppContext) -> anyhow::Result<()> {
    use crate::views::reader::ReaderView;
    use anyhow::Context as _;
    use koma_core::{AppConfig, Chapter, ComicDetail, ComicSummary, PageRef};
    use koma_storage::ConfigStore;

    let root = tempfile::tempdir()?;
    let paths = AppPaths::under_root(root.path());
    paths.ensure_all()?;
    let db = LibraryDb::open(paths.library_db(), paths.favorite_images_dir())?;
    let shell = cx.new(|cx| {
        let mut shell = AppShell::new(
            AppConfig::default(),
            ConfigStore::new(paths.config_file()),
            &paths,
            cx,
        );
        shell.persistence.pending = None;
        shell.persistence.snapshot_state = SnapshotState::Ready;
        assert!(shell.persistence.db.set(Ok(db.clone())).is_ok());
        shell
    });

    let open_and_flush = |cx: &mut gpui::TestAppContext,
                          comic_id: &ComicId,
                          cover: Option<PageLocation>,
                          page_index: usize| {
        let chapter_id = ChapterId("ch-1".into());
        let detail = ComicDetail {
            summary: ComicSummary {
                id: comic_id.clone(),
                title: comic_id.raw_id.clone(),
                subtitle: None,
                cover,
                tags: vec![],
            },
            description: None,
            authors: vec![],
            chapters: vec![Chapter {
                id: chapter_id.clone(),
                title: "Chapter 1".into(),
                group: None,
                order: 0,
                page_count: Some(3),
            }],
        };
        let pages = (0..3)
            .map(|index| PageRef {
                index,
                location: PageLocation::LocalFile {
                    path: format!("page-{index}.png"),
                },
                width: Some(10),
                height: Some(10),
            })
            .collect();
        shell.update(cx, |s, cx| {
            s.detail = Some(detail);
            s.reader = Some(ReaderView::new(
                comic_id.clone(),
                chapter_id,
                pages,
                ReadingMode::VerticalContinuous,
                (page_index, 0.0),
            ));
            s.begin_progress(cx);
            s.flush_progress(cx);
        });
        cx.run_until_parked();
    };

    let signed_id = ComicId {
        source_id: SourceId("demo".into()),
        raw_id: "signed-comic".into(),
    };
    let signed_cover = PageLocation::RemoteUrl {
        source_id: signed_id.source_id.clone(),
        url: "https://example.org/cover.jpg?expires=1700000000&sig=abc".into(),
    };
    open_and_flush(cx, &signed_id, Some(signed_cover), 0);
    assert_eq!(
        db.get_reading_progress(&signed_id)?
            .context("signed row")?
            .cover,
        None
    );

    let stable_id = ComicId {
        source_id: SourceId("demo".into()),
        raw_id: "stable-comic".into(),
    };
    let stable_cover = PageLocation::RemoteUrl {
        source_id: stable_id.source_id.clone(),
        url: "https://example.org/cover.jpg".into(),
    };
    open_and_flush(cx, &stable_id, Some(stable_cover.clone()), 0);
    assert_eq!(
        db.get_reading_progress(&stable_id)?
            .context("stable row")?
            .cover,
        Some(stable_cover.clone())
    );

    // Reopening the same comic with a transient ticket cover keeps the previously saved stable cover.
    let ticket_cover = PageLocation::RemoteUrl {
        source_id: stable_id.source_id.clone(),
        url: "komiic-ticket:ephemeral-token".into(),
    };
    open_and_flush(cx, &stable_id, Some(ticket_cover), 1);
    assert_eq!(
        db.get_reading_progress(&stable_id)?
            .context("preserved stable row")?
            .cover,
        Some(stable_cover)
    );

    let offline_id = ComicId {
        source_id: SourceId("demo".into()),
        raw_id: "offline-comic".into(),
    };
    let local_cover = PageLocation::LocalFile {
        path: root.path().join("cover.png").to_string_lossy().into_owned(),
    };
    open_and_flush(cx, &offline_id, Some(local_cover.clone()), 0);
    assert_eq!(
        db.get_reading_progress(&offline_id)?
            .context("offline cover row")?
            .cover,
        Some(local_cover)
    );

    Ok(())
}

#[gpui::test]
fn pending_source_open_settles_for_unavailable_disabled_and_broken_sources(
    cx: &mut gpui::TestAppContext,
) {
    if let Err(error) = exercise_source_failures(cx) {
        panic!("source startup: {error:#}");
    }
}

fn exercise_source_failures(cx: &mut gpui::TestAppContext) -> anyhow::Result<()> {
    use crate::views::detail::OpenTarget;
    use koma_storage::ConfigStore;
    let root = tempfile::tempdir()?;
    let paths = AppPaths::under_root(root.path());
    paths.ensure_all()?;
    let db = LibraryDb::open(paths.library_db(), paths.favorite_images_dir())?;
    let comic = ComicId {
        source_id: SourceId("demo".into()),
        raw_id: "one".into(),
    };
    for enabled in [None, Some(false), Some(true)] {
        let sources = match enabled {
            None => Err(anyhow::anyhow!("startup error")),
            Some(enabled) => Ok((
                SourceManager::new(db.clone(), &paths.sources_dir())?,
                vec![koma_core::InstalledSourceRecord {
                    id: comic.source_id.clone(),
                    name: "示例".into(),
                    version: "1".into(),
                    script_file: "missing.js".into(),
                    source_url: None,
                    enabled,
                    added_at_unix: 0,
                    sort_order: 0,
                }],
            )),
        };
        let shell = cx.new(|cx| {
            let mut s = AppShell::new(
                koma_core::AppConfig::default(),
                ConfigStore::new(paths.config_file()),
                &paths,
                cx,
            );
            s.persistence.pending = None;
            s
        });
        shell.update(cx, |s, cx| {
            s.load_detail(comic.clone(), OpenTarget::Browse, cx);
            assert!(matches!(s.open.state, OpenState::WaitingForSnapshot { .. }));
            s.remove_history(Some(comic.clone()), cx);
            assert!(s.open_status().is_none());
            s.load_pages(comic.clone(), ChapterId("chapter".into()), Some(0), cx);
            assert!(matches!(s.open.state, OpenState::WaitingForSource { .. }));
            s.merge_library(
                LibrarySnapshot {
                    disk_cache: DiskCache::open(&paths.cache_dir, 4096),
                    downloads: Err(anyhow::anyhow!("offline unavailable")),
                    sources,
                    directions: Ok(HashMap::new()),
                    modes: Ok(HashMap::new()),
                    progress: Ok(vec![]),
                    images: Ok(vec![]),
                },
                cx,
            );
            assert_eq!(s.open_status().is_some(), enabled == Some(true));
        });
        cx.run_until_parked();
        shell.read_with(cx, |s, _| {
            assert!(s.open_status().is_none());
            assert!(s.explore.restoring.is_empty());
            if enabled == Some(true) {
                assert!(
                    s.toast
                        .message
                        .as_ref()
                        .is_some_and(|m| m.contains("无法加载「示例」")),
                    "{:?}",
                    s.toast.message
                );
            } else {
                assert!(s.toast.message.is_some());
            }
        });
        if enabled.is_none() {
            shell.update(cx, |s, cx| {
                s.load_pages(comic.clone(), ChapterId("chapter".into()), Some(0), cx);
            });
            cx.run_until_parked();
            assert!(shell.read_with(cx, |s, _| s.open_status().is_none()));
        }
    }
    Ok(())
}
