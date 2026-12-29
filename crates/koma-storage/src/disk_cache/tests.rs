use super::*;
fn test_db(cache: &DiskCache) -> StorageResult<Connection> {
    cache.flush()?;
    Ok(Connection::open(
        cache.blobs.with_file_name("index.sqlite"),
    )?)
}

fn age(cache: &DiskCache, key: &str) -> StorageResult<()> {
    let digest = *blake3::hash(key.as_bytes()).as_bytes();
    test_db(cache)?.execute(
        "UPDATE images SET last_accessed_unix=0 WHERE digest=?",
        [digest],
    )?;
    cache.index.entries.pin().update(digest, |meta| EntryMeta {
        last_accessed: 0,
        ..*meta
    });
    Ok(())
}

type TestResult = Result<(), Box<dyn std::error::Error>>;

#[test]
fn failed_compensation_rebuilds_live_index_from_committed_rows() -> TestResult {
    let dir = tempfile::tempdir()?;
    let cache = DiskCache::open(dir.path(), 4)?;
    cache.put("victim", b"123")?;
    cache.put("kept", b"x")?;
    let db = test_db(&cache)?;
    // The new row commits and evicts the victim. Block the rename and
    // then reject restoration of the victim, rolling back compensation.
    fs::create_dir(cache.path(blake3::hash(b"blocked")))?;
    db.execute_batch(
        "CREATE TRIGGER reject_restore BEFORE INSERT ON images WHEN NEW.size = 3
         BEGIN SELECT RAISE(ABORT, 'cannot restore victim'); END;",
    )?;
    assert!(cache.put("blocked", b"12").is_err());
    assert_eq!(
        cache.stats()?,
        DiskCacheStats {
            entry_count: 1,
            total_bytes: 1
        }
    );
    assert_eq!(cache.get("kept"), Some(vec![b'x']));
    assert!(cache.get("victim").is_none());
    assert_eq!(
        db.query_row("SELECT COUNT(*) FROM images", [], |r| r.get::<_, i64>(0))?,
        1
    );
    Ok(())
}

#[test]
fn directory_lock_lasts_until_actor_shutdown() -> TestResult {
    let dir = tempfile::tempdir()?;
    let first = DiskCache::open(dir.path(), 10)?;
    let staging = dir.path().join("staging");
    let mut pending = NamedTempFile::new_in(&staging)?;
    pending.write_all(b"partial")?;
    let (file, orphan) = pending.keep()?;
    drop(file);
    first.clear()?;
    assert!(matches!(DiskCache::open(dir.path(), 10),
        Err(StorageError::Io { source, .. }) if source.kind() == ErrorKind::WouldBlock));
    assert_eq!(fs::read(&orphan)?, b"partial");
    drop(first);
    let reopened = DiskCache::open(dir.path(), 10)?;
    assert_eq!(fs::read_dir(staging)?.count(), 0);
    reopened.put("page", b"ok")?;
    assert_eq!(reopened.get("page").as_deref(), Some(b"ok".as_slice()));
    Ok(())
}

#[test]
fn wrong_length_is_repaired_without_reopening() -> TestResult {
    let dir = tempfile::tempdir()?;
    let cache = DiskCache::open(dir.path(), 10)?;
    cache.put("page", b"123")?;
    let path = cache.path(blake3::hash(b"page"));
    fs::write(&path, b"0")?;
    assert!(cache.get("page").is_none());
    cache.flush()?;
    assert_eq!(cache.stats()?, DiskCacheStats::default());
    assert!(!path.exists());
    Ok(())
}

#[test]
fn clear_rejects_inflight_writes_and_rollback_preserves_blobs() -> TestResult {
    let dir = tempfile::tempdir()?;
    let cache = DiskCache::open(dir.path(), 4)?;
    let generation = cache.generation();
    assert!(cache.put_if_generation(generation, "a", b"aa")?);
    cache.put("b", b"bb")?;
    test_db(&cache)?.execute_batch(
        "CREATE TRIGGER reject_delete BEFORE DELETE ON images
         BEGIN SELECT RAISE(ABORT, 'rollback'); END;",
    )?;
    assert!(cache.put("b", b"bbbb").is_err());
    assert!(cache.set_max_bytes(0).is_err());
    assert!(cache.clear().is_err());
    assert_eq!(cache.generation(), generation);
    assert_eq!(cache.get("a").as_deref(), Some(b"aa".as_slice()));
    assert_eq!(cache.get("b").as_deref(), Some(b"bb".as_slice()));
    test_db(&cache)?.execute_batch("DROP TRIGGER reject_delete")?;
    cache.clear()?;
    assert!(!cache.put_if_generation(generation, "a", b"late")?);
    assert_eq!(fs::read_dir(&cache.blobs)?.count(), 0);
    assert!(cache.put_if_generation(cache.generation(), "a", b"new")?);
    Ok(())
}

#[test]
fn startup_repairs_legacy_sizes_orphans_missing_and_failed_publication() -> TestResult {
    let dir = tempfile::tempdir()?;
    Connection::open(dir.path().join("index.sqlite"))?.execute_batch(
        "CREATE TABLE images(digest BLOB PRIMARY KEY, size INTEGER, last_accessed_unix INTEGER);",
    )?;
    let cache = DiskCache::open(dir.path(), 32)?;
    for key in ["good", "missing", "negative", "zero"] {
        cache.put(key, b"ok")?;
    }
    fs::remove_file(cache.path(blake3::hash(b"missing")))?;
    fs::write(cache.blobs.join(".interrupted"), b"tmp")?;
    for (key, size) in [("negative", -1), ("zero", 0)] {
        test_db(&cache)?.execute(
            "UPDATE images SET size=? WHERE digest=?",
            params![size, blake3::hash(key.as_bytes()).as_bytes()],
        )?;
    }
    drop(cache);
    let cache = DiskCache::open(dir.path(), 32)?;
    assert_eq!(cache.stats()?.entry_count, 1);
    assert_eq!(fs::read_dir(&cache.blobs)?.count(), 1);
    assert!(cache.get("good").is_some());
    fs::create_dir(cache.path(blake3::hash(b"blocked")))?;
    assert!(cache.put("blocked", &[1; 32]).is_err());
    assert!(cache.get("good").is_some());
    drop(cache);
    let cache = DiskCache::open(dir.path(), 32)?;
    assert!(cache.get("good").is_some());
    assert_eq!(cache.stats()?.entry_count, 1);
    Ok(())
}

#[cfg(windows)]
#[test]
fn locked_blob_survives_read_error_and_cannot_undo_eviction_or_clear() -> TestResult {
    use std::os::windows::fs::OpenOptionsExt;
    let dir = tempfile::tempdir()?;
    let cache = DiskCache::open(dir.path(), 2)?;
    cache.put("a", b"aa")?;
    let path = cache.path(blake3::hash(b"a"));
    let lock = fs::File::options().read(true).share_mode(0).open(&path)?;
    assert_eq!(cache.get("a"), None);
    assert_eq!(cache.stats()?.entry_count, 1);
    cache.put("b", b"bb")?;
    assert!(cache.get("b").is_some());
    cache.clear()?;
    assert_eq!(cache.stats()?.entry_count, 0);
    drop(lock);
    cache.clear()?;
    assert!(!path.exists());
    Ok(())
}

#[test]
fn overwrite_persist_and_skip_invalid_entries() -> TestResult {
    let dir = tempfile::tempdir()?;
    let key = "cover/../../https://host/?a=1";
    let cache = DiskCache::open(dir.path(), 5)?;
    cache.put(key, b"old")?;
    cache.put(key, b"new!")?;
    cache.put(key, b"")?;
    cache.put(key, b"too big")?;
    drop(cache);
    let cache = DiskCache::open(dir.path(), 5)?;
    assert_eq!(cache.get(key).as_deref(), Some(b"new!".as_slice()));
    assert_eq!(
        cache.stats()?,
        DiskCacheStats {
            total_bytes: 4,
            entry_count: 1
        }
    );
    Ok(())
}

#[test]
fn blob_reads_release_index_and_throttle_access_writes() -> TestResult {
    let tmp = tempfile::tempdir()?;
    let cache = DiskCache::open(tmp.path(), 20)?;
    cache.put("page", b"data")?;
    let digest = blake3::hash(b"page");
    let db = test_db(&cache)?;
    db.execute_batch(
        "CREATE TABLE touches (t INTEGER);
        CREATE TRIGGER count_touch AFTER UPDATE OF last_accessed_unix ON images
        BEGIN INSERT INTO touches VALUES (NEW.last_accessed_unix); END;",
    )?;
    let bytes = cache.read_with(digest, |path| {
        cache.flush().map_err(std::io::Error::other)?;
        fs::read(path)
    })?;
    assert_eq!(bytes.as_deref(), Some(b"data".as_slice()));
    cache.flush()?;
    let changes = || {
        db.query_row("SELECT COUNT(*) FROM touches", [], |row| {
            row.get::<_, i64>(0)
        })
    };
    assert_eq!(changes()?, 0);
    age(&cache, "page")?;
    assert!(cache.get("page").is_some());
    assert!(cache.get("page").is_some());
    cache.flush()?;
    assert_eq!(changes()?, 2);
    Ok(())
}

#[test]
fn reads_refresh_lru_and_lowering_limit_trims_files() -> TestResult {
    let dir = tempfile::tempdir()?;
    let cache = DiskCache::open(dir.path(), 6)?;
    cache.put("a", b"aaa")?;
    cache.put("b", b"bbb")?;
    age(&cache, "a")?;
    assert!(cache.get("a").is_some());
    cache.put("c", b"cc")?;
    assert!(cache.get("b").is_none());
    assert!(!cache.path(blake3::hash(b"b")).exists());
    cache.set_max_bytes(2)?;
    assert!(cache.get("a").is_none());
    assert_eq!(cache.stats()?.total_bytes, 2);
    assert_eq!(fs::read_dir(&cache.blobs)?.count(), 1);
    cache.set_max_bytes(0)?;
    assert_eq!(cache.stats()?, DiskCacheStats::default());
    Ok(())
}

#[test]
fn missing_blobs_are_forgotten_and_clear_removes_orphans() -> TestResult {
    let dir = tempfile::tempdir()?;
    let cache = DiskCache::open(dir.path(), 10)?;
    cache.put("a", b"xyz")?;
    fs::remove_file(
        dir.path()
            .join("blobs")
            .join(blake3::hash(b"a").to_hex().as_str()),
    )?;
    assert!(cache.get("a").is_none());
    cache.flush()?;
    assert_eq!(cache.stats()?, DiskCacheStats::default());
    cache.put("b", b"abc")?;
    fs::write(cache.blobs.join("orphan"), b"x")?;
    cache.clear()?;
    assert_eq!(cache.stats()?, DiskCacheStats::default());
    assert_eq!(fs::read_dir(&cache.blobs)?.count(), 0);
    Ok(())
}

#[test]
fn concurrent_reads_writes_and_clear_preserve_index_and_flush_touches() -> TestResult {
    let dir = tempfile::tempdir()?;
    let cache = DiskCache::open(dir.path(), 64)?;
    cache.put("a", b"old")?;
    age(&cache, "a")?;
    // Both the actor and another reader must make progress inside a read.
    let bytes = cache.read_with(blake3::hash(b"a"), |path| {
        let bytes = fs::read(path)?;
        assert_eq!(cache.get("a"), Some(bytes.clone()));
        cache.clear().map_err(std::io::Error::other)?;
        Ok(bytes)
    })?;
    assert_eq!(bytes.as_deref(), Some(b"old".as_slice()));
    assert!(cache.index.entries.pin().is_empty());
    thread::scope(|scope| {
        let start = Arc::new(std::sync::Barrier::new(6));
        for worker in 0..6 {
            let cache = &cache;
            let start = start.clone();
            scope.spawn(move || {
                start.wait();
                for n in 0..64 {
                    let key = format!("{}", n % 8);
                    match worker {
                        0 if n % 4 == 0 => assert!(cache.clear().is_ok()),
                        1 | 2 => assert!(cache.put(&key, &[worker; 8]).is_ok()),
                        _ => {
                            if let Some(bytes) = cache.get(&key) {
                                assert!(bytes == [1; 8] || bytes == [2; 8]);
                            }
                        }
                    }
                }
            });
        }
    });
    cache.flush()?;
    let stats = cache.stats()?;
    assert_eq!(stats.entry_count, cache.index.entries.len() as u64);
    assert_eq!(stats.total_bytes, stats.entry_count * 8);
    drop(cache);
    let cache = DiskCache::open(dir.path(), 64)?;
    assert_eq!(cache.stats()?, stats);
    cache.clear()?;
    for key in ["a", "b", "c"] {
        cache.put(key, b"data")?;
        age(&cache, key)?;
    }
    assert!(cache.get("a").is_some());
    assert!(cache.get("b").is_some());
    cache.flush()?;
    assert_eq!(
        test_db(&cache)?.query_row(
            "SELECT COUNT(*) FROM images WHERE last_accessed_unix>0",
            [],
            |r| r.get::<_, i64>(0)
        )?,
        2
    );
    assert!(cache.get("c").is_some());
    drop(cache);
    let cache = DiskCache::open(dir.path(), 64)?;
    assert_eq!(cache.stats()?.entry_count, 3);
    assert!(
        cache
            .index
            .entries
            .pin()
            .iter()
            .all(|(_, meta)| meta.last_accessed > 0)
    );
    Ok(())
}

#[test]
fn failed_put_rolls_back_touches_and_keeps_them_for_retry() -> TestResult {
    let dir = tempfile::tempdir()?;
    let cache = DiskCache::open(dir.path(), 32)?;
    cache.put("old", b"old")?;
    age(&cache, "old")?;
    drop(cache);
    let db = Connection::open(dir.path().join("index.sqlite"))?;
    db.execute_batch(
        "CREATE TRIGGER reject_insert BEFORE INSERT ON images
         BEGIN SELECT RAISE(ABORT, 'rollback'); END;",
    )?;
    let index = Index::default();
    index.max_bytes.store(32, Ordering::Relaxed);
    let digest = *blake3::hash(b"old").as_bytes();
    let mut actor = Actor {
        db,
        blobs: dir.path().join("blobs"),
        index,
        touches: HashMap::from([(digest, 42)]),
        _lock: ProcessLock::acquire(&dir.path().join("cache.lock"), "busy")?,
    };
    actor.reconcile()?;
    let file = NamedTempFile::new_in(dir.path())?;
    assert!(
        actor
            .put(None, *blake3::hash(b"new").as_bytes(), file, 3)
            .is_err()
    );
    assert_eq!(actor.touches.get(&digest), Some(&42));
    let last_access = |db: &Connection| {
        db.query_row(
            "SELECT last_accessed_unix FROM images WHERE digest=?",
            [digest],
            |r| r.get::<_, i64>(0),
        )
    };
    assert_eq!(last_access(&actor.db)?, 0);
    actor.db.execute_batch("DROP TRIGGER reject_insert")?;
    let mut file = NamedTempFile::new_in(dir.path())?;
    file.write_all(b"new")?;
    assert!(actor.put(None, *blake3::hash(b"new").as_bytes(), file, 3)?);
    assert!(actor.touches.is_empty());
    assert_eq!(last_access(&actor.db)?, 42);
    Ok(())
}
