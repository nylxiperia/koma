//! Byte-bounded cache of encoded images. Only key digests reach the index or disk.
use std::{
    collections::HashMap,
    fs,
    io::{ErrorKind, Write},
    path::{Path, PathBuf},
    sync::{
        Arc, Mutex,
        atomic::{AtomicU64, Ordering},
        mpsc::{self, Receiver, RecvTimeoutError, Sender, SyncSender},
    },
    thread::{self, JoinHandle},
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

use papaya::{Compute, Operation};
use rusqlite::{Connection, TransactionBehavior, params};
use tempfile::NamedTempFile;

use crate::{StorageError, StorageResult};

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct DiskCacheStats {
    pub total_bytes: u64,
    pub entry_count: u64,
}

type Digest = [u8; 32];
type Reply<T> = Sender<StorageResult<T>>;

#[derive(Clone, Copy)]
struct EntryMeta {
    size: u64,
    last_accessed: i64,
}

// Only the actor changes membership and sizes. Readers may advance timestamps.
#[derive(Clone, Default)]
struct Index {
    entries: Arc<papaya::HashMap<Digest, EntryMeta>>,
    generation: Arc<AtomicU64>,
    stats: Arc<Mutex<DiskCacheStats>>,
    max_bytes: Arc<AtomicU64>,
}

impl Index {
    fn stats(&self) -> std::sync::MutexGuard<'_, DiskCacheStats> {
        self.stats
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    fn insert(&self, digest: Digest, meta: EntryMeta) {
        let previous = self.entries.pin().insert(digest, meta).copied();
        let mut stats = self.stats();
        stats.entry_count += u64::from(previous.is_none());
        stats.total_bytes = stats.total_bytes - previous.map_or(0, |old| old.size) + meta.size;
    }

    fn remove(&self, digest: &Digest) {
        if let Some(old) = self.entries.pin().remove(digest) {
            let mut stats = self.stats();
            stats.total_bytes -= old.size;
            stats.entry_count -= 1;
        }
    }

    fn clear(&self) {
        self.entries.pin().clear();
        *self.stats() = DiskCacheStats::default();
    }
}

enum ActorMsg {
    Touch {
        digest: Digest,
        accessed: i64,
    },
    RemoveMissing {
        digest: Digest,
        expected_accessed: i64,
    },
    Put {
        expected_gen: Option<u64>,
        digest: Digest,
        temp_file: NamedTempFile,
        size: u64,
        reply: Reply<bool>,
    },
    Clear {
        reply: Reply<()>,
    },
    SetMaxBytes {
        max_bytes: u64,
        reply: Reply<()>,
    },
    Flush {
        reply: Reply<()>,
    },
    Shutdown,
}

pub struct DiskCache {
    blobs: PathBuf,
    index: Index,
    tx: SyncSender<ActorMsg>,
    worker: Option<JoinHandle<()>>,
}

impl Drop for DiskCache {
    fn drop(&mut self) {
        let _ = self.tx.send(ActorMsg::Shutdown);
        if let Some(worker) = self.worker.take()
            && worker.join().is_err()
        {
            eprintln!("Disk cache worker panicked");
        }
    }
}

impl DiskCache {
    pub fn open(cache_dir: impl AsRef<Path>, max_bytes: u64) -> StorageResult<Self> {
        let dir = cache_dir.as_ref();
        let blobs = dir.join("blobs");
        fs::create_dir_all(&blobs).map_err(|e| StorageError::io(&blobs, e))?;
        let lock_path = dir.join("cache.lock");
        let lock = fs::File::options()
            .create(true)
            .truncate(false)
            .read(true)
            .write(true)
            .open(&lock_path)
            .map_err(|e| StorageError::io(&lock_path, e))?;
        lock.try_lock().map_err(|error| {
            let cause = match error {
                fs::TryLockError::WouldBlock => std::io::Error::new(
                    ErrorKind::WouldBlock,
                    "image cache is already in use by another instance",
                ),
                fs::TryLockError::Error(e) => e,
            };
            StorageError::io(&lock_path, cause)
        })?;
        let db = Connection::open(dir.join("index.sqlite"))?;
        db.pragma_update(None, "journal_mode", "WAL")?;
        db.pragma_update(None, "synchronous", "NORMAL")?;
        db.execute_batch(
            "CREATE TABLE IF NOT EXISTS images (
                digest BLOB PRIMARY KEY NOT NULL,
                size INTEGER NOT NULL CHECK(size > 0),
                last_accessed_unix INTEGER NOT NULL
             );
             CREATE INDEX IF NOT EXISTS images_lru ON images(last_accessed_unix);",
        )?;
        let index = Index::default();
        index.max_bytes.store(max_bytes, Ordering::Relaxed);
        let mut actor = Actor {
            db,
            blobs: blobs.clone(),
            index: index.clone(),
            touches: HashMap::new(),
            _lock: lock,
        };
        actor.reconcile()?;
        let (tx, rx) = mpsc::sync_channel(256);
        let worker = thread::Builder::new()
            .name("koma-disk-cache".into())
            .spawn(move || actor.run(&rx))
            .map_err(|e| StorageError::io(dir, e))?;
        Ok(Self {
            blobs,
            index,
            tx,
            worker: Some(worker),
        })
    }

    fn request<T>(&self, message: impl FnOnce(Reply<T>) -> ActorMsg) -> StorageResult<T> {
        let stopped = || {
            StorageError::io(
                &self.blobs,
                std::io::Error::new(ErrorKind::BrokenPipe, "disk cache worker stopped"),
            )
        };
        let (reply, result) = mpsc::channel();
        self.tx.send(message(reply)).map_err(|_| stopped())?;
        result.recv().map_err(|_| stopped())?
    }

    fn path(&self, digest: blake3::Hash) -> PathBuf {
        self.blobs.join(digest.to_hex().as_str())
    }

    pub fn get(&self, key: &str) -> Option<Vec<u8>> {
        self.read_with(blake3::hash(key.as_bytes()), |path| fs::read(path))
            .unwrap_or_else(|error| {
                eprintln!("Reading image cache: {error}");
                None
            })
    }

    fn read_with(
        &self,
        hash: blake3::Hash,
        load: impl FnOnce(&Path) -> std::io::Result<Vec<u8>>,
    ) -> StorageResult<Option<Vec<u8>>> {
        let digest = *hash.as_bytes();
        let Some(meta) = self.index.entries.pin().get(&digest).copied() else {
            return Ok(None);
        };
        // Release the pin before file I/O. Publication uses an atomic rename.
        let path = self.path(hash);
        let bytes = match load(&path) {
            Ok(bytes) if bytes.len() as u64 == meta.size => Some(bytes),
            Ok(_) => None,
            Err(error) if error.kind() == ErrorKind::NotFound => None,
            Err(error) => return Err(StorageError::io(&path, error)),
        };
        let Some(bytes) = bytes else {
            let _ = self.tx.send(ActorMsg::RemoveMissing {
                digest,
                expected_accessed: meta.last_accessed,
            });
            return Ok(None);
        };
        let now = unix_micros();
        if now.saturating_sub(meta.last_accessed) > 60_000_000 {
            let guard = self.index.entries.pin();
            let result = guard.compute(digest, |entry| match entry {
                Some((_, current)) if current.last_accessed == meta.last_accessed => {
                    Operation::Insert(EntryMeta {
                        last_accessed: now,
                        ..*current
                    })
                }
                _ => Operation::Abort(()),
            });
            if matches!(result, Compute::Updated { .. }) {
                let _ = self.tx.try_send(ActorMsg::Touch {
                    digest,
                    accessed: now,
                });
            }
        }
        Ok(Some(bytes))
    }

    pub fn put(&self, key: &str, bytes: &[u8]) -> StorageResult<()> {
        self.write(None, key, bytes).map(drop)
    }

    pub fn generation(&self) -> u64 {
        self.index.generation.load(Ordering::Acquire)
    }

    pub fn put_if_generation(
        &self,
        expected_gen: u64,
        key: &str,
        bytes: &[u8],
    ) -> StorageResult<bool> {
        self.write(Some(expected_gen), key, bytes)
    }

    fn write(&self, expected_gen: Option<u64>, key: &str, bytes: &[u8]) -> StorageResult<bool> {
        let size = bytes.len() as u64;
        if size == 0
            || size > self.index.max_bytes.load(Ordering::Acquire)
            || expected_gen.is_some_and(|generation| generation != self.generation())
        {
            return Ok(false);
        }
        // Stage beside blobs/ so a concurrent clear cannot sweep an in-progress put.
        let dir = self.blobs.parent().unwrap_or(&self.blobs);
        let mut temp_file = NamedTempFile::new_in(dir).map_err(|e| StorageError::io(dir, e))?;
        temp_file
            .write_all(bytes)
            .map_err(|e| StorageError::io(temp_file.path(), e))?;
        self.request(|reply| ActorMsg::Put {
            expected_gen,
            digest: *blake3::hash(key.as_bytes()).as_bytes(),
            temp_file,
            size,
            reply,
        })
    }

    pub fn stats(&self) -> StorageResult<DiskCacheStats> {
        Ok(*self.index.stats())
    }

    pub fn clear(&self) -> StorageResult<()> {
        self.request(|reply| ActorMsg::Clear { reply })
    }

    pub fn set_max_bytes(&self, max_bytes: u64) -> StorageResult<()> {
        self.request(|reply| ActorMsg::SetMaxBytes { max_bytes, reply })
    }

    pub fn flush(&self) -> StorageResult<()> {
        self.request(|reply| ActorMsg::Flush { reply })
    }
}

struct Actor {
    db: Connection,
    blobs: PathBuf,
    index: Index,
    touches: HashMap<Digest, i64>,
    _lock: fs::File,
}

impl Actor {
    fn run(&mut self, rx: &Receiver<ActorMsg>) {
        const INTERVAL: Duration = Duration::from_millis(200);
        let mut deadline = Instant::now() + INTERVAL;
        loop {
            if Instant::now() >= deadline || self.touches.len() >= 32 {
                self.flush_best_effort();
                deadline = Instant::now() + INTERVAL;
            }
            let msg = match rx.recv_timeout(deadline.saturating_duration_since(Instant::now())) {
                Ok(msg) => msg,
                Err(RecvTimeoutError::Timeout) => continue,
                Err(RecvTimeoutError::Disconnected) => ActorMsg::Shutdown,
            };
            match msg {
                ActorMsg::Touch { digest, accessed } => {
                    let last = self.touches.entry(digest).or_insert(accessed);
                    *last = (*last).max(accessed);
                }
                ActorMsg::RemoveMissing {
                    digest,
                    expected_accessed,
                } => {
                    if let Err(error) = self.remove_missing(digest, expected_accessed) {
                        eprintln!("Removing missing cached image: {error}");
                    }
                }
                ActorMsg::Put {
                    expected_gen,
                    digest,
                    temp_file,
                    size,
                    reply,
                } => {
                    self.flush_best_effort();
                    let _ = reply.send(self.put(expected_gen, digest, temp_file, size));
                }
                ActorMsg::Clear { reply } => {
                    self.flush_best_effort();
                    let _ = reply.send(self.clear());
                }
                ActorMsg::SetMaxBytes { max_bytes, reply } => {
                    self.flush_best_effort();
                    let _ = reply.send(self.set_max_bytes(max_bytes));
                }
                ActorMsg::Flush { reply } => {
                    let _ = reply.send(self.flush());
                }
                ActorMsg::Shutdown => {
                    self.flush_best_effort();
                    break;
                }
            }
        }
    }

    fn flush_best_effort(&mut self) {
        if let Err(error) = self.flush() {
            eprintln!("Updating image cache LRU: {error}");
            // A persistent SQLite error must not grow the hint buffer indefinitely.
            self.touches.clear();
        }
    }

    fn flush(&mut self) -> StorageResult<()> {
        if self.touches.is_empty() {
            return Ok(());
        }
        let tx = self
            .db
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        {
            let mut update = tx.prepare_cached(
                "UPDATE images SET last_accessed_unix=?1 WHERE digest=?2 AND last_accessed_unix < ?1",
            )?;
            for (digest, accessed) in &self.touches {
                update.execute(params![accessed, digest])?;
            }
        }
        tx.commit()?;
        self.touches.clear();
        Ok(())
    }

    fn path(&self, digest: Digest) -> PathBuf {
        self.blobs
            .join(blake3::Hash::from(digest).to_hex().as_str())
    }

    fn remove_missing(&mut self, digest: Digest, expected: i64) -> StorageResult<()> {
        let Some(meta) = self.index.entries.pin().get(&digest).copied() else {
            return Ok(());
        };
        if meta.last_accessed != expected {
            return Ok(());
        }
        // A replacement may have been published since the reader saw a miss.
        let path = self.path(digest);
        match fs::symlink_metadata(&path) {
            Ok(file) if file.is_file() && file.len() == meta.size => return Ok(()),
            Ok(_) => {}
            Err(error) if error.kind() == ErrorKind::NotFound => {}
            Err(error) => return Err(StorageError::io(&path, error)),
        }
        // Reconcile even if the corresponding touch hint was dropped under load.
        self.touches.insert(digest, expected);
        self.flush()?;
        if self.db.execute(
            "DELETE FROM images WHERE digest=? AND last_accessed_unix=?",
            params![digest, expected],
        )? == 1
        {
            self.index.remove(&digest);
            remove_blob(&path);
        }
        Ok(())
    }

    fn put(
        &mut self,
        expected_gen: Option<u64>,
        digest: Digest,
        temp_file: NamedTempFile,
        size: u64,
    ) -> StorageResult<bool> {
        let limit = self.index.max_bytes.load(Ordering::Relaxed);
        if size > limit
            || expected_gen.is_some_and(|g| g != self.index.generation.load(Ordering::Relaxed))
        {
            return Ok(false);
        }
        let old = self.index.entries.pin().get(&digest).copied();
        let total = self.index.stats().total_bytes - old.map_or(0, |meta| meta.size) + size;
        let tx = self
            .db
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        let meta = EntryMeta {
            size,
            last_accessed: next_access(&tx)?,
        };
        upsert(&tx, &digest, meta)?;
        let evicted = trim(&tx, total, limit)?;
        tx.commit()?;

        // Neither the old blob nor the victims have been touched yet. Compensate
        // the committed transaction from the still-live index if rename fails.
        let path = self.path(digest);
        if let Err(error) = temp_file.persist(&path) {
            if let Err(rollback) = self.restore(digest, old, evicted) {
                eprintln!("Restoring image cache after failed rename: {rollback}");
                self.reconcile()?;
            }
            return Err(StorageError::io(&path, error.error));
        }
        self.evict(evicted);
        self.index.insert(digest, meta);
        Ok(true)
    }

    fn restore(
        &mut self,
        digest: Digest,
        old: Option<EntryMeta>,
        evicted: Vec<Digest>,
    ) -> StorageResult<()> {
        let tx = self
            .db
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        if let Some(previous) = old {
            upsert(&tx, &digest, previous)?;
        } else {
            tx.execute("DELETE FROM images WHERE digest=?", [digest])?;
        }
        for victim in evicted {
            if let Some(meta) = self.index.entries.pin().get(&victim).copied() {
                upsert(&tx, &victim, meta)?;
            }
        }
        tx.commit()?;
        Ok(())
    }

    fn evict(&self, victims: Vec<Digest>) {
        for digest in &victims {
            self.index.remove(digest);
        }
        for digest in victims {
            remove_blob(&self.path(digest));
        }
    }

    fn set_max_bytes(&mut self, max_bytes: u64) -> StorageResult<()> {
        let tx = self
            .db
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        let total = self.index.stats().total_bytes;
        let evicted = trim(&tx, total, max_bytes)?;
        tx.commit()?;
        self.index.max_bytes.store(max_bytes, Ordering::Release);
        self.evict(evicted);
        Ok(())
    }

    fn clear(&mut self) -> StorageResult<()> {
        self.db.execute("DELETE FROM images", [])?;
        self.index.clear();
        self.index.generation.fetch_add(1, Ordering::Release);
        self.sweep()
    }

    fn reconcile(&mut self) -> StorageResult<()> {
        let tx = self
            .db
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        let mut stale = Vec::new();
        let mut valid_entries = HashMap::new();
        let mut total = 0;
        {
            let mut stmt =
                tx.prepare("SELECT rowid, digest, size, last_accessed_unix FROM images")?;
            let mut rows = stmt.query([])?;
            while let Some(row) = rows.next()? {
                let id: i64 = row.get(0)?;
                let (Ok(bytes), Ok(size), Ok(last_accessed)) =
                    (row.get::<_, Digest>(1), unsigned(row, 2), row.get(3))
                else {
                    stale.push(id);
                    continue;
                };
                let digest = blake3::Hash::from(bytes);
                let valid = match fs::symlink_metadata(self.blobs.join(digest.to_hex().as_str())) {
                    Ok(meta) => meta.is_file() && meta.len() == size,
                    Err(e) if e.kind() == ErrorKind::NotFound => false,
                    Err(e) => {
                        eprintln!("Checking cached blob {digest}: {e}");
                        true
                    }
                };
                if valid && size > 0 {
                    total += size;
                    valid_entries.insert(
                        bytes,
                        EntryMeta {
                            size,
                            last_accessed,
                        },
                    );
                } else {
                    stale.push(id);
                }
            }
        }
        for id in stale {
            tx.execute("DELETE FROM images WHERE rowid = ?", [id])?;
        }
        for digest in trim(&tx, total, self.index.max_bytes.load(Ordering::Relaxed))? {
            valid_entries.remove(&digest);
        }
        tx.commit()?;
        self.index.clear();
        for (digest, meta) in valid_entries {
            self.index.insert(digest, meta);
        }
        self.sweep()
    }
    fn sweep(&self) -> StorageResult<()> {
        for entry in fs::read_dir(&self.blobs).map_err(|e| StorageError::io(&self.blobs, e))? {
            let entry = match entry {
                Ok(entry) => entry,
                Err(e) => {
                    eprintln!("Listing cached blobs: {e}");
                    continue;
                }
            };
            match entry.file_type() {
                Ok(kind) if kind.is_dir() => continue,
                Err(e) => {
                    eprintln!("Checking cached blob: {e}");
                    continue;
                }
                _ => {}
            }
            if !entry
                .file_name()
                .to_str()
                .and_then(|name| blake3::Hash::from_hex(name).ok())
                .is_some_and(|digest| self.index.entries.pin().contains_key(digest.as_bytes()))
            {
                remove_blob(&entry.path());
            }
        }
        Ok(())
    }
}

fn upsert(db: &Connection, digest: &Digest, meta: EntryMeta) -> StorageResult<()> {
    db.execute(
        "INSERT INTO images(digest, size, last_accessed_unix) VALUES (?1, ?2, ?3)
         ON CONFLICT(digest) DO UPDATE SET size = excluded.size,
             last_accessed_unix = excluded.last_accessed_unix",
        params![
            digest,
            i64::try_from(meta.size).unwrap_or(i64::MAX),
            meta.last_accessed
        ],
    )?;
    Ok(())
}

fn trim(db: &Connection, mut total: u64, limit: u64) -> StorageResult<Vec<Digest>> {
    let mut evicted = Vec::new();
    while total > limit {
        let (digest, size): (Digest, u64) = db.query_row(
            "DELETE FROM images WHERE rowid = (
                 SELECT rowid FROM images ORDER BY last_accessed_unix LIMIT 1
             ) RETURNING digest, size",
            [],
            |row| Ok((row.get(0)?, unsigned(row, 1)?)),
        )?;
        evicted.push(digest);
        total = total.saturating_sub(size);
    }
    Ok(evicted)
}
fn remove_blob(path: &Path) {
    if let Err(error) = fs::remove_file(path)
        && error.kind() != ErrorKind::NotFound
    {
        eprintln!("Removing cached blob {}: {error}", path.display());
    }
}

// Unix microseconds with deterministic ordering even on coarse Windows clocks.
fn next_access(db: &Connection) -> rusqlite::Result<i64> {
    let now = unix_micros();
    let last: i64 = db.query_row(
        "SELECT COALESCE(MAX(last_accessed_unix), 0) FROM images",
        [],
        |row| row.get(0),
    )?;
    Ok(last.saturating_add(1).max(now))
}

fn unix_micros() -> i64 {
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_micros();
    i64::try_from(now).unwrap_or(i64::MAX)
}

fn unsigned(row: &rusqlite::Row<'_>, column: usize) -> rusqlite::Result<u64> {
    let value: i64 = row.get(column)?;
    u64::try_from(value).map_err(|_| rusqlite::Error::IntegralValueOutOfRange(column, value))
}

#[cfg(test)]
mod tests {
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
        assert!(matches!(DiskCache::open(dir.path(), 10),
            Err(StorageError::Io { source, .. }) if source.kind() == ErrorKind::WouldBlock));
        drop(first);
        DiskCache::open(dir.path(), 10)?;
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
}
