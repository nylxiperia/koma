//! SQLite library and content-addressed gallery.

use std::{
    fs, io,
    path::{Path, PathBuf},
    sync::{Arc, Mutex, MutexGuard},
    thread,
    time::{Duration, Instant},
};

use koma_core::{
    ChapterId, ComicId, ComicSummary, FavoriteComic, FavoriteImage, FavoriteImageId,
    ReadingProgress, SourceId,
};
use rusqlite::{
    Connection, OptionalExtension, Row, ToSql, Transaction, TransactionBehavior, params,
    types::{Assign, FromSql, FromSqlError, FromSqlResult, ValueRef},
};

pub(crate) use crate::fs_util::image_extension;
use crate::fs_util::{IMAGE_EXTENSIONS, WriteMode, file_matches_hash, image_stem, write_atomic};
use crate::{StorageError, StorageResult, content_hash_hex};

/// Shared with source managers and every clone of this database handle.
/// Writers publish under the connection lock, and only after commit.
pub type SourceEpochs = papaya::HashMap<SourceId, i64>;

#[derive(Debug, Clone)]
pub struct LibraryDb {
    connection: Arc<Mutex<Connection>>,
    source_epochs: Arc<SourceEpochs>,
    favorite_images_dir: PathBuf,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct FavoriteImageMeta {
    pub source_comic_id: Option<ComicId>,
    pub source_comic_title: Option<String>,
    pub source_chapter_id: Option<ChapterId>,
    pub source_page_index: Option<usize>,
    pub width: u32,
    pub height: u32,
    pub added_at_unix: i64,
}

mod sources;

// Keep the positional projection in sync across SELECT and RETURNING.
macro_rules! image_columns {
    () => {
        "id, local_file_path, source_id, comic_raw_id, comic_title, chapter_id,
         page_index, width, height, added_at_unix"
    };
}

fn migrate(connection: &mut Connection) -> StorageResult<()> {
    let tx = LibraryDb::write_transaction(connection)?;
    let version: i64 = tx.query_row("PRAGMA user_version", [], |row| row.get(0))?;
    match version {
        0 => tx.execute_batch(
            "CREATE TABLE favorite_comics (
                source_id TEXT NOT NULL,
                raw_id TEXT NOT NULL,
                title TEXT NOT NULL,
                subtitle TEXT,
                cover_json TEXT,
                tags_json TEXT NOT NULL,
                group_name TEXT,
                added_at_unix INTEGER NOT NULL,
                PRIMARY KEY (source_id, raw_id)
            );
            CREATE TABLE reading_progress (
                source_id TEXT NOT NULL,
                raw_id TEXT NOT NULL,
                chapter_id TEXT NOT NULL,
                page_index INTEGER NOT NULL,
                scroll_fraction REAL NOT NULL,
                updated_at_unix INTEGER NOT NULL,
                PRIMARY KEY (source_id, raw_id)
            );
            CREATE TABLE favorite_images (
                id TEXT PRIMARY KEY,
                local_file_path TEXT NOT NULL,
                source_id TEXT,
                comic_raw_id TEXT,
                comic_title TEXT,
                chapter_id TEXT,
                page_index INTEGER,
                width INTEGER NOT NULL,
                height INTEGER NOT NULL,
                added_at_unix INTEGER NOT NULL
            );
            CREATE INDEX idx_favorite_comics_added ON favorite_comics(added_at_unix DESC);
            CREATE INDEX idx_reading_progress_updated ON reading_progress(updated_at_unix DESC);
            CREATE INDEX idx_favorite_images_added ON favorite_images(added_at_unix DESC);
            CREATE INDEX idx_favorite_images_source
                ON favorite_images(source_id, comic_raw_id, chapter_id, page_index);
            PRAGMA user_version = 1;",
        )?,
        1..=6 => {}
        _ => return Err(StorageError::UnsupportedSchema(version)),
    }
    if version < 2 {
        tx.execute_batch(sources::SCHEMA_V2)?;
    }
    if version < 3 {
        tx.execute_batch(sources::SCHEMA_V3)?;
    }
    if version < 4 {
        tx.execute_batch(sources::SCHEMA_V4)?;
    }
    if version < 5 {
        tx.execute_batch(sources::SCHEMA_V5)?;
    }
    if version < 6 {
        tx.execute_batch(sources::SCHEMA_V6)?;
    }
    tx.commit()?;
    Ok(())
}

impl LibraryDb {
    pub fn open(
        db_path: impl AsRef<Path>,
        favorite_images_dir: impl AsRef<Path>,
    ) -> StorageResult<Self> {
        let db_path = db_path.as_ref();
        let dir = favorite_images_dir.as_ref();
        if let Some(parent) = db_path.parent() {
            fs::create_dir_all(parent).map_err(|err| StorageError::io(parent, err))?;
        }
        fs::create_dir_all(dir).map_err(|err| StorageError::io(dir, err))?;
        let favorite_images_dir =
            fs::canonicalize(dir).map_err(|err| StorageError::io(dir, err))?;

        let mut connection = Connection::open(db_path)?;
        connection.execute_batch("PRAGMA busy_timeout = 5000; PRAGMA foreign_keys = ON;")?;
        let current_version: i64 =
            connection.query_row("PRAGMA user_version", [], |row| row.get(0))?;
        if current_version > 6 {
            return Err(StorageError::UnsupportedSchema(current_version));
        }

        // Concurrent fresh opens can race on transitioning into WAL mode despite busy_timeout.
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            match connection
                .execute_batch("PRAGMA journal_mode = WAL; PRAGMA synchronous = NORMAL;")
            {
                Ok(()) => break,
                Err(rusqlite::Error::SqliteFailure(err, _))
                    if matches!(
                        err.code,
                        rusqlite::ErrorCode::DatabaseBusy | rusqlite::ErrorCode::DatabaseLocked
                    ) && Instant::now() < deadline =>
                {
                    thread::sleep(Duration::from_millis(10));
                }
                Err(err) => return Err(err.into()),
            }
        }
        migrate(&mut connection)?;
        let source_epochs = Arc::new(SourceEpochs::new());
        {
            let mut query =
                connection.prepare_cached("SELECT source_key, generation FROM source_epochs")?;
            let mut rows = query.query([])?;
            let epochs = source_epochs.pin();
            while let Some(row) = rows.next()? {
                epochs.insert(SourceId(row.get(0)?), row.get(1)?);
            }
        }
        Ok(Self {
            connection: Arc::new(Mutex::new(connection)),
            source_epochs,
            favorite_images_dir,
        })
    }

    pub fn source_epochs(&self) -> Arc<SourceEpochs> {
        self.source_epochs.clone()
    }

    fn publish_epoch(&self, source: &str, epoch: i64) {
        self.source_epochs
            .pin()
            .insert(SourceId(source.into()), epoch);
    }

    fn connection(&self) -> StorageResult<MutexGuard<'_, Connection>> {
        self.connection
            .lock()
            .map_err(|_| StorageError::DatabaseLockPoisoned)
    }

    fn write_transaction(db: &mut Connection) -> rusqlite::Result<Transaction<'_>> {
        db.transaction_with_behavior(TransactionBehavior::Immediate)
    }

    pub fn add_favorite_comic(&self, comic: &FavoriteComic) -> StorageResult<()> {
        let summary = &comic.summary;
        let cover = summary
            .cover
            .as_ref()
            .map(serde_json::to_string)
            .transpose()?;
        let tags = serde_json::to_string(&summary.tags)?;
        self.connection()?.execute(
            "INSERT INTO favorite_comics
                (source_id, raw_id, title, subtitle, cover_json, tags_json, group_name, added_at_unix)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)
             ON CONFLICT(source_id, raw_id) DO UPDATE SET
                title = excluded.title, subtitle = excluded.subtitle,
                cover_json = excluded.cover_json, tags_json = excluded.tags_json,
                group_name = excluded.group_name, added_at_unix = excluded.added_at_unix",
            params![
                summary.id.source_id.0, summary.id.raw_id, summary.title, summary.subtitle,
                cover, tags, comic.group_name, comic.added_at_unix,
            ],
        )?;
        Ok(())
    }

    pub fn remove_favorite_comic(&self, comic_id: &ComicId) -> StorageResult<bool> {
        Ok(self.connection()?.execute(
            "DELETE FROM favorite_comics WHERE source_id = ?1 AND raw_id = ?2",
            [&comic_id.source_id.0, &comic_id.raw_id],
        )? != 0)
    }

    pub fn is_favorite_comic(&self, comic_id: &ComicId) -> StorageResult<bool> {
        Ok(self
            .connection()?
            .prepare_cached(
                "SELECT EXISTS(SELECT 1 FROM favorite_comics WHERE source_id = ?1 AND raw_id = ?2)",
            )?
            .query_row([&comic_id.source_id.0, &comic_id.raw_id], |row| row.get(0))?)
    }

    pub fn list_favorite_comics(&self) -> StorageResult<Vec<FavoriteComic>> {
        let connection = self.connection()?;
        let mut statement = connection.prepare_cached(
            "SELECT source_id, raw_id, title, subtitle, cover_json, tags_json, group_name, added_at_unix
             FROM favorite_comics ORDER BY added_at_unix DESC, title ASC",
        )?;
        statement
            .query_and_then([], |row| {
                Ok(FavoriteComic {
                    summary: favorite_summary_from_row(row)?,
                    group_name: row.get(6)?,
                    added_at_unix: row.get(7)?,
                })
            })?
            .collect()
    }

    pub fn list_source_favorite_comics(
        &self,
        source: &SourceId,
    ) -> StorageResult<Vec<ComicSummary>> {
        let connection = self.connection()?;
        let mut statement = connection.prepare_cached(
            "SELECT source_id, raw_id, title, subtitle, cover_json, tags_json
             FROM favorite_comics WHERE source_id = ?1 ORDER BY added_at_unix DESC, rowid DESC",
        )?;
        statement
            .query_and_then([&source.0], favorite_summary_from_row)?
            .collect()
    }

    pub fn list_favorite_comic_ids(&self) -> StorageResult<Vec<ComicId>> {
        let connection = self.connection()?;
        let mut statement =
            connection.prepare_cached("SELECT source_id, raw_id FROM favorite_comics")?;
        Ok(statement
            .query_map([], comic_id_from_row)?
            .collect::<rusqlite::Result<_>>()?)
    }

    pub fn upsert_reading_progress(&self, progress: &ReadingProgress) -> StorageResult<()> {
        let fraction = if progress.scroll_fraction.is_finite() {
            progress.scroll_fraction.clamp(0.0, 1.0)
        } else {
            0.0
        };
        self.connection()?.execute(
            "INSERT INTO reading_progress
                (source_id, raw_id, chapter_id, page_index, scroll_fraction, updated_at_unix, comic_title, chapter_title, cover_json, total_pages)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10)
             ON CONFLICT(source_id, raw_id) DO UPDATE SET
                chapter_id = excluded.chapter_id, page_index = excluded.page_index,
                scroll_fraction = excluded.scroll_fraction, updated_at_unix = excluded.updated_at_unix,
                comic_title = COALESCE(excluded.comic_title, comic_title),
                chapter_title = CASE WHEN reading_progress.chapter_id = excluded.chapter_id
                    THEN COALESCE(excluded.chapter_title, reading_progress.chapter_title)
                    ELSE excluded.chapter_title END,
                cover_json = COALESCE(excluded.cover_json, cover_json),
                total_pages = CASE WHEN reading_progress.chapter_id = excluded.chapter_id
                    THEN COALESCE(excluded.total_pages, reading_progress.total_pages)
                    ELSE excluded.total_pages END",
            params![
                progress.comic_id.source_id.0, progress.comic_id.raw_id, progress.chapter_id.0,
                PageIndex(progress.page_index), fraction, progress.updated_at_unix,
                progress.comic_title, progress.chapter_title,
                progress.cover.as_ref().map(serde_json::to_string).transpose()?,
                progress.total_pages.map(PageIndex),
            ],
        )?;
        Ok(())
    }

    pub fn get_reading_progress(
        &self,
        comic_id: &ComicId,
    ) -> StorageResult<Option<ReadingProgress>> {
        Ok(self
            .connection()?
            .prepare_cached(
                "SELECT source_id, raw_id, chapter_id, page_index, scroll_fraction, updated_at_unix,
                        comic_title, chapter_title, cover_json, total_pages
                 FROM reading_progress WHERE source_id = ?1 AND raw_id = ?2",
            )?
            .query_row(
                [&comic_id.source_id.0, &comic_id.raw_id],
                progress_from_row,
            )
            .optional()?)
    }

    pub fn list_all_reading_progress(&self) -> StorageResult<Vec<ReadingProgress>> {
        let connection = self.connection()?;
        let mut statement = connection.prepare_cached(
            "SELECT source_id, raw_id, chapter_id, page_index, scroll_fraction, updated_at_unix, comic_title, chapter_title, cover_json, total_pages
             FROM reading_progress ORDER BY updated_at_unix DESC",
        )?;
        Ok(statement
            .query_map([], progress_from_row)?
            .collect::<rusqlite::Result<_>>()?)
    }

    pub fn delete_reading_progress(&self, comic_id: &ComicId) -> StorageResult<()> {
        self.connection()?.execute(
            "DELETE FROM reading_progress WHERE source_id = ?1 AND raw_id = ?2",
            [&comic_id.source_id.0, &comic_id.raw_id],
        )?;
        Ok(())
    }

    pub fn clear_all_reading_progress(&self) -> StorageResult<()> {
        self.connection()?
            .execute("DELETE FROM reading_progress", [])?;
        Ok(())
    }

    /// The first save owns the metadata and extension, including on file repair.
    pub fn save_favorite_image(
        &self,
        bytes: &[u8],
        ext_hint: Option<&str>,
        meta: FavoriteImageMeta,
    ) -> StorageResult<FavoriteImage> {
        if bytes.is_empty() {
            return Err(StorageError::InvalidFavoriteImage("empty image".into()));
        }
        let id = FavoriteImageId(content_hash_hex(bytes));
        let mut connection = self.connection()?;
        // Reserve the writer before checking the digest, even across independent opens.
        let tx = Self::write_transaction(&mut connection)?;
        let existing = tx
            .prepare_cached(concat!(
                "SELECT ",
                image_columns!(),
                " FROM favorite_images WHERE id = ?1"
            ))?
            .query_row([&id.0], |row| self.image_from_row(row))
            .optional()?;

        let dir = &self.favorite_images_dir;
        if fs::canonicalize(dir).map_err(|err| StorageError::io(dir, err))? != *dir {
            return Err(StorageError::InvalidFavoriteImage(
                "gallery directory changed".into(),
            ));
        }
        if let Some(image) = existing {
            let path = Path::new(&image.local_file_path);
            if !self.is_gallery_path(path, &image) {
                return Err(StorageError::InvalidFavoriteImage(image.local_file_path));
            }
            match fs::symlink_metadata(path) {
                Ok(info) if info.is_file() => {
                    if !file_matches_hash(path, &id.0).map_err(|err| StorageError::io(path, err))? {
                        write_image(path, bytes)?;
                    }
                }
                Ok(_) => return Err(StorageError::InvalidFavoriteImage(image.local_file_path)),
                Err(err) if err.kind() == io::ErrorKind::NotFound => write_image(path, bytes)?,
                Err(err) => return Err(StorageError::io(path, err)),
            }
            tx.commit()?;
            return Ok(image);
        }

        let ext = image_extension(bytes, ext_hint);
        let stem = image_stem(
            meta.source_comic_title.as_deref(),
            meta.source_page_index,
            &id.0,
        );
        let mut file_name = format!("{stem}.{ext}");
        let mut reuse = false;
        if stem == id.0 || dir.join(&file_name).symlink_metadata().is_ok() {
            file_name = format!("{}.{ext}", id.0);
            let path = dir.join(&file_name);
            match path.symlink_metadata() {
                Ok(info) if info.is_file() && info.len() == bytes.len() as u64 => {
                    reuse =
                        file_matches_hash(&path, &id.0).map_err(|e| StorageError::io(&path, e))?;
                }
                Ok(_) => {}
                Err(e) if e.kind() == io::ErrorKind::NotFound => {}
                Err(e) => return Err(StorageError::io(&path, e)),
            }
        }
        let path = dir.join(&file_name);
        let (source_id, raw_id) = meta
            .source_comic_id
            .map(|comic| (comic.source_id.0, comic.raw_id))
            .unzip();
        let image = tx.query_row(
            concat!(
                "INSERT INTO favorite_images
                (id, local_file_path, source_id, comic_raw_id, comic_title, chapter_id,
                 page_index, width, height, added_at_unix)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10) RETURNING ",
                image_columns!()
            ),
            params![
                id.0,
                file_name,
                source_id,
                raw_id,
                meta.source_comic_title,
                meta.source_chapter_id.map(|chapter| chapter.0),
                meta.source_page_index.map(PageIndex),
                meta.width,
                meta.height,
                meta.added_at_unix,
            ],
            |row| self.image_from_row(row),
        )?;
        // A failed write rolls back the insert. Only publish the row after the rename.
        // Never overwrite an unrelated file imported into the gallery directory.
        if !reuse {
            write_atomic(&path, bytes, WriteMode::CreateSynced)
                .map_err(|e| StorageError::io(&path, e))?;
        }
        if let Err(err) = tx.commit() {
            if !reuse {
                let _ = self.remove_unreferenced_image(&mut connection, &image);
            }
            return Err(err.into());
        }
        Ok(image)
    }

    fn resolve_stored_path(&self, stored: &str) -> PathBuf {
        let raw = Path::new(stored);
        if raw.is_absolute() {
            raw.to_path_buf()
        } else {
            self.favorite_images_dir.join(raw)
        }
    }

    fn image_from_row(&self, row: &Row<'_>) -> rusqlite::Result<FavoriteImage> {
        let mut image = image_from_row(row)?;
        let resolved = self.resolve_stored_path(&image.local_file_path);
        image.local_file_path = resolved.to_string_lossy().into_owned();
        Ok(image)
    }

    fn is_gallery_path(&self, path: &Path, image: &FavoriteImage) -> bool {
        let id = &image.id;
        path.parent() == Some(self.favorite_images_dir.as_path())
            && id.0.len() == 64
            && id.0.bytes().all(|b| b.is_ascii_hexdigit())
            && path
                .file_stem()
                .and_then(|s| s.to_str())
                .is_some_and(|stem| {
                    stem == id.0
                        || stem
                            == image_stem(
                                image.source_comic_title.as_deref(),
                                image.source_page_index,
                                &id.0,
                            )
                })
            && path
                .extension()
                .and_then(|s| s.to_str())
                .is_some_and(|ext| ext == "img" || IMAGE_EXTENSIONS.contains(&ext))
    }

    /// Commit removal first. An unlink error leaves an orphan, never a row missing its file.
    pub fn remove_favorite_image(&self, id: &FavoriteImageId) -> StorageResult<bool> {
        let mut connection = self.connection()?;
        let tx = Self::write_transaction(&mut connection)?;
        let stored = tx
            .query_row(
                concat!(
                    "DELETE FROM favorite_images WHERE id = ?1 RETURNING ",
                    image_columns!()
                ),
                [&id.0],
                |row| self.image_from_row(row),
            )
            .optional()?;
        tx.commit()?;
        let Some(image) = stored else {
            return Ok(false);
        };
        if let Err(err) = self.remove_unreferenced_image(&mut connection, &image) {
            eprintln!(
                "Removing unreferenced favorite image {}: {err}",
                image.local_file_path
            );
        }
        Ok(true)
    }

    fn remove_unreferenced_image(
        &self,
        connection: &mut Connection,
        image: &FavoriteImage,
    ) -> StorageResult<()> {
        let path = Path::new(&image.local_file_path);
        if !self.is_gallery_path(path, image) {
            return Ok(());
        }
        // Another connection may have adopted this file since commit/rollback.
        // Reserve the writer while checking and unlinking, without changing any rows.
        let tx = Self::write_transaction(connection)?;
        let referenced: bool = tx.query_row(
            "SELECT EXISTS(SELECT 1 FROM favorite_images WHERE id = ?1)",
            [&image.id.0],
            |row| row.get(0),
        )?;
        if !referenced {
            match fs::canonicalize(path) {
                Ok(resolved) if resolved == path => remove_if_present(path)?,
                Ok(_) => {} // A symbolic link or a redirected parent.
                Err(err) if err.kind() == io::ErrorKind::NotFound => {}
                Err(err) => return Err(StorageError::io(path, err)),
            }
        }
        tx.commit()?;
        Ok(())
    }

    pub fn list_favorite_images(&self) -> StorageResult<Vec<FavoriteImage>> {
        let connection = self.connection()?;
        let mut statement = connection.prepare_cached(concat!(
            "SELECT ",
            image_columns!(),
            " FROM favorite_images ORDER BY added_at_unix DESC, id ASC"
        ))?;
        Ok(statement
            .query_map([], |row| self.image_from_row(row))?
            .collect::<rusqlite::Result<_>>()?)
    }

    pub fn find_favorite_image_by_source(
        &self,
        comic_id: &ComicId,
        chapter_id: &ChapterId,
        page_index: usize,
    ) -> StorageResult<Option<FavoriteImage>> {
        Ok(self
            .connection()?
            .prepare_cached(concat!(
                "SELECT ",
                image_columns!(),
                " FROM favorite_images
                 WHERE source_id = ?1 AND comic_raw_id = ?2 AND chapter_id = ?3 AND page_index = ?4
                 ORDER BY added_at_unix DESC, id ASC LIMIT 1"
            ))?
            .query_row(
                params![
                    comic_id.source_id.0,
                    comic_id.raw_id,
                    chapter_id.0,
                    PageIndex(page_index)
                ],
                |row| self.image_from_row(row),
            )
            .optional()?)
    }
}

// SQLite integers are signed, while the domain uses platform-sized page indexes.
struct PageIndex(usize);

impl ToSql for PageIndex {
    fn to_sql(&self, target: Assign<'_>) -> rusqlite::Result<()> {
        i64::try_from(self.0)
            .map_err(|err| rusqlite::Error::ToSqlConversionFailure(Box::new(err)))?
            .to_sql(target)
    }
}

impl FromSql for PageIndex {
    fn column_result(value: ValueRef<'_>) -> FromSqlResult<Self> {
        let index = value.as_i64()?;
        usize::try_from(index)
            .map(Self)
            .map_err(|_| FromSqlError::OutOfRange(index))
    }
}

fn favorite_summary_from_row(row: &Row<'_>) -> StorageResult<ComicSummary> {
    let cover: Option<String> = row.get(4)?;
    Ok(ComicSummary {
        id: comic_id_from_row(row)?,
        title: row.get(2)?,
        subtitle: row.get(3)?,
        cover: cover.as_deref().map(serde_json::from_str).transpose()?,
        tags: serde_json::from_str(&row.get::<_, String>(5)?)?,
    })
}

fn comic_id_from_row(row: &Row<'_>) -> rusqlite::Result<ComicId> {
    Ok(ComicId {
        source_id: SourceId(row.get(0)?),
        raw_id: row.get(1)?,
    })
}

fn progress_from_row(row: &Row<'_>) -> rusqlite::Result<ReadingProgress> {
    Ok(ReadingProgress {
        comic_id: comic_id_from_row(row)?,
        chapter_id: ChapterId(row.get(2)?),
        page_index: row.get::<_, PageIndex>(3)?.0,
        scroll_fraction: row.get(4)?,
        updated_at_unix: row.get(5)?,
        comic_title: row.get(6)?,
        chapter_title: row.get(7)?,
        cover: row.get::<_, Option<String>>(8)?.and_then(|json| {
            match serde_json::from_str(&json) {
                Ok(cover) => Some(cover),
                Err(error) => {
                    eprintln!("Ignoring invalid reading_progress.cover_json: {error}");
                    None
                }
            }
        }),
        total_pages: row.get::<_, Option<PageIndex>>(9)?.map(|index| index.0),
    })
}

fn image_from_row(row: &Row<'_>) -> rusqlite::Result<FavoriteImage> {
    let source: Option<String> = row.get(2)?;
    let raw: Option<String> = row.get(3)?;
    Ok(FavoriteImage {
        id: FavoriteImageId(row.get(0)?),
        local_file_path: row.get(1)?,
        source_comic_id: source.zip(raw).map(|(source, raw_id)| ComicId {
            source_id: SourceId(source),
            raw_id,
        }),
        source_comic_title: row.get(4)?,
        source_chapter_id: row.get::<_, Option<String>>(5)?.map(ChapterId),
        source_page_index: row.get::<_, Option<PageIndex>>(6)?.map(|index| index.0),
        width: row.get(7)?,
        height: row.get(8)?,
        added_at_unix: row.get(9)?,
    })
}

fn remove_if_present(path: &Path) -> StorageResult<()> {
    match fs::remove_file(path) {
        Ok(()) => Ok(()),
        Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(err) => Err(StorageError::io(path, err)),
    }
}

fn write_image(path: &Path, bytes: &[u8]) -> StorageResult<()> {
    write_atomic(path, bytes, WriteMode::ReplaceSynced).map_err(|e| StorageError::io(path, e))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn failed_commit_cleans_only_new_files_and_preserves_removed_favorites()
    -> Result<(), Box<dyn std::error::Error>> {
        let tmp = tempfile::tempdir()?;
        let paths = crate::AppPaths::under_root(tmp.path());
        let db = LibraryDb::open(paths.library_db(), paths.favorite_images_dir())?;
        // The statement succeeds, but the deferred foreign key fails at COMMIT.
        db.connection()?.execute_batch(
            "CREATE TABLE missing_parent(id INTEGER PRIMARY KEY);
             CREATE TABLE deferred_failure(id INTEGER REFERENCES missing_parent(id)
                 DEFERRABLE INITIALLY DEFERRED);
             CREATE TRIGGER fail_save AFTER INSERT ON favorite_images
                 BEGIN INSERT INTO deferred_failure VALUES(1); END;
             CREATE TRIGGER fail_remove AFTER DELETE ON favorite_images
                 BEGIN INSERT INTO deferred_failure VALUES(1); END;",
        )?;
        let bytes = b"favorite";
        let path = db
            .favorite_images_dir
            .join(format!("{}.png", content_hash_hex(bytes)));
        let save = || db.save_favorite_image(bytes, Some("png"), FavoriteImageMeta::default());
        assert!(matches!(save(), Err(StorageError::Database(_))));
        assert!(!path.try_exists()?);
        fs::write(&path, bytes)?;
        assert!(matches!(save(), Err(StorageError::Database(_))));
        assert_eq!(fs::read(&path)?, bytes);
        assert_eq!(db.list_favorite_images()?, []);

        db.connection()?.execute_batch("DROP TRIGGER fail_save")?;
        let image = save()?;
        assert_eq!(Path::new(&image.local_file_path), path);
        assert!(matches!(
            db.remove_favorite_image(&image.id),
            Err(StorageError::Database(_))
        ));
        assert_eq!(db.list_favorite_images()?, std::slice::from_ref(&image));
        assert_eq!(fs::read(&path)?, bytes);
        db.connection()?.execute_batch("DROP TRIGGER fail_remove")?;
        assert!(db.remove_favorite_image(&image.id)?);
        assert!(!path.try_exists()?);
        Ok(())
    }

    #[test]
    fn hash_fallback_reuses_only_matching_orphans_and_protects_adopted_files()
    -> Result<(), Box<dyn std::error::Error>> {
        let tmp = tempfile::tempdir()?;
        let paths = crate::AppPaths::under_root(tmp.path());
        let db = LibraryDb::open(paths.library_db(), paths.favorite_images_dir())?;
        let bytes = b"correct";
        let hash = content_hash_hex(bytes);
        let path = db.favorite_images_dir.join(format!("{hash}.png"));
        let title = db
            .favorite_images_dir
            .join(format!("Book-{}.png", &hash[..8]));
        fs::write(&title, b"unrelated")?;
        fs::write(&path, b"damaged")?;
        let save = || {
            db.save_favorite_image(
                bytes,
                Some("png"),
                FavoriteImageMeta {
                    source_comic_title: Some("Book".into()),
                    ..FavoriteImageMeta::default()
                },
            )
        };
        assert!(save().is_err());
        assert_eq!(db.list_favorite_images()?, []);
        assert_eq!(fs::read(&path)?, b"damaged");
        fs::write(&path, bytes)?;
        let adopted = save()?;
        assert_eq!(Path::new(&adopted.local_file_path), path);
        let other = LibraryDb::open(paths.library_db(), paths.favorite_images_dir())?;
        other.remove_unreferenced_image(&mut *other.connection()?, &adopted)?;
        assert_eq!(fs::read(&path)?, bytes);
        assert_eq!(fs::read(title)?, b"unrelated");
        Ok(())
    }

    #[test]
    fn connection_settings() -> Result<(), Box<dyn std::error::Error>> {
        let dir = tempfile::tempdir()?;
        let db = LibraryDb::open(dir.path().join("db"), dir.path().join("images"))?;
        let connection = db.connection()?;
        for (pragma, expected) in [
            ("PRAGMA synchronous", 1),
            ("PRAGMA foreign_keys", 1),
            ("PRAGMA busy_timeout", 5000),
        ] {
            let actual: i64 = connection.query_row(pragma, [], |row| row.get(0))?;
            assert_eq!(actual, expected, "{pragma}");
        }
        Ok(())
    }

    #[test]
    fn only_known_extensions_or_signatures_determine_the_suffix() {
        for ext in IMAGE_EXTENSIONS {
            assert_eq!(image_extension(b"data", Some(&ext.to_uppercase())), *ext);
        }
        for (data, expected) in [
            (&b"\xff\xd8\xff"[..], "jpg"),
            (b"\x89PNG\r\n\x1a\n", "png"),
            (b"RIFF1234WEBP", "webp"),
            (b"\x00\x00\x00\x14ftypavif\x00\x00\x00\x00avif", "avif"),
            (b"\xff\x0a\x01\xc0", "jxl"),
            (b"\x00\x00\x00\x0cJXL \x0d\x0a\x87\x0a", "jxl"),
            (b"GIF87a", "gif"),
            (b"GIF89a", "gif"),
            (b"BM", "bmp"),
            (b"RIFF", "img"),
        ] {
            assert_eq!(image_extension(data, None), expected);
            for hint in ["../../evil", r"..\x.jpg", "jpg.exe", "exe", "png:stream"] {
                assert_eq!(image_extension(data, Some(hint)), expected);
            }
        }
    }
}
