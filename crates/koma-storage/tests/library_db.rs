use std::{
    collections::HashSet,
    fs,
    path::Path,
    sync::{Arc, Barrier},
    thread,
};

use koma_core::{
    ChapterId, ComicId, ComicSummary, CoreError, DownloadStatus, DownloadTask, FavoriteComic,
    InstalledSourceRecord, PageLocation, ReadingDirection, ReadingMode, ReadingProgress, SourceId,
    SourceStateStore,
};
use koma_storage::{
    AppPaths, FavoriteImageMeta, LibraryDb, StorageError, StorageResult, content_hash_hex,
};
use rusqlite::{Connection, params};

type TestResult = Result<(), Box<dyn std::error::Error>>;

fn open(paths: &AppPaths) -> StorageResult<LibraryDb> {
    LibraryDb::open(paths.library_db(), paths.favorite_images_dir())
}

fn comic_id(source: &str) -> ComicId {
    ComicId {
        source_id: SourceId(source.into()),
        raw_id: "same 'id'".into(),
    }
}

fn comic(source: &str, title: &str, added: i64) -> FavoriteComic {
    FavoriteComic {
        summary: ComicSummary {
            id: comic_id(source),
            title: title.into(),
            subtitle: None,
            cover: None,
            tags: Vec::new(),
        },
        added_at_unix: added,
        group_name: None,
    }
}

#[test]
fn open_creates_wal_schema_once_and_preserves_rows() -> TestResult {
    let tmp = tempfile::tempdir()?;
    let db_path = tmp.path().join("db/library.sqlite");
    let images = tmp.path().join("gallery/pages");
    let favorite = comic("local", "Saved", 12);
    {
        let db = LibraryDb::open(&db_path, &images)?;
        assert!(db_path.is_file());
        assert!(images.is_dir());
        db.add_favorite_comic(&favorite)?;
    }
    let db = LibraryDb::open(&db_path, &images)?;
    assert_eq!(db.list_favorite_comics()?, [favorite]);
    let connection = Connection::open(db_path)?;
    let mode: String = connection.query_row("PRAGMA journal_mode", [], |row| row.get(0))?;
    let version: i64 = connection.query_row("PRAGMA user_version", [], |row| row.get(0))?;
    assert_eq!(mode, "wal");
    assert_eq!(version, 6);
    for name in [
        "idx_favorite_comics_added",
        "idx_reading_progress_updated",
        "idx_favorite_images_added",
        "idx_favorite_images_source",
    ] {
        assert!(
            connection.query_row(
                "SELECT EXISTS(SELECT 1 FROM sqlite_schema WHERE type = 'index' AND name = ?1)",
                [name],
                |row| row.get::<_, bool>(0),
            )?,
            "{name}"
        );
    }
    Ok(())
}

#[test]
fn failed_migration_rolls_back_and_newer_schemas_are_preserved() -> TestResult {
    let tmp = tempfile::tempdir()?;
    let paths = AppPaths::under_root(tmp.path());
    fs::create_dir_all(&paths.data_dir)?;
    let conn = Connection::open(paths.library_db())?;
    conn.execute_batch("CREATE TABLE reading_progress(dummy INTEGER);")?;
    assert!(matches!(open(&paths), Err(StorageError::Database(_))));
    let tables: i64 = conn.query_row(
        "SELECT count(*) FROM sqlite_schema WHERE type='table'",
        [],
        |r| r.get(0),
    )?;
    assert_eq!(tables, 1);
    conn.execute_batch("PRAGMA user_version = 7;")?;
    assert!(matches!(
        open(&paths),
        Err(StorageError::UnsupportedSchema(7))
    ));
    assert_eq!(
        conn.query_row("PRAGMA user_version", [], |r| r.get::<_, i64>(0))?,
        7
    );
    Ok(())
}

#[test]
fn comic_upserts_preserve_source_identity_metadata_and_sort_order() -> TestResult {
    let tmp = tempfile::tempdir()?;
    let paths = AppPaths::under_root(tmp.path());
    let db = open(&paths)?;
    let mut first = comic("local", "Original", 1);
    let second = comic("online", "B", 20);
    let third = comic("third", "A", 20);
    assert!(!db.is_favorite_comic(&first.summary.id)?);
    for item in [&first, &second, &third] {
        db.add_favorite_comic(item)?;
    }
    first.summary.title = "Z".into();
    first.summary.subtitle = Some("第 1 卷".into());
    first.summary.tags = vec!["one,two".into(), "a \"quote\"".into()];
    first.summary.cover = Some(PageLocation::ArchiveEntry {
        archive_path: r"C:\books\漫画.cbz".into(),
        entry_name: "a/b.png".into(),
    });
    first.group_name = Some("unread".into());
    first.added_at_unix = 30;
    db.add_favorite_comic(&first)?;
    assert!(db.is_favorite_comic(&first.summary.id)?);
    assert_eq!(
        db.list_source_favorite_comics(&second.summary.id.source_id)?,
        std::slice::from_ref(&second.summary)
    );
    let expected = [first, third, second];
    assert_eq!(db.list_favorite_comics()?, expected);
    let ids: HashSet<_> = db.list_favorite_comic_ids()?.into_iter().collect();
    assert_eq!(
        ids,
        expected
            .iter()
            .map(|item| item.summary.id.clone())
            .collect()
    );
    let id = &expected[0].summary.id;
    assert!(db.remove_favorite_comic(id)?);
    assert!(!db.remove_favorite_comic(id)?);
    assert!(!db.is_favorite_comic(id)?);
    assert_eq!(db.list_favorite_comics()?, expected[1..]);
    Ok(())
}

#[test]
fn history_metadata_is_chapter_scoped_and_bad_covers_are_optional() -> TestResult {
    let tmp = tempfile::tempdir()?;
    let paths = AppPaths::under_root(tmp.path());
    let db = open(&paths)?;
    let mut row = ReadingProgress {
        comic_title: Some("Book".into()),
        chapter_title: Some("First".into()),
        cover: Some(PageLocation::LocalFile {
            path: "cover.png".into(),
        }),
        total_pages: Some(12),
        comic_id: comic_id("demo"),
        chapter_id: ChapterId("1".into()),
        page_index: 0,
        scroll_fraction: 0.,
        updated_at_unix: 1,
    };
    db.upsert_reading_progress(&row)?;
    let other = ReadingProgress {
        comic_id: comic_id("other"),
        updated_at_unix: 2,
        ..row.clone()
    };
    db.upsert_reading_progress(&other)?;
    row.chapter_id = ChapterId("2".into());
    row.chapter_title = None;
    row.total_pages = None;
    db.upsert_reading_progress(&row)?;
    assert_eq!(db.get_reading_progress(&row.comic_id)?.as_ref(), Some(&row));
    Connection::open(paths.library_db())?.execute(
        "UPDATE reading_progress SET cover_json='{' WHERE source_id=?",
        [&row.comic_id.source_id.0],
    )?;
    row.cover = None;
    assert_eq!(db.list_all_reading_progress()?, [other, row]);
    Ok(())
}

#[test]
fn reading_positions_round_trip_exactly_and_clamp_on_overwrite() -> TestResult {
    let tmp = tempfile::tempdir()?;
    let paths = AppPaths::under_root(tmp.path());
    let db = open(&paths)?;
    let mut progress = ReadingProgress {
        comic_title: None,
        chapter_title: None,
        cover: None,
        total_pages: None,
        comic_id: comic_id("local"),
        chapter_id: ChapterId("第1话".into()),
        page_index: 17,
        scroll_fraction: 0.123_456_79,
        updated_at_unix: 100,
    };
    let other = ReadingProgress {
        comic_id: comic_id("online"),
        updated_at_unix: 101,
        ..progress.clone()
    };
    assert_eq!(db.get_reading_progress(&progress.comic_id)?, None);
    db.upsert_reading_progress(&progress)?;
    db.upsert_reading_progress(&other)?;
    drop(db);
    let db = open(&paths)?;
    assert_eq!(
        db.list_all_reading_progress()?,
        [other.clone(), progress.clone()]
    );
    progress.chapter_id = ChapterId("next".into());
    progress.page_index = 0;
    progress.updated_at_unix = 102;
    for (input, expected) in [
        (f32::NAN, 0.0),
        (f32::INFINITY, 0.0),
        (f32::NEG_INFINITY, 0.0),
        (-0.1, 0.0),
        (1.3, 1.0),
        (0.5, 0.5),
    ] {
        progress.scroll_fraction = input;
        db.upsert_reading_progress(&progress)?;
        progress.scroll_fraction = expected;
        assert_eq!(
            db.get_reading_progress(&progress.comic_id)?.as_ref(),
            Some(&progress)
        );
    }
    assert_eq!(
        db.list_all_reading_progress()?,
        [progress.clone(), other.clone()]
    );
    db.delete_reading_progress(&progress.comic_id)?;
    assert_eq!(
        db.list_all_reading_progress()?,
        std::slice::from_ref(&other)
    );
    db.delete_reading_progress(&progress.comic_id)?;
    assert_eq!(db.get_reading_progress(&progress.comic_id)?, None);
    assert_eq!(db.list_all_reading_progress()?, [other]);
    Ok(())
}

#[test]
fn images_deduplicate_persist_repair_and_link_back_to_the_page() -> TestResult {
    let tmp = tempfile::tempdir()?;
    let paths = AppPaths::under_root(tmp.path());
    let dir = paths.favorite_images_dir();
    let db = open(&paths)?;
    let comic = comic_id("local");
    let chapter = ChapterId("vol 2".into());
    let bytes = b"\x89PNG\r\n\x1a\n\x00encoded page";
    let meta = FavoriteImageMeta {
        source_comic_id: Some(comic.clone()),
        source_comic_title: Some("comic?卷".into()),
        source_chapter_id: Some(chapter.clone()),
        source_page_index: Some(42),
        width: 1234,
        height: 5678,
        added_at_unix: 123,
    };
    assert!(matches!(
        db.save_favorite_image(&[], None, meta.clone()),
        Err(StorageError::InvalidFavoriteImage(_))
    ));
    let image = db.save_favorite_image(bytes, Some("../../evil"), meta.clone())?;
    assert_eq!(image.id.0, content_hash_hex(bytes));
    let path = fs::canonicalize(&dir)?.join(format!("comic_卷-p43-{}.png", &image.id.0[..8]));
    assert_eq!(Path::new(&image.local_file_path), path);
    assert_eq!(fs::read(&path)?, bytes);
    assert_eq!(image.source_comic_title, meta.source_comic_title);
    assert_eq!(
        (image.width, image.height, image.added_at_unix),
        (1234, 5678, 123)
    );
    drop(db);

    let db = open(&paths)?;
    let duplicate = db.save_favorite_image(bytes, Some("jpeg"), FavoriteImageMeta::default())?;
    assert_eq!(duplicate, image);
    assert_eq!(fs::read_dir(&dir)?.count(), 1);
    assert_eq!(db.list_favorite_images()?, std::slice::from_ref(&image));
    assert_eq!(
        db.find_favorite_image_by_source(&comic, &chapter, 42)?
            .as_ref(),
        Some(&image)
    );
    assert_eq!(
        db.find_favorite_image_by_source(&comic_id("other"), &chapter, 42)?,
        None
    );
    assert_eq!(
        db.find_favorite_image_by_source(&comic, &chapter, 41)?,
        None
    );
    assert_eq!(
        db.find_favorite_image_by_source(&comic, &ChapterId("other".into()), 42)?,
        None
    );

    fs::remove_file(&path)?;
    assert_eq!(db.save_favorite_image(bytes, Some("bmp"), meta)?, image);
    assert_eq!(fs::read(&path)?, bytes);
    assert_eq!(fs::read_dir(&dir)?.count(), 1);
    assert!(db.remove_favorite_image(&image.id)?);
    assert!(!db.remove_favorite_image(&image.id)?);
    assert!(!path.try_exists()?);
    assert_eq!(db.list_favorite_images()?, []);
    assert_eq!(
        db.find_favorite_image_by_source(&comic, &chapter, 42)?,
        None
    );
    Ok(())
}

#[test]
fn gallery_collision_falls_back_to_legacy_path_and_keeps_existing_file() -> TestResult {
    let tmp = tempfile::tempdir()?;
    let paths = AppPaths::under_root(tmp.path());
    let db = open(&paths)?;
    let bytes = b"new page";
    let hash = content_hash_hex(bytes);
    let dir = paths.favorite_images_dir();
    let human = dir.join(format!("Book-p1-{}.png", &hash[..8]));
    fs::write(&human, b"other image")?;
    let meta = FavoriteImageMeta {
        source_comic_title: Some("Book".into()),
        source_page_index: Some(0),
        ..FavoriteImageMeta::default()
    };
    let image = db.save_favorite_image(bytes, Some("png"), meta.clone())?;
    assert_eq!(
        Path::new(&image.local_file_path),
        fs::canonicalize(&dir)?.join(format!("{hash}.png"))
    );
    drop(db);
    fs::remove_file(&image.local_file_path)?;
    let db = open(&paths)?;
    assert_eq!(db.save_favorite_image(bytes, None, meta)?, image);
    assert_eq!(fs::read(&image.local_file_path)?, bytes);
    assert!(db.remove_favorite_image(&image.id)?);
    assert_eq!(fs::read(human)?, b"other image");
    Ok(())
}

#[test]
fn images_without_source_sort_by_time_then_hash_and_tolerate_missing_files() -> TestResult {
    let tmp = tempfile::tempdir()?;
    let paths = AppPaths::under_root(tmp.path());
    let db = open(&paths)?;
    let mut images = Vec::new();
    for (bytes, time) in [(b"a", 5), (b"b", 10), (b"c", 10)] {
        images.push(db.save_favorite_image(
            bytes,
            None,
            FavoriteImageMeta {
                added_at_unix: time,
                ..FavoriteImageMeta::default()
            },
        )?);
    }
    images.sort_by_key(|image| (std::cmp::Reverse(image.added_at_unix), image.id.0.clone()));
    assert_eq!(db.list_favorite_images()?, images);
    fs::remove_file(&images[0].local_file_path)?;
    assert!(db.remove_favorite_image(&images[0].id)?);
    assert_eq!(db.list_favorite_images()?, images[1..]);
    Ok(())
}

#[test]
fn redirected_row_cannot_remove_or_recreate_an_external_file() -> TestResult {
    let tmp = tempfile::tempdir()?;
    let paths = AppPaths::under_root(tmp.path());
    let db = open(&paths)?;
    let bytes = b"page";
    let image = db.save_favorite_image(bytes, Some("png"), FavoriteImageMeta::default())?;
    let outside = tmp
        .path()
        .join(format!("comic_卷-p43-{}.png", &image.id.0[..8]));
    let connection = Connection::open(paths.library_db())?;
    connection.execute(
        "UPDATE favorite_images SET local_file_path = ?1 WHERE id = ?2",
        params![outside.to_string_lossy(), image.id.0],
    )?;
    assert!(
        db.save_favorite_image(bytes, None, FavoriteImageMeta::default())
            .is_err()
    );
    assert!(!outside.try_exists()?);
    fs::write(&outside, b"unrelated")?;
    assert!(db.remove_favorite_image(&image.id)?);
    assert_eq!(fs::read(outside)?, b"unrelated");
    assert_eq!(db.list_favorite_images()?, []);
    Ok(())
}

#[test]
fn failed_rename_leaves_no_temp_file_or_row() -> TestResult {
    let tmp = tempfile::tempdir()?;
    let paths = AppPaths::under_root(tmp.path());
    let db = open(&paths)?;
    let bytes = b"page";
    let dir = paths.favorite_images_dir();
    let collision = dir.join(format!("{}.jpg", content_hash_hex(bytes)));
    fs::create_dir(&collision)?;
    assert!(matches!(
        db.save_favorite_image(bytes, Some("JPG"), FavoriteImageMeta::default()),
        Err(StorageError::Io { .. })
    ));
    assert_eq!(db.list_favorite_images()?, []);
    assert!(collision.is_dir());
    assert_eq!(fs::read_dir(dir)?.count(), 1);
    Ok(())
}

#[test]
fn concurrent_saves_share_one_file_across_clones_and_connections() -> TestResult {
    let tmp = tempfile::tempdir()?;
    let paths = AppPaths::under_root(tmp.path());
    let db = open(&paths)?;
    let barrier = Arc::new(Barrier::new(3));
    let mut workers = Vec::new();
    for (handle, hint) in [
        (db.clone(), "png"),
        (db.clone(), "jpg"),
        (open(&paths)?, "gif"),
    ] {
        let barrier = barrier.clone();
        workers.push(thread::spawn(move || {
            barrier.wait();
            handle.save_favorite_image(b"shared", Some(hint), FavoriteImageMeta::default())
        }));
    }
    for worker in workers {
        let image = worker.join().map_err(|_| "save panicked")??;
        assert_eq!(db.list_favorite_images()?, [image]);
    }
    assert_eq!(fs::read_dir(paths.favorite_images_dir())?.count(), 1);
    Ok(())
}

#[cfg(target_pointer_width = "64")]
#[test]
fn overflowing_page_index_cannot_wrap_or_leave_an_image() -> TestResult {
    let tmp = tempfile::tempdir()?;
    let paths = AppPaths::under_root(tmp.path());
    let db = open(&paths)?;
    let meta = FavoriteImageMeta {
        source_page_index: Some(usize::MAX),
        ..FavoriteImageMeta::default()
    };
    assert!(matches!(
        db.save_favorite_image(b"page", None, meta),
        Err(StorageError::Database(_))
    ));
    assert_eq!(fs::read_dir(paths.favorite_images_dir())?.count(), 0);
    assert_eq!(db.list_favorite_images()?, []);
    Ok(())
}

#[test]
fn migrate_v1_preserves_library_and_adds_source_state() -> TestResult {
    let tmp = tempfile::tempdir()?;
    let paths = AppPaths::under_root(tmp.path());
    paths.ensure_all()?;
    assert!(paths.sources_dir().is_dir());
    let saved = comic("local", "Old", 2);
    open(&paths)?.add_favorite_comic(&saved)?;
    revert_v6(&Connection::open(paths.library_db())?)?;
    Connection::open(paths.library_db())?.execute_batch(
        "DROP TABLE source_epochs; DROP TABLE installed_sources; DROP TABLE source_settings; DROP TABLE source_kv;
         DROP TABLE download_tasks; DROP TABLE comic_reading_modes; PRAGMA user_version=1;",
    )?;
    // A conflict late in the migration must roll back earlier v2 tables.
    let connection = Connection::open(paths.library_db())?;
    connection.execute_batch("CREATE TABLE download_tasks (dummy INTEGER);")?;
    assert!(matches!(open(&paths), Err(StorageError::Database(_))));
    assert_eq!(
        connection.query_row("PRAGMA user_version", [], |r| r.get::<_, i64>(0))?,
        1
    );
    connection.execute_batch("DROP TABLE download_tasks;")?;
    let db = open(&paths)?;
    assert_eq!(db.list_favorite_comics()?, [saved]);
    assert_eq!(db.list_installed_sources()?, []);
    assert_eq!(db.list_download_tasks()?, []);
    let data = serde_json::json!({"nested":["text",42,true]});
    db.save_data("a", "k", &data)?;
    db.save_setting("a", "k", &false.into())?;
    db.save_data("b", "k", &serde_json::Value::Null)?;
    drop(db);
    let db = open(&paths)?;
    assert_eq!(db.load_data("a", "k")?, Some(data));
    db.delete_data("a", "k")?;
    assert_eq!(db.load_data("a", "k")?, None);
    assert_eq!(db.load_data("b", "k")?, Some(serde_json::Value::Null));
    assert_eq!(db.load_setting("a", "k")?, Some(false.into()));
    assert_eq!(db.load_setting("b", "k")?, None);
    Ok(())
}

#[test]
fn source_state_reports_invalid_json_and_database_errors() -> TestResult {
    let tmp = tempfile::tempdir()?;
    let paths = AppPaths::under_root(tmp.path());
    let db = open(&paths)?;
    let connection = Connection::open(paths.library_db())?;
    connection.execute_batch(
        "INSERT INTO source_kv VALUES ('a','bad','{'); DROP TABLE source_settings;",
    )?;
    assert!(matches!(
        db.load_data("a", "bad"),
        Err(CoreError::Storage(_))
    ));
    assert!(matches!(
        db.load_setting("a", "key"),
        Err(CoreError::Storage(_))
    ));
    assert!(matches!(
        db.save_setting("a", "key", &true.into()),
        Err(CoreError::Storage(_))
    ));
    Ok(())
}

#[test]
fn installed_sources_and_download_tasks_round_trip() -> TestResult {
    let tmp = tempfile::tempdir()?;
    let paths = AppPaths::under_root(tmp.path());
    let db = open(&paths)?;
    let mut source = InstalledSourceRecord {
        id: SourceId("a".into()),
        name: "A".into(),
        version: "1".into(),
        script_file: "a.js".into(),
        source_url: None,
        enabled: true,
        added_at_unix: 4,
        sort_order: 9,
    };
    db.upsert_installed_source(&source)?;
    source.enabled = false;
    source.sort_order = 7;
    source.source_url = Some("https://example.org/a.js".into());
    db.upsert_installed_source(&source)?;
    let mut task = DownloadTask {
        comic_id: comic_id("a"),
        chapter_id: ChapterId("x".into()),
        comic_title: "A".into(),
        chapter_title: "X".into(),
        total_pages: 6,
        completed_pages: 0,
        status: DownloadStatus::Queued,
        local_dir: "pages".into(),
        error: None,
        updated_at_unix: 7,
    };
    for status in [
        DownloadStatus::Queued,
        DownloadStatus::Downloading,
        DownloadStatus::Paused,
        DownloadStatus::Completed,
        DownloadStatus::Failed,
    ] {
        task.status = status;
        db.upsert_download_task(&task)?;
        assert_eq!(db.list_download_tasks()?, std::slice::from_ref(&task));
    }
    Connection::open(paths.library_db())?
        .execute("UPDATE download_tasks SET status='invalid'", [])?;
    assert!(matches!(
        db.list_download_tasks(),
        Err(StorageError::Database(_))
    ));
    task.completed_pages = 3;
    task.error = Some("offline".into());
    db.upsert_download_task(&task)?;
    drop(db);
    let db = open(&paths)?;
    assert_eq!(db.list_installed_sources()?, [source]);
    assert_eq!(db.list_download_tasks()?, std::slice::from_ref(&task));
    db.save_data("a", "private_key", &true.into())?;
    db.save_data("b", "private_key", &true.into())?;
    db.save_setting("a", "quality", &true.into())?;
    let epoch = db.cache_generation("a")?;
    assert!(epoch > 0);
    drop(db);
    let db = open(&paths)?;
    assert_eq!(db.cache_generation("a")?, epoch);
    assert!(db.remove_installed_source("a")?);
    assert!(db.cache_generation("a")? > epoch);
    assert_eq!(db.cache_generation("b")?, 0);
    assert_eq!(db.load_data("a", "private_key")?, None);
    assert_eq!(db.load_data("b", "private_key")?, Some(true.into()));
    assert!(!db.remove_installed_source("a")?);
    assert!(!db.remove_download_task(&comic_id("b"), &task.chapter_id)?);
    assert!(db.remove_download_task(&task.comic_id, &task.chapter_id)?);
    assert_eq!(db.list_download_tasks()?, []);
    Ok(())
}

#[test]
fn v3_conflict_rolls_back_intermediate_v2_tables() -> TestResult {
    let tmp = tempfile::tempdir()?;
    let paths = AppPaths::under_root(tmp.path());
    let saved = comic("local", "Book", 1);
    open(&paths)?.add_favorite_comic(&saved)?;
    let conn = Connection::open(paths.library_db())?;
    revert_v6(&conn)?;
    // Leave a conflicting v3 table so the migration fails after all v2 steps.
    conn.execute_batch(
        "DROP TABLE source_epochs; DROP TABLE installed_sources; DROP TABLE source_settings; DROP TABLE source_kv;
         DROP TABLE download_tasks; PRAGMA user_version=1;",
    )?;
    assert!(matches!(open(&paths), Err(StorageError::Database(_))));
    assert_eq!(
        conn.query_row("PRAGMA user_version", [], |row| row.get::<_, i64>(0))?,
        1
    );
    conn.execute_batch("DROP TABLE comic_reading_modes;")?;
    let db = open(&paths)?;
    assert_eq!(db.list_favorite_comics()?, [saved]);
    assert!(db.list_all_comic_reading_modes()?.is_empty());
    Ok(())
}

#[test]
fn migrate_v4_does_not_infer_catalog_trust_from_a_download_url() -> TestResult {
    let tmp = tempfile::tempdir()?;
    let paths = AppPaths::under_root(tmp.path());
    drop(open(&paths)?);
    let conn = Connection::open(paths.library_db())?;
    revert_v6(&conn)?;
    conn.execute_batch(
        "DROP TABLE source_epochs;
         INSERT INTO installed_sources VALUES
            ('demo','Demo','1','demo.js','https://example.org/demo.js',1,8,0);
         PRAGMA user_version=4;",
    )?;
    let db = open(&paths)?;
    let records = db.list_installed_sources()?;
    assert_eq!(
        records[0].source_url.as_deref(),
        Some("https://example.org/demo.js")
    );
    assert_eq!(db.source_catalog("demo")?, None);
    assert_eq!(db.cache_generation("demo")?, 0);
    db.commit_source_install(
        &records[0],
        Some("https://example.org/index.json"),
        &std::collections::HashMap::new(),
        &std::collections::HashMap::new(),
    )?;
    drop(db);
    let db = open(&paths)?;
    assert_eq!(
        db.source_catalog("demo")?.as_deref(),
        Some("https://example.org/index.json")
    );
    assert_eq!(db.cache_generation("demo")?, 1);
    Ok(())
}

#[test]
fn migrate_v3_preserves_source_order_and_reorders_atomically() -> TestResult {
    let tmp = tempfile::tempdir()?;
    let paths = AppPaths::under_root(tmp.path());
    drop(open(&paths)?);
    let conn = Connection::open(paths.library_db())?;
    revert_v6(&conn)?;
    conn.execute_batch(
        "DROP TABLE source_epochs; ALTER TABLE installed_sources DROP COLUMN sort_order;
         INSERT INTO installed_sources VALUES
            ('c','C','1','c.js',NULL,1,8),
            ('a','A','1','a.js',NULL,1,3),
            ('b','B','1','b.js',NULL,0,8);
         PRAGMA user_version=3;
         CREATE TRIGGER fail_rank BEFORE UPDATE ON installed_sources
         BEGIN SELECT RAISE(ABORT, 'failed rank'); END;",
    )?;
    assert!(matches!(open(&paths), Err(StorageError::Database(_))));
    let version = || conn.query_row("PRAGMA user_version", [], |r| r.get::<_, i64>(0));
    assert_eq!(version()?, 3);
    conn.execute_batch("DROP TRIGGER fail_rank;")?;
    let db = open(&paths)?;
    assert_eq!(version()?, 6);
    let original = db.list_installed_sources()?;
    let positions = |rows: &[InstalledSourceRecord]| {
        rows.iter()
            .map(|r| (r.id.clone(), r.sort_order))
            .collect::<Vec<_>>()
    };
    let [a, b, c] = ["a", "b", "c"].map(|k| SourceId(k.into()));
    assert_eq!(
        positions(&original),
        [(b.clone(), 0), (c.clone(), 1), (a.clone(), 2)]
    );
    assert!(!original[0].enabled);
    for invalid in [
        vec![a.clone(), b.clone()],
        vec![a.clone(), c.clone(), c.clone()],
        vec![a.clone(), b.clone(), SourceId("unknown".into())],
    ] {
        assert!(matches!(
            db.reorder_installed_sources(&invalid),
            Err(StorageError::InvalidSourceOrder)
        ));
        assert_eq!(db.list_installed_sources()?, original);
    }
    db.reorder_installed_sources(&[c.clone(), a.clone(), b.clone()])?;
    drop(db);
    let reordered = open(&paths)?.list_installed_sources()?;
    assert_eq!(positions(&reordered), [(c, 0), (a, 1), (b, 2)]);
    assert!(!reordered[2].enabled);
    Ok(())
}

#[test]
fn migrate_v2_preserves_source_state_and_stores_modes_per_comic() -> TestResult {
    let tmp = tempfile::tempdir()?;
    let paths = AppPaths::under_root(tmp.path());
    open(&paths)?.save_data("demo", "key", &true.into())?;
    let conn = Connection::open(paths.library_db())?;
    revert_v6(&conn)?;
    conn.execute_batch(
        "DROP TABLE comic_reading_modes;
        DROP TABLE source_epochs; ALTER TABLE installed_sources DROP COLUMN sort_order; PRAGMA user_version=2;",
    )?;
    let db = open(&paths)?;
    assert_eq!(
        conn.query_row("PRAGMA user_version", [], |r| r.get::<_, i64>(0))?,
        6
    );
    assert_eq!(db.load_data("demo", "key")?, Some(true.into()));
    let local = comic_id("local");
    let remote = comic_id("demo");
    assert_eq!(db.get_comic_reading_mode(&local)?, None);
    db.upsert_comic_reading_mode(&remote, ReadingMode::VerticalPaged, 1)?;
    for (i, mode) in ReadingMode::ALL.into_iter().enumerate() {
        db.upsert_comic_reading_mode(&local, mode, i64::try_from(i)?)?;
        assert_eq!(db.get_comic_reading_mode(&local)?, Some(mode));
        assert_eq!(serde_json::to_value(mode)?, mode.as_str());
    }
    drop(db);
    let modes = open(&paths)?.list_all_comic_reading_modes()?;
    assert_eq!(modes.len(), 2);
    assert_eq!(modes[&local], ReadingMode::VerticalContinuous);
    assert_eq!(modes[&remote], ReadingMode::VerticalPaged);
    assert_eq!(
        conn.query_row(
            "SELECT updated_at_unix FROM comic_reading_modes WHERE source_id='local'",
            [],
            |r| r.get::<_, i64>(0)
        )?,
        3
    );
    Ok(())
}

fn revert_v6(conn: &Connection) -> TestResult {
    conn.execute_batch("ALTER TABLE reading_progress DROP COLUMN comic_title;
        ALTER TABLE reading_progress DROP COLUMN chapter_title;
        ALTER TABLE reading_progress DROP COLUMN cover_json;
        ALTER TABLE reading_progress DROP COLUMN total_pages;
        DROP TABLE comic_reading_modes;
        CREATE TABLE comic_reading_modes(source_id TEXT NOT NULL, raw_id TEXT NOT NULL,
            reading_mode TEXT NOT NULL, updated_at_unix INTEGER NOT NULL, PRIMARY KEY(source_id, raw_id));
        PRAGMA user_version=5;")?;
    Ok(())
}

#[test]
fn migrate_v5_to_v6_preserves_progress_and_modes() -> TestResult {
    let tmp = tempfile::tempdir()?;
    let paths = AppPaths::under_root(tmp.path());
    drop(open(&paths)?);
    let conn = Connection::open(paths.library_db())?;
    revert_v6(&conn)?;
    conn.execute_batch(
        "INSERT INTO reading_progress VALUES ('demo','a','ch',7,0.5,11);
        INSERT INTO comic_reading_modes VALUES ('demo','a','vertical_paged',9);",
    )?;
    let db = open(&paths)?;
    let mut row = db.list_all_reading_progress()?.remove(0);
    let id = row.comic_id.clone();
    assert_eq!(
        (row.page_index, row.updated_at_unix, row.cover.clone()),
        (7, 11, None)
    );
    assert_eq!(
        db.get_comic_reading_mode(&id)?,
        Some(ReadingMode::VerticalPaged)
    );
    assert!(db.list_all_comic_reading_directions()?.is_empty());
    db.save_comic_reading_direction(&id, ReadingDirection::Rtl, 12)?;
    assert_eq!(
        db.get_comic_reading_mode(&id)?,
        Some(ReadingMode::VerticalPaged)
    );
    db.upsert_comic_reading_mode(&id, ReadingMode::HorizontalContinuous, 13)?;
    let other = comic_id("local");
    db.save_comic_reading_direction(&other, ReadingDirection::Ltr, 14)?;
    assert_eq!(db.get_comic_reading_mode(&other)?, None);
    assert_eq!(db.list_all_comic_reading_modes()?.len(), 1);
    let directions = open(&paths)?.list_all_comic_reading_directions()?;
    assert_eq!(directions[&id], ReadingDirection::Rtl);
    assert_eq!(directions[&other], ReadingDirection::Ltr);
    let legacy = row.clone();
    row.comic_title = Some("漫画".into());
    row.chapter_title = Some("序章".into());
    row.cover = Some(PageLocation::LocalFile {
        path: "test.png".into(),
    });
    row.total_pages = Some(20);
    db.upsert_reading_progress(&row)?;
    db.upsert_reading_progress(&legacy)?;
    assert_eq!(db.list_all_reading_progress()?, [row.clone()]);
    row.comic_id = other;
    db.upsert_reading_progress(&row)?;
    db.clear_all_reading_progress()?;
    assert_eq!(open(&paths)?.list_all_reading_progress()?, []);
    assert_eq!(db.list_all_comic_reading_modes()?.len(), 1);
    Ok(())
}
