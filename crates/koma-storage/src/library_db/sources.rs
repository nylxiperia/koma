use koma_core::{
    COOKIE_STORE_KEY, ChapterId, ComicId, CoreError, CoreResult, DownloadStatus, DownloadTask,
    InstalledSourceRecord, ReadingDirection, ReadingMode, SourceId, SourceStateStore,
};
use rusqlite::{Connection, OptionalExtension, params};
use serde_json::Value;
use std::collections::{HashMap, HashSet};

use super::{LibraryDb, PageIndex, comic_id_from_row};
use crate::{StorageError, StorageResult};

pub(super) const SCHEMA_V2: &str = "
    CREATE TABLE installed_sources (
        source_key TEXT PRIMARY KEY, name TEXT NOT NULL, version TEXT NOT NULL,
        script_file TEXT NOT NULL, source_url TEXT, enabled INTEGER NOT NULL DEFAULT 1,
        added_at_unix INTEGER NOT NULL
    );
    CREATE TABLE source_kv (
        source_key TEXT NOT NULL, data_key TEXT NOT NULL, value_json TEXT NOT NULL,
        PRIMARY KEY (source_key, data_key)
    );
    CREATE TABLE source_settings (
        source_key TEXT NOT NULL, setting_key TEXT NOT NULL, value_json TEXT NOT NULL,
        PRIMARY KEY (source_key, setting_key)
    );
    CREATE TABLE download_tasks (
        source_id TEXT NOT NULL, comic_raw_id TEXT NOT NULL, chapter_id TEXT NOT NULL,
        comic_title TEXT NOT NULL, chapter_title TEXT NOT NULL, total_pages INTEGER NOT NULL,
        completed_pages INTEGER NOT NULL, status TEXT NOT NULL, local_dir TEXT NOT NULL,
        error TEXT, updated_at_unix INTEGER NOT NULL,
        PRIMARY KEY (source_id, comic_raw_id, chapter_id)
    );
    PRAGMA user_version = 2;";

pub(super) const SCHEMA_V3: &str = "
    CREATE TABLE comic_reading_modes (
        source_id TEXT NOT NULL,
        raw_id TEXT NOT NULL,
        reading_mode TEXT NOT NULL,
        updated_at_unix INTEGER NOT NULL,
        PRIMARY KEY (source_id, raw_id)
    );
    PRAGMA user_version = 3;";

pub(super) const SCHEMA_V4: &str = "
    ALTER TABLE installed_sources ADD COLUMN sort_order INTEGER NOT NULL DEFAULT 0;
    WITH ranked AS (
        SELECT source_key, ROW_NUMBER() OVER (ORDER BY added_at_unix DESC, source_key) - 1 AS pos
        FROM installed_sources
    )
    UPDATE installed_sources SET sort_order = ranked.pos
    FROM ranked WHERE installed_sources.source_key = ranked.source_key;
    PRAGMA user_version = 4;";

// Keep the counter across uninstall so a reinstalled key never reuses old images.
// A legacy installation has no verified catalog, even if its script URL is known.
pub(super) const SCHEMA_V5: &str = "
    CREATE TABLE source_epochs (
        source_key TEXT PRIMARY KEY, generation INTEGER NOT NULL, catalog_url TEXT
    );
    PRAGMA user_version = 5;";

// Allow direction-only overrides to inherit the global mode. Rebuild
// the v3 table to remove the NOT NULL constraint on reading_mode.
pub(super) const SCHEMA_V6: &str = "
    ALTER TABLE reading_progress ADD COLUMN comic_title TEXT;
    ALTER TABLE reading_progress ADD COLUMN chapter_title TEXT;
    ALTER TABLE reading_progress ADD COLUMN cover_json TEXT;
    ALTER TABLE reading_progress ADD COLUMN total_pages INTEGER;
    ALTER TABLE comic_reading_modes RENAME TO modes_v5;
    CREATE TABLE comic_reading_modes (
        source_id TEXT NOT NULL, raw_id TEXT NOT NULL,
        reading_mode TEXT, updated_at_unix INTEGER NOT NULL,
        PRIMARY KEY (source_id, raw_id)
    );
    INSERT INTO comic_reading_modes SELECT source_id, raw_id, reading_mode, updated_at_unix FROM modes_v5;
    DROP TABLE modes_v5;
    ALTER TABLE comic_reading_modes ADD COLUMN reading_direction TEXT;
    PRAGMA user_version = 6;";

fn bump_generation(db: &Connection, source: &str) -> rusqlite::Result<i64> {
    db.query_row(
        "INSERT INTO source_epochs(source_key,generation) VALUES (?,1)
         ON CONFLICT(source_key) DO UPDATE SET generation=generation+1 RETURNING generation",
        [source],
        |row| row.get(0),
    )
}

fn reading_mode(row: &rusqlite::Row<'_>) -> rusqlite::Result<ReadingMode> {
    let code: String = row.get(2)?;
    ReadingMode::decode(&code).ok_or_else(|| {
        rusqlite::Error::FromSqlConversionFailure(
            2,
            rusqlite::types::Type::Text,
            format!("unknown reading mode: {code}").into(),
        )
    })
}

impl LibraryDb {
    pub fn upsert_comic_reading_mode(
        &self,
        comic_id: &ComicId,
        mode: ReadingMode,
        updated_at_unix: i64,
    ) -> StorageResult<()> {
        self.connection()?.execute(
            "INSERT INTO comic_reading_modes (source_id, raw_id, reading_mode, updated_at_unix)
             VALUES (?, ?, ?, ?)
             ON CONFLICT(source_id, raw_id) DO UPDATE SET
                reading_mode = excluded.reading_mode, updated_at_unix = excluded.updated_at_unix",
            params![
                comic_id.source_id.0,
                comic_id.raw_id,
                mode.as_str(),
                updated_at_unix
            ],
        )?;
        Ok(())
    }

    pub fn get_comic_reading_mode(&self, comic_id: &ComicId) -> StorageResult<Option<ReadingMode>> {
        Ok(self
            .connection()?
            .prepare_cached(
                "SELECT source_id, raw_id, reading_mode FROM comic_reading_modes
             WHERE reading_mode IS NOT NULL AND source_id=? AND raw_id=?",
            )?
            .query_row([&comic_id.source_id.0, &comic_id.raw_id], reading_mode)
            .optional()?)
    }

    pub fn list_all_comic_reading_modes(&self) -> StorageResult<HashMap<ComicId, ReadingMode>> {
        let db = self.connection()?;
        db.prepare_cached("SELECT source_id, raw_id, reading_mode FROM comic_reading_modes WHERE reading_mode IS NOT NULL")?
            .query_and_then([], |row| Ok((comic_id_from_row(row)?, reading_mode(row)?)))?
            .collect()
    }

    pub fn save_comic_reading_direction(
        &self,
        comic_id: &ComicId,
        direction: ReadingDirection,
        updated_at_unix: i64,
    ) -> StorageResult<()> {
        self.connection()?.execute(
            "INSERT INTO comic_reading_modes (source_id, raw_id, reading_direction, updated_at_unix)
             VALUES (?, ?, ?, ?)
             ON CONFLICT(source_id, raw_id) DO UPDATE SET
                reading_direction = excluded.reading_direction, updated_at_unix = excluded.updated_at_unix",
            params![comic_id.source_id.0, comic_id.raw_id, direction.as_str(), updated_at_unix],
        )?;
        Ok(())
    }

    pub fn list_all_comic_reading_directions(
        &self,
    ) -> StorageResult<HashMap<ComicId, ReadingDirection>> {
        let db = self.connection()?;
        db.prepare_cached("SELECT source_id, raw_id, reading_direction FROM comic_reading_modes WHERE reading_direction IS NOT NULL")?
            .query_and_then([], |row| {
                let code: String = row.get(2)?;
                let direction = ReadingDirection::decode(&code).ok_or_else(|| rusqlite::Error::FromSqlConversionFailure(
                    2, rusqlite::types::Type::Text, format!("unknown reading direction: {code}").into()
                ))?;
                Ok((comic_id_from_row(row)?, direction))
            })?.collect()
    }

    pub fn upsert_installed_source(&self, record: &InstalledSourceRecord) -> StorageResult<()> {
        Self::write_record(&*self.connection()?, record)
    }

    /// Make the installed version and all of its initialization writes visible together.
    pub fn commit_source_install(
        &self,
        record: &InstalledSourceRecord,
        catalog_url: Option<&str>,
        data: &HashMap<String, Option<Value>>,
        settings: &HashMap<String, Value>,
    ) -> StorageResult<()> {
        self.commit_source_install_checked(record, catalog_url, data, settings, None)
    }

    /// Recheck the update origin in the same transaction as publication.
    pub fn commit_source_install_checked(
        &self,
        record: &InstalledSourceRecord,
        catalog_url: Option<&str>,
        data: &HashMap<String, Option<Value>>,
        settings: &HashMap<String, Value>,
        expected: Option<(&InstalledSourceRecord, Option<&str>)>,
    ) -> StorageResult<()> {
        let mut db = self.connection()?;
        let tx = Self::write_transaction(&mut db)?;
        if let Some((old, attribution)) = expected
            && (old.id != record.id || !tx.prepare_cached("SELECT EXISTS(SELECT 1 FROM installed_sources LEFT JOIN source_epochs USING(source_key)
                 WHERE source_key=? AND source_url IS ? AND catalog_url IS ?
                 AND script_file=? AND version=? AND enabled=? AND sort_order=? AND added_at_unix=? AND name=?)")?.query_row(
                params![old.id.0, old.source_url, attribution, old.script_file, old.version,
                        old.enabled, old.sort_order, old.added_at_unix, old.name],
                |row| row.get::<_, bool>(0),
            )?)
        {
            return Err(StorageError::StaleSourceUpdate);
        }
        Self::write_record(&tx, record)?;
        let epoch = bump_generation(&tx, &record.id.0)?;
        tx.execute(
            "UPDATE source_epochs SET catalog_url=? WHERE source_key=?",
            params![catalog_url, record.id.0],
        )?;
        for (key, value) in data {
            write_data(&tx, &record.id.0, key, value.as_ref())?;
        }
        for (key, value) in settings {
            write_setting(&tx, &record.id.0, key, value)?;
        }
        tx.commit()?;
        self.publish_epoch(&record.id.0, epoch);
        Ok(())
    }

    fn write_record(db: &Connection, record: &InstalledSourceRecord) -> StorageResult<()> {
        db.execute(
            "INSERT INTO installed_sources
                (source_key,name,version,script_file,source_url,enabled,added_at_unix,sort_order)
             VALUES (?,?,?,?,?,?,?,?)
             ON CONFLICT(source_key) DO UPDATE SET name=excluded.name, version=excluded.version,
                script_file=excluded.script_file, source_url=excluded.source_url,
                enabled=excluded.enabled, added_at_unix=excluded.added_at_unix,
                sort_order=excluded.sort_order",
            params![
                record.id.0,
                record.name,
                record.version,
                record.script_file,
                record.source_url,
                record.enabled,
                record.added_at_unix,
                record.sort_order
            ],
        )?;
        Ok(())
    }

    pub fn set_installed_source_enabled(
        &self,
        source_key: &str,
        enabled: bool,
    ) -> StorageResult<bool> {
        Ok(self.connection()?.execute(
            "UPDATE installed_sources SET enabled=? WHERE source_key=?",
            params![enabled, source_key],
        )? != 0)
    }

    pub fn remove_installed_source(&self, source_key: &str) -> StorageResult<bool> {
        let mut db = self.connection()?;
        let tx = Self::write_transaction(&mut db)?;
        let removed = tx.execute(
            "DELETE FROM installed_sources WHERE source_key=?",
            [source_key],
        )?;
        tx.execute("DELETE FROM source_kv WHERE source_key=?", [source_key])?;
        let epoch = bump_generation(&tx, source_key)?;
        tx.execute(
            "UPDATE source_epochs SET catalog_url=NULL WHERE source_key=?",
            [source_key],
        )?;
        tx.commit()?;
        self.publish_epoch(source_key, epoch);
        Ok(removed != 0)
    }

    pub fn source_catalog(&self, source: &str) -> StorageResult<Option<String>> {
        Ok(self
            .connection()?
            .prepare_cached("SELECT catalog_url FROM source_epochs WHERE source_key=?")?
            .query_row([source], |row| row.get(0))
            .optional()?
            .flatten())
    }

    pub fn cache_generation(&self, source: &str) -> StorageResult<i64> {
        let db = self.connection()?;
        let epoch = db
            .prepare_cached("SELECT generation FROM source_epochs WHERE source_key=?")?
            .query_row([source], |row| row.get(0))
            .optional()?
            .unwrap_or_default();
        self.publish_epoch(source, epoch);
        Ok(epoch)
    }

    pub fn bump_cache_generation(&self, source: &str) -> StorageResult<()> {
        let db = self.connection()?;
        let epoch = bump_generation(&db, source)?;
        self.publish_epoch(source, epoch);
        Ok(())
    }

    /// Migrate only the value we actually read. Never recreate a key deleted
    /// during logout or overwrite credentials from a concurrent login.
    pub fn migrate_source_data(
        &self,
        source: &str,
        key: &str,
        original: &Value,
        protected: &Value,
    ) -> CoreResult<()> {
        self.connection().and_then(|db| {
            db.execute(
                "UPDATE source_kv SET value_json=? WHERE source_key=? AND data_key=? AND value_json=?",
                params![serde_json::to_string(protected)?, source, key, serde_json::to_string(original)?],
            )?;
            Ok(())
        }).map_err(|error| CoreError::Storage(error.to_string()))
    }

    pub fn clear_source_auth(&self, source: &str) -> StorageResult<()> {
        // Keep non-authentication state, including offline favorites and preferences.
        const AUTH: &str = "source_key=? AND lower(replace(data_key, '_', '')) IN
            ('account','token','refreshtoken','accesstoken','session','sessionid','cookies','cookie',
             lower(replace(?, '_', '')))";
        let keys = [source, COOKIE_STORE_KEY];
        let mut db = self.connection()?;
        let tx = Self::write_transaction(&mut db)?;
        tx.execute(&format!("DELETE FROM source_kv WHERE {AUTH}"), keys)?;
        let remaining: bool = tx.query_row(
            &format!("SELECT EXISTS(SELECT 1 FROM source_kv WHERE {AUTH})"),
            keys,
            |row| row.get(0),
        )?;
        if remaining {
            return Err(StorageError::SourceAuthNotCleared);
        }
        let epoch = bump_generation(&tx, source)?;
        tx.commit()?;
        self.publish_epoch(source, epoch);
        Ok(())
    }

    pub fn reorder_installed_sources(&self, order: &[SourceId]) -> StorageResult<()> {
        let mut db = self.connection()?;
        let tx = Self::write_transaction(&mut db)?;
        let count: i64 = tx
            .prepare_cached("SELECT COUNT(*) FROM installed_sources")?
            .query_row([], |r| r.get(0))?;
        if usize::try_from(count) != Ok(order.len()) {
            return Err(StorageError::InvalidSourceOrder);
        }
        let mut seen = HashSet::with_capacity(order.len());
        let mut update =
            tx.prepare_cached("UPDATE installed_sources SET sort_order=? WHERE source_key=?")?;
        for (index, id) in (0_i64..).zip(order) {
            if !seen.insert(id) || update.execute(params![index, id.0])? != 1 {
                return Err(StorageError::InvalidSourceOrder);
            }
        }
        drop(update);
        tx.commit()?;
        Ok(())
    }

    pub fn list_installed_sources(&self) -> StorageResult<Vec<InstalledSourceRecord>> {
        let db = self.connection()?;
        db.prepare_cached(
            "SELECT source_key, name, version, script_file, source_url, enabled, added_at_unix, sort_order
             FROM installed_sources ORDER BY sort_order ASC, added_at_unix DESC, source_key",
        )?
            .query_and_then([], |row| {
                Ok(InstalledSourceRecord {
                    id: SourceId(row.get(0)?),
                    name: row.get(1)?,
                    version: row.get(2)?,
                    script_file: row.get(3)?,
                    source_url: row.get(4)?,
                    enabled: row.get(5)?,
                    added_at_unix: row.get(6)?,
                    sort_order: row.get(7)?,
                })
            })?
            .collect()
    }

    pub fn upsert_download_task(&self, task: &DownloadTask) -> StorageResult<()> {
        self.connection()?.execute(
            "INSERT INTO download_tasks
                (source_id,comic_raw_id,chapter_id,comic_title,chapter_title,total_pages,
                 completed_pages,status,local_dir,error,updated_at_unix)
             VALUES (?,?,?,?,?,?,?,?,?,?,?)
             ON CONFLICT(source_id,comic_raw_id,chapter_id) DO UPDATE SET
                comic_title=excluded.comic_title, chapter_title=excluded.chapter_title,
                total_pages=excluded.total_pages, completed_pages=excluded.completed_pages,
                status=excluded.status, local_dir=excluded.local_dir, error=excluded.error,
                updated_at_unix=excluded.updated_at_unix",
            params![
                task.comic_id.source_id.0,
                task.comic_id.raw_id,
                task.chapter_id.0,
                task.comic_title,
                task.chapter_title,
                PageIndex(task.total_pages),
                PageIndex(task.completed_pages),
                task.status.as_str(),
                task.local_dir,
                task.error,
                task.updated_at_unix
            ],
        )?;
        Ok(())
    }

    pub fn list_download_tasks(&self) -> StorageResult<Vec<DownloadTask>> {
        let db = self.connection()?;
        db.prepare_cached(
            "SELECT source_id,comic_raw_id,chapter_id,comic_title,chapter_title,
            total_pages,completed_pages,status,local_dir,error,updated_at_unix FROM download_tasks
            ORDER BY updated_at_unix DESC,source_id,comic_raw_id,chapter_id",
        )?
        .query_and_then([], |row| {
            let code: String = row.get(7)?;
            let status = DownloadStatus::decode(&code).ok_or_else(|| {
                rusqlite::Error::FromSqlConversionFailure(
                    7,
                    rusqlite::types::Type::Text,
                    format!("unknown download status: {code}").into(),
                )
            })?;
            Ok(DownloadTask {
                comic_id: comic_id_from_row(row)?,
                chapter_id: ChapterId(row.get(2)?),
                comic_title: row.get(3)?,
                chapter_title: row.get(4)?,
                total_pages: row.get::<_, PageIndex>(5)?.0,
                completed_pages: row.get::<_, PageIndex>(6)?.0,
                status,
                local_dir: row.get(8)?,
                error: row.get(9)?,
                updated_at_unix: row.get(10)?,
            })
        })?
        .collect()
    }

    pub fn remove_download_task(
        &self,
        comic_id: &ComicId,
        chapter_id: &ChapterId,
    ) -> StorageResult<bool> {
        Ok(self.connection()?.execute(
            "DELETE FROM download_tasks WHERE source_id=? AND comic_raw_id=? AND chapter_id=?",
            [&comic_id.source_id.0, &comic_id.raw_id, &chapter_id.0],
        )? != 0)
    }

    /// Return the stored JSON text for each setting, preserving all value types.
    pub fn load_all_settings(&self, source_id: &str) -> StorageResult<HashMap<String, String>> {
        let db = self.connection()?;
        db.prepare_cached("SELECT setting_key, value_json FROM source_settings WHERE source_key=?")?
            .query_and_then([source_id], |row| Ok((row.get(0)?, row.get(1)?)))?
            .collect()
    }

    fn read_state(&self, sql: &str, source: &str, key: &str) -> StorageResult<Option<Value>> {
        let raw: Option<String> = self
            .connection()?
            .prepare_cached(sql)?
            .query_row([source, key], |row| row.get(0))
            .optional()?;
        Ok(raw.as_deref().map(serde_json::from_str).transpose()?)
    }
}

fn write_data(
    db: &Connection,
    source: &str,
    key: &str,
    value: Option<&Value>,
) -> StorageResult<()> {
    if let Some(value) = value {
        db.execute(
            "INSERT INTO source_kv (source_key,data_key,value_json) VALUES (?,?,?)
            ON CONFLICT(source_key,data_key) DO UPDATE SET value_json=excluded.value_json",
            params![source, key, serde_json::to_string(value)?],
        )?;
    } else {
        db.execute(
            "DELETE FROM source_kv WHERE source_key=? AND data_key=?",
            [source, key],
        )?;
    }
    Ok(())
}

fn write_setting(db: &Connection, source: &str, key: &str, value: &Value) -> StorageResult<()> {
    db.execute(
        "INSERT INTO source_settings (source_key,setting_key,value_json) VALUES (?,?,?)
        ON CONFLICT(source_key,setting_key) DO UPDATE SET value_json=excluded.value_json",
        params![source, key, serde_json::to_string(value)?],
    )?;
    Ok(())
}

impl SourceStateStore for LibraryDb {
    fn load_data(&self, source: &str, key: &str) -> CoreResult<Option<Value>> {
        self.read_state(
            "SELECT value_json FROM source_kv WHERE source_key=? AND data_key=?",
            source,
            key,
        )
        .map_err(|err| CoreError::Storage(err.to_string()))
    }
    fn save_data(&self, source: &str, key: &str, value: &Value) -> CoreResult<()> {
        self.connection()
            .and_then(|db| write_data(&db, source, key, Some(value)))
            .map_err(|err| CoreError::Storage(err.to_string()))
    }
    fn delete_data(&self, source: &str, key: &str) -> CoreResult<()> {
        self.connection()
            .and_then(|db| write_data(&db, source, key, None))
            .map_err(|err| CoreError::Storage(err.to_string()))
    }
    fn load_setting(&self, source: &str, key: &str) -> CoreResult<Option<Value>> {
        self.read_state(
            "SELECT value_json FROM source_settings WHERE source_key=? AND setting_key=?",
            source,
            key,
        )
        .map_err(|err| CoreError::Storage(err.to_string()))
    }
    fn save_setting(&self, source: &str, key: &str, value: &Value) -> CoreResult<()> {
        self.connection()
            .and_then(|mut db| {
                let tx = Self::write_transaction(&mut db)?;
                write_setting(&tx, source, key, value)?;
                let epoch = bump_generation(&tx, source)?;
                tx.commit()?;
                self.publish_epoch(source, epoch);
                Ok(())
            })
            .map_err(|err| CoreError::Storage(err.to_string()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reorder_reserves_the_writer_before_reading_source_count()
    -> Result<(), Box<dyn std::error::Error>> {
        let tmp = tempfile::tempdir()?;
        let paths = crate::AppPaths::under_root(tmp.path());
        let db = LibraryDb::open(paths.library_db(), paths.favorite_images_dir())?;
        db.connection()?.busy_timeout(std::time::Duration::ZERO)?;
        let other = Connection::open(paths.library_db())?;
        other.execute_batch("BEGIN IMMEDIATE")?;
        // A deferred transaction could validate this empty order without writing.
        assert!(matches!(db.reorder_installed_sources(&[]),
            Err(StorageError::Database(rusqlite::Error::SqliteFailure(err, _)))
                if err.code == rusqlite::ErrorCode::DatabaseBusy));
        other.execute_batch("ROLLBACK")?;
        db.reorder_installed_sources(&[])?;
        Ok(())
    }

    #[test]
    fn all_settings_are_scoped_and_preserve_json() -> Result<(), Box<dyn std::error::Error>> {
        let dir = tempfile::tempdir()?;
        let db = LibraryDb::open(dir.path().join("db"), dir.path().join("images"))?;
        db.save_setting("demo", "mode", &true.into())?;
        db.save_setting("demo", "label", &"example".into())?;
        db.save_setting("other", "mode", &false.into())?;
        assert_eq!(
            db.load_all_settings("demo")?,
            HashMap::from([
                ("mode".into(), "true".into()),
                ("label".into(), r#""example""#.into())
            ])
        );
        assert!(db.load_all_settings("missing")?.is_empty());
        Ok(())
    }

    #[test]
    fn cache_epochs_follow_committed_changes_across_clones()
    -> Result<(), Box<dyn std::error::Error>> {
        let dir = tempfile::tempdir()?;
        let db = LibraryDb::open(dir.path().join("db"), dir.path().join("images"))?;
        let epochs = db.source_epochs();
        let id = SourceId("demo".into());
        assert_eq!(epochs.pin().get(&id).copied(), None);
        assert_eq!(db.cache_generation("demo")?, 0);
        assert_eq!(epochs.pin().get(&id).copied(), Some(0));
        db.clone().save_setting("demo", "mode", &true.into())?;
        assert_eq!(epochs.pin().get(&id).copied(), Some(1));
        db.bump_cache_generation("demo")?;
        assert_eq!(epochs.pin().get(&id).copied(), Some(2));
        db.save_data("demo", COOKIE_STORE_KEY, &true.into())?;
        db.save_data("demo", "KoMa_Cookies", &true.into())?;
        db.save_data("demo", "prefs", &true.into())?;
        db.clear_source_auth("demo")?;
        assert_eq!(db.load_data("demo", COOKIE_STORE_KEY)?, None);
        assert_eq!(db.load_data("demo", "KoMa_Cookies")?, None);
        assert_eq!(db.load_data("demo", "prefs")?, Some(true.into()));
        assert_eq!(epochs.pin().get(&id).copied(), Some(3));
        db.remove_installed_source("demo")?;
        assert_eq!(epochs.pin().get(&id).copied(), Some(4));
        drop(db);
        let reopened = LibraryDb::open(dir.path().join("db"), dir.path().join("images"))?;
        assert_eq!(reopened.source_epochs().pin().get(&id).copied(), Some(4));
        Ok(())
    }

    #[test]
    fn stale_migration_cannot_restore_a_cleared_token() -> Result<(), Box<dyn std::error::Error>> {
        let dir = tempfile::tempdir()?;
        let db = LibraryDb::open(dir.path().join("db"), dir.path().join("images"))?;
        db.save_data("demo", "token", &true.into())?;
        db.clear_source_auth("demo")?;
        db.migrate_source_data("demo", "token", &true.into(), &false.into())?;
        assert_eq!(db.load_data("demo", "token")?, None);
        Ok(())
    }

    #[test]
    fn local_cleanup_failure_is_reported_and_uninstall_rolls_back_atomically()
    -> Result<(), Box<dyn std::error::Error>> {
        let dir = tempfile::tempdir()?;
        let db = LibraryDb::open(dir.path().join("db"), dir.path().join("images"))?;
        db.connection()?.execute_batch(
            "INSERT INTO installed_sources(source_key,name,version,script_file,added_at_unix)
                VALUES ('demo','Demo','1','demo.js',1);
             CREATE TEMP TRIGGER ignore_delete BEFORE DELETE ON source_kv
                BEGIN SELECT RAISE(IGNORE); END;",
        )?;
        db.save_data("demo", "refreshToken", &true.into())?;
        assert!(matches!(
            db.clear_source_auth("demo"),
            Err(StorageError::SourceAuthNotCleared)
        ));
        db.connection()?.execute_batch(
            "DROP TRIGGER ignore_delete;
             CREATE TEMP TRIGGER reject_delete BEFORE DELETE ON source_kv
                BEGIN SELECT RAISE(ABORT, 'locked'); END;",
        )?;
        assert!(db.remove_installed_source("demo").is_err());
        assert_eq!(db.list_installed_sources()?.len(), 1);
        assert_eq!(db.load_data("demo", "refreshToken")?, Some(true.into()));
        Ok(())
    }

    #[test]
    fn install_rolls_back_record_and_data_if_a_setting_fails()
    -> Result<(), Box<dyn std::error::Error>> {
        let dir = tempfile::tempdir()?;
        let db = LibraryDb::open(dir.path().join("db"), dir.path().join("images"))?;
        let old = InstalledSourceRecord {
            id: SourceId("demo".into()),
            name: "Demo".into(),
            version: "1".into(),
            script_file: "demo.js".into(),
            source_url: None,
            enabled: true,
            added_at_unix: 1,
            sort_order: 0,
        };
        db.upsert_installed_source(&old)?;
        let epoch = db.cache_generation("demo")?;
        db.save_data("demo", "account", &Value::from("original"))?;
        db.connection()?.execute_batch(
            "CREATE TEMP TRIGGER reject_setting BEFORE INSERT ON source_settings
             BEGIN SELECT RAISE(ABORT, 'setting failure'); END;",
        )?;
        let new = InstalledSourceRecord {
            script_file: "replacement.js".into(),
            version: "2".into(),
            ..old.clone()
        };
        let data = HashMap::from([("account".into(), None)]);
        let settings = HashMap::from([("base".into(), Value::from("new"))]);
        assert!(
            db.commit_source_install(&new, None, &data, &settings)
                .is_err()
        );
        assert_eq!(db.source_epochs().pin().get(&old.id).copied(), Some(epoch));
        assert_eq!(db.list_installed_sources()?, [old]);
        assert_eq!(
            db.load_data("demo", "account")?,
            Some(Value::from("original"))
        );
        assert_eq!(db.load_setting("demo", "base")?, None);
        Ok(())
    }
}
