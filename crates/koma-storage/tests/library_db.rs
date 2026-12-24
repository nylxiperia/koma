use std::{
    collections::HashSet,
    fs,
    path::Path,
    sync::{Arc, Barrier},
    thread,
};

use koma_core::{
    ChapterId, ComicId, ComicSummary, FavoriteComic, PageLocation, ReadingProgress, SourceId,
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
    assert_eq!(version, 1);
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
    conn.execute_batch("PRAGMA user_version = 2;")?;
    assert!(matches!(
        open(&paths),
        Err(StorageError::UnsupportedSchema(2))
    ));
    assert_eq!(
        conn.query_row("PRAGMA user_version", [], |r| r.get::<_, i64>(0))?,
        2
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
fn reading_positions_round_trip_exactly_and_clamp_on_overwrite() -> TestResult {
    let tmp = tempfile::tempdir()?;
    let paths = AppPaths::under_root(tmp.path());
    let db = open(&paths)?;
    let mut progress = ReadingProgress {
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
    assert!(db.delete_reading_progress(&progress.comic_id)?);
    assert!(!db.delete_reading_progress(&progress.comic_id)?);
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
        source_comic_title: Some("comic".into()),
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
    let path = fs::canonicalize(&dir)?.join(format!("{}.png", image.id.0));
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
    let outside = tmp.path().join(format!("{}.png", image.id.0));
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
