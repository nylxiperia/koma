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

use crate::{ProcessLock, StorageError, StorageResult};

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
    staging: PathBuf,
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
        let lock = ProcessLock::acquire(
            &dir.join("cache.lock"),
            "image cache is already in use by another instance",
        )?;
        // Only startup under the exclusive lock can know that no put is staging bytes.
        let staging = dir.join("staging");
        reset_staging(&staging).map_err(|e| StorageError::io(&staging, e))?;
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
            staging,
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
        let mut temp_file =
            NamedTempFile::new_in(&self.staging).map_err(|e| StorageError::io(&self.staging, e))?;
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
    _lock: ProcessLock,
}

fn reset_staging(dir: &Path) -> std::io::Result<()> {
    fs::create_dir_all(dir)?;
    if !dir.symlink_metadata()?.is_dir() {
        return Err(std::io::Error::other("invalid cache staging directory"));
    }
    for entry in fs::read_dir(dir)? {
        let entry = entry?;
        if entry.file_type()?.is_dir() {
            fs::remove_dir(entry.path())?;
        } else {
            fs::remove_file(entry.path())?;
        }
    }
    Ok(())
}

impl Actor {
    fn run(&mut self, rx: &Receiver<ActorMsg>) {
        const INTERVAL: Duration = Duration::from_millis(200);
        let mut deadline = Instant::now();
        loop {
            let msg = if self.touches.is_empty() {
                let message = rx.recv().unwrap_or(ActorMsg::Shutdown);
                deadline = Instant::now() + INTERVAL;
                message
            } else {
                let remaining = deadline.saturating_duration_since(Instant::now());
                if remaining.is_zero() || self.touches.len() >= 32 {
                    self.flush_best_effort();
                    continue;
                }
                match rx.recv_timeout(remaining) {
                    Ok(msg) => msg,
                    Err(RecvTimeoutError::Timeout) => continue,
                    Err(RecvTimeoutError::Disconnected) => ActorMsg::Shutdown,
                }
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
        apply_touches(&tx, &self.touches)?;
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
        apply_touches(&tx, &self.touches)?;
        let meta = EntryMeta {
            size,
            last_accessed: next_access(&tx)?,
        };
        upsert(&tx, &digest, meta)?;
        let evicted = trim(&tx, total, limit)?;
        tx.commit()?;

        self.touches.clear();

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
        for entry in fs::read_dir(&self.blobs).map_err(|e| StorageError::io(&self.blobs, e))? {
            let entry = entry.map_err(|e| StorageError::io(&self.blobs, e))?;
            remove_orphan(&entry);
        }
        Ok(())
    }

    fn reconcile(&mut self) -> StorageResult<()> {
        // DirEntry::metadata does not follow symlinks and uses the directory
        // enumeration data on Windows. Never probe a path supplied by the DB.
        let mut blobs = HashMap::new();
        for entry in fs::read_dir(&self.blobs).map_err(|e| StorageError::io(&self.blobs, e))? {
            let entry = entry.map_err(|e| StorageError::io(&self.blobs, e))?;
            let name = entry.file_name();
            if let Some(name) = name.to_str()
                && let Ok(hash) = blake3::Hash::from_hex(name)
                && hash.to_hex().as_str() == name
            {
                let meta = match entry.metadata() {
                    Ok(meta) => meta,
                    Err(e) if e.kind() == ErrorKind::NotFound => continue,
                    Err(e) => return Err(StorageError::io(&entry.path(), e)),
                };
                if meta.is_file() {
                    blobs.insert(*hash.as_bytes(), meta.len());
                    continue;
                }
            }
            remove_orphan(&entry);
        }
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
                if size > 0 && blobs.get(&bytes) == Some(&size) {
                    blobs.remove(&bytes);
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
        {
            let mut delete = tx.prepare_cached("DELETE FROM images WHERE rowid = ?")?;
            for id in stale {
                delete.execute([id])?;
            }
        }
        let evicted = trim(&tx, total, self.index.max_bytes.load(Ordering::Relaxed))?;
        tx.commit()?;
        for digest in &evicted {
            valid_entries.remove(digest);
        }
        {
            let entries = self.index.entries.pin();
            entries.clear();
            let mut stats = DiskCacheStats::default();
            for (digest, meta) in valid_entries {
                entries.insert(digest, meta);
                stats.entry_count += 1;
                stats.total_bytes += meta.size;
            }
            *self.index.stats() = stats;
        }
        for digest in blobs.into_keys().chain(evicted) {
            remove_blob(&self.path(digest));
        }
        Ok(())
    }
}

fn remove_orphan(entry: &fs::DirEntry) {
    let path = entry.path();
    if entry.file_type().is_ok_and(|kind| kind.is_dir()) {
        // The cache never creates nested directories. Don't recurse into unknown data.
        if let Err(error) = fs::remove_dir(&path) {
            eprintln!("Removing cached directory {}: {error}", path.display());
        }
    } else {
        remove_blob(&path);
    }
}

fn apply_touches(db: &Connection, touches: &HashMap<Digest, i64>) -> StorageResult<()> {
    if !touches.is_empty() {
        let mut update = db.prepare_cached(
            "UPDATE images SET last_accessed_unix=?1 WHERE digest=?2 AND last_accessed_unix < ?1",
        )?;
        for (digest, accessed) in touches {
            update.execute(params![accessed, digest])?;
        }
    }
    Ok(())
}

fn upsert(db: &Connection, digest: &Digest, meta: EntryMeta) -> StorageResult<()> {
    db.prepare_cached(
        "INSERT INTO images(digest, size, last_accessed_unix) VALUES (?1, ?2, ?3)
         ON CONFLICT(digest) DO UPDATE SET size = excluded.size,
             last_accessed_unix = excluded.last_accessed_unix",
    )?
    .execute(params![
        digest,
        i64::try_from(meta.size).unwrap_or(i64::MAX),
        meta.last_accessed
    ])?;
    Ok(())
}

fn trim(db: &Connection, mut total: u64, limit: u64) -> StorageResult<Vec<Digest>> {
    let mut evicted = Vec::new();
    if total <= limit {
        return Ok(evicted);
    }
    let mut delete = db.prepare_cached(
        "DELETE FROM images WHERE rowid = (
             SELECT rowid FROM images ORDER BY last_accessed_unix LIMIT 1
         ) RETURNING digest, size",
    )?;
    while total > limit {
        let (digest, size): (Digest, u64) =
            delete.query_row([], |row| Ok((row.get(0)?, unsigned(row, 1)?)))?;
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
    let last: i64 = db
        .prepare_cached("SELECT COALESCE(MAX(last_accessed_unix), 0) FROM images")?
        .query_row([], |row| row.get(0))?;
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
mod tests;
