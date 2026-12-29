use std::{
    collections::{HashMap, HashSet, VecDeque},
    fs::{self, File},
    io::{self, BufReader, Read},
    path::{Path, PathBuf},
    sync::{Arc, Mutex, mpsc},
    time::SystemTime,
};

use koma_core::PageLocation;
use sevenz_rust2::{Archive, ArchiveEntry, BlockDecoder, Password};
use zip::ZipArchive;

use crate::{StorageError, StorageResult, is_supported_image};

/// Maximum encoded bytes allowed for a single comic page read from disk or an archive (128 MiB).
pub(crate) const MAX_ENCODED_PAGE_BYTES: u64 = 128 * 1024 * 1024;
const MAX_7Z_MEMORY_KB: usize = 256 * 1024;
const MAX_7Z_SKIPPED_BYTES: u64 = 512 * 1024 * 1024;

fn read_bounded_with_hint(reader: impl Read, hint: Option<u64>, limit: u64) -> io::Result<Vec<u8>> {
    if hint.is_some_and(|size| size > limit) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("encoded page exceeds {limit} byte limit"),
        ));
    }
    let mut bytes = Vec::with_capacity(hint.unwrap_or(0).min(limit).min(16 * 1024 * 1024) as usize);
    let max_read = limit.saturating_add(1);
    reader.take(max_read).read_to_end(&mut bytes)?;
    if bytes.len() as u64 > limit {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("encoded page exceeds {limit} byte limit"),
        ));
    }
    Ok(bytes)
}

pub(crate) enum Format {
    Zip,
    SevenZ,
}

impl Format {
    pub(crate) fn of(path: &Path) -> Option<Self> {
        let ext = path.extension()?.to_str()?;
        if ext.eq_ignore_ascii_case("zip") || ext.eq_ignore_ascii_case("cbz") {
            Some(Self::Zip)
        } else if ext.eq_ignore_ascii_case("7z") || ext.eq_ignore_ascii_case("cb7") {
            Some(Self::SevenZ)
        } else {
            None
        }
    }
}

fn error(path: &Path, err: impl std::fmt::Display) -> StorageError {
    StorageError::Archive {
        path: path.to_owned(),
        message: err.to_string(),
    }
}

fn open_zip_checked(path: &Path) -> StorageResult<(Zip, ArchiveKey)> {
    let file = File::open(path).map_err(|err| StorageError::io(path, err))?;
    let meta = file.metadata().map_err(|err| StorageError::io(path, err))?;
    let key = ArchiveKey::new(path, &meta)?;
    let zip = ZipArchive::new(BufReader::with_capacity(64 * 1024, file))
        .map_err(|err| error(path, err))?;
    Ok((zip, key))
}

fn open_zip(path: &Path) -> StorageResult<Zip> {
    open_zip_checked(path).map(|(zip, _)| zip)
}

fn open_7z_archive(file: &mut File) -> Result<Archive, sevenz_rust2::Error> {
    Archive::read_with_memory_limit(file, &Password::empty(), MAX_7Z_MEMORY_KB)
}

fn is_readable_7z_image(archive: &Archive, index: usize, entry: &ArchiveEntry) -> bool {
    entry.has_stream
        && !entry.is_directory
        && !entry.is_anti_item
        && (1..=MAX_ENCODED_PAGE_BYTES).contains(&entry.size)
        && !archive.is_file_encrypted(index)
        && is_supported_image(&entry.name)
}

// Continuing the callback drains the entire entry, even if we never read it.
fn account_7z_skip(skipped: &mut u64, size: u64) -> io::Result<()> {
    if size > MAX_ENCODED_PAGE_BYTES || size > MAX_7Z_SKIPPED_BYTES - *skipped {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "7z skip limit exceeded",
        ));
    }
    *skipped += size;
    Ok(())
}

pub(crate) fn image_names(path: &Path) -> StorageResult<Vec<String>> {
    let mut names = Vec::new();
    match Format::of(path) {
        Some(Format::Zip) => {
            let zip = open_zip(path)?;
            let mut seen = HashSet::new();
            for index in 0..zip.len() {
                // Central-directory metadata only. by_index would open the entry.
                let entry = zip.by_index_data(index).map_err(|err| error(path, err))?;
                if entry.is_file()
                    && !entry.encrypted()
                    && entry.size() > 0
                    && entry.size() <= MAX_ENCODED_PAGE_BYTES
                    && zip::SUPPORTED_COMPRESSION_METHODS.contains(&entry.compression())
                {
                    let name = entry.name().map_err(|err| error(path, err))?;
                    if is_supported_image(&name) && seen.insert(name.to_string()) {
                        names.push(name.into_owned());
                    }
                }
            }
        }
        Some(Format::SevenZ) => {
            let mut file = File::open(path).map_err(|err| StorageError::io(path, err))?;
            let archive = open_7z_archive(&mut file).map_err(|err| error(path, err))?;
            let mut seen = HashSet::new();
            for (index, entry) in archive.files.iter().enumerate() {
                if is_readable_7z_image(&archive, index, entry) && seen.insert(&entry.name) {
                    names.push(entry.name.clone());
                }
            }
        }
        None => return Err(error(path, "unsupported archive extension")),
    }
    Ok(names)
}

const MAX_ARCHIVES: usize = 4;
const MAX_IDLE_ZIPS: usize = 4;
type Zip = ZipArchive<BufReader<File>>;

#[derive(PartialEq, Eq)]
struct ArchiveKey {
    path: PathBuf,
    modified: SystemTime,
    created: Option<SystemTime>,
    len: u64,
    #[cfg(unix)]
    inode: (u64, u64),
}

impl ArchiveKey {
    fn new(path: &Path, meta: &fs::Metadata) -> StorageResult<Self> {
        #[cfg(unix)]
        let inode = {
            use std::os::unix::fs::MetadataExt;
            (meta.dev(), meta.ino())
        };
        Ok(Self {
            path: path.to_owned(),
            modified: meta.modified().map_err(|e| StorageError::io(path, e))?,
            created: meta.created().ok(),
            len: meta.len(),
            #[cfg(unix)]
            inode,
        })
    }
}

// Each revision gets its own pool. In-flight reads can finish after eviction
// without returning handles to a newer revision of the same archive.
#[derive(Default)]
struct ArchiveCache<T>(Mutex<VecDeque<(ArchiveKey, Arc<T>)>>);

impl<T: Default> ArchiveCache<T> {
    fn get(&self, key: ArchiveKey) -> StorageResult<Arc<T>> {
        let mut entries = self
            .0
            .lock()
            .map_err(|_| error(&key.path, "archive cache lock poisoned"))?;
        let value = entries
            .iter()
            .position(|(k, _)| k.path == key.path)
            .and_then(|i| entries.remove(i))
            .filter(|(k, _)| *k == key)
            .map_or_default(|(_, v)| v);
        if entries.len() >= MAX_ARCHIVES {
            entries.pop_front();
        }
        entries.push_back((key, value.clone()));
        Ok(value)
    }
}

struct ZipCheckout {
    pool: Arc<Mutex<Vec<Zip>>>,
    archive: Option<Zip>,
}

impl Drop for ZipCheckout {
    fn drop(&mut self) {
        let mut idle = self
            .pool
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if idle.len() < MAX_IDLE_ZIPS
            && let Some(zip) = self.archive.take()
        {
            idle.push(zip);
        }
    }
}

/// Clones share bounded archive caches and one streaming solid block decoder.
#[derive(Clone)]
pub struct LocalPageReader {
    active: Arc<Mutex<Option<SolidArchive>>>,
    zips: Arc<ArchiveCache<Mutex<Vec<Zip>>>>,
    headers: Arc<ArchiveCache<Mutex<Option<Arc<Archive>>>>>,
    budget: usize,
}

impl Default for LocalPageReader {
    fn default() -> Self {
        Self::with_budget_bytes(64 * 1024 * 1024)
    }
}

impl LocalPageReader {
    pub fn new() -> Self {
        Self::default()
    }

    /// A zero budget disables both the page history and the streaming worker.
    pub fn with_budget_bytes(budget: usize) -> Self {
        Self {
            active: Arc::default(),
            zips: Arc::default(),
            headers: Arc::default(),
            budget,
        }
    }

    pub fn read_page_bytes(&self, location: &PageLocation) -> StorageResult<Vec<u8>> {
        match location {
            PageLocation::LocalFile { path } => {
                let p = Path::new(path);
                let file = File::open(p).map_err(|err| StorageError::io(p, err))?;
                let size = file.metadata().map_err(|e| StorageError::io(p, e))?.len();
                read_bounded_with_hint(file, Some(size), MAX_ENCODED_PAGE_BYTES)
                    .map_err(|err| StorageError::io(p, err))
            }
            PageLocation::RemoteUrl { .. } => Err(StorageError::UnsupportedLocation),
            PageLocation::ArchiveEntry {
                archive_path,
                entry_name,
            } => {
                let path = Path::new(archive_path);
                match Format::of(path) {
                    Some(Format::Zip) => self.read_zip(path, entry_name),
                    Some(Format::SevenZ) => self.read_7z(path, entry_name),
                    None => Err(error(path, "unsupported archive extension")),
                }
            }
        }
    }

    fn read_zip(&self, path: &Path, name: &str) -> StorageResult<Vec<u8>> {
        let meta = fs::metadata(path).map_err(|e| StorageError::io(path, e))?;
        let key = ArchiveKey::new(path, &meta)?;
        let pool = self.zips.get(key)?;
        let idle = pool
            .lock()
            .map_err(|_| error(path, "zip pool lock poisoned"))?
            .pop();
        let (archive, return_pool) = if let Some(zip) = idle {
            (zip, pool)
        } else {
            // Derive the pool revision from the opened file handle itself so a
            // concurrent replacement between stat and open cannot poison an old pool.
            let (zip, opened_key) = open_zip_checked(path)?;
            (zip, self.zips.get(opened_key)?)
        };
        let mut checkout = ZipCheckout {
            pool: return_pool,
            archive: Some(archive),
        };
        let zip = checkout
            .archive
            .as_mut()
            .ok_or_else(|| error(path, "missing zip handle"))?;
        let entry = zip.by_name(name).map_err(|err| error(path, err))?;
        let size = entry.size();
        read_bounded_with_hint(entry, Some(size), MAX_ENCODED_PAGE_BYTES)
            .map_err(|err| error(path, err))
    }

    fn read_7z_oneshot(
        path: &Path,
        archive: &Archive,
        file: &mut File,
        name: &str,
    ) -> StorageResult<Vec<u8>> {
        let index = archive
            .files
            .iter()
            .enumerate()
            .position(|(i, entry)| entry.name == name && is_readable_7z_image(archive, i, entry))
            .ok_or_else(|| error(path, name))?;
        let block = archive.stream_map.file_block_index[index]
            .ok_or_else(|| error(path, "entry has no data stream"))?;
        let mut cursor = archive.stream_map.block_first_file_index[block];
        let password = Password::empty();
        let decoder = BlockDecoder::new(1, block, archive, &password, file);
        let mut output = None;
        let mut skipped = 0;
        decoder
            .for_each_entries(&mut |entry, reader| {
                if cursor == index {
                    output = Some(read_bounded_with_hint(
                        reader,
                        Some(entry.size),
                        MAX_ENCODED_PAGE_BYTES,
                    )?);
                    return Ok(false);
                }
                account_7z_skip(&mut skipped, entry.size)?;
                cursor += 1;
                Ok(true)
            })
            .map_err(|err| error(path, err))?;
        output.ok_or_else(|| error(path, name))
    }

    fn read_7z(&self, path: &Path, name: &str) -> StorageResult<Vec<u8>> {
        let mut file = File::open(path).map_err(|err| StorageError::io(path, err))?;
        let metadata = file.metadata().map_err(|e| StorageError::io(path, e))?;
        let key = ArchiveKey::new(path, &metadata)?;
        let slot = self.headers.get(key)?;
        let archive = {
            // Serialize only initial header parsing for this archive.
            let mut header = slot
                .lock()
                .map_err(|_| error(path, "7z header lock poisoned"))?;
            if let Some(archive) = header.as_ref() {
                archive.clone()
            } else {
                let archive = open_7z_archive(&mut file).map_err(|err| error(path, err))?;
                header.insert(Arc::new(archive)).clone()
            }
        };
        if !archive.is_solid || self.budget == 0 {
            return Self::read_7z_oneshot(path, &archive, &mut file, name);
        }
        let mut active = self
            .active
            .lock()
            .map_err(|_| error(path, "reader lock poisoned"))?;
        if let Some(solid) = active.as_mut()
            && Arc::ptr_eq(&solid.archive, &archive)
        {
            return solid.read(name, self.budget, file);
        }
        // Keep the first matching index for each entry name so lookup agrees with discovery deduplication.
        let mut indices = HashMap::new();
        for (i, entry) in archive.files.iter().enumerate() {
            if is_readable_7z_image(&archive, i, entry) {
                indices.entry(entry.name.clone()).or_insert(i);
            }
        }
        active
            .insert(SolidArchive {
                path: path.to_owned(),
                archive,
                indices,
                stream: None,
                history: VecDeque::new(),
                bytes: 0,
            })
            .read(name, self.budget, file)
    }
}

struct SolidArchive {
    path: PathBuf,
    archive: Arc<Archive>,
    indices: HashMap<String, usize>,
    stream: Option<BlockStream>,
    history: VecDeque<(usize, Box<[u8]>)>,
    bytes: usize,
}

impl SolidArchive {
    fn read(&mut self, name: &str, budget: usize, file: File) -> StorageResult<Vec<u8>> {
        let index = *self
            .indices
            .get(name)
            .ok_or_else(|| error(&self.path, name))?;
        if let Some((_, bytes)) = self.history.iter().find(|(i, _)| *i == index) {
            return Ok(bytes.to_vec());
        }
        let block = self.archive.stream_map.file_block_index[index]
            .ok_or_else(|| error(&self.path, "entry has no data stream"))?;
        // Taking the stream also ensures a failed request discards its decoder.
        let mut stream = match self.stream.take() {
            Some(stream) if stream.block == block && stream.next <= index => stream,
            _ => BlockStream::start(&self.path, self.archive.clone(), block, file)?,
        };
        let bytes = stream.read(index).map_err(|err| error(&self.path, err))?;
        self.stream = Some(stream);

        if !bytes.is_empty() && bytes.len() <= budget {
            while self.bytes > budget - bytes.len()
                && let Some((_, evicted)) = self.history.pop_front()
            {
                self.bytes -= evicted.len();
            }
            self.bytes += bytes.len();
            self.history.push_back((index, bytes.as_slice().into()));
        }
        Ok(bytes)
    }
}

// BlockDecoder exposes a callback, not a resumable iterator. Park that callback
// between requests. No pages are queued, and dropping the sender stops the worker.
struct BlockStream {
    block: usize,
    next: usize,
    requests: mpsc::SyncSender<usize>,
    replies: mpsc::Receiver<Result<Vec<u8>, sevenz_rust2::Error>>,
}

impl BlockStream {
    fn start(
        path: &Path,
        archive: Arc<Archive>,
        block: usize,
        mut file: File,
    ) -> StorageResult<Self> {
        let (requests, targets) = mpsc::sync_channel(0);
        let (results, replies) = mpsc::sync_channel(0);
        std::thread::Builder::new()
            .name("koma-7z".into())
            .spawn(move || {
                let mut index = archive.stream_map.block_first_file_index[block];
                let Ok(mut target) = targets.recv() else {
                    return;
                };
                let password = Password::empty();
                let decoder = BlockDecoder::new(1, block, &archive, &password, &mut file);
                let mut skipped = 0;
                let result = decoder.for_each_entries(&mut |entry, reader| {
                    if target == index {
                        let bytes = read_bounded_with_hint(
                            reader,
                            Some(entry.size),
                            MAX_ENCODED_PAGE_BYTES,
                        )?;
                        if results.send(Ok(bytes)).is_err() {
                            return Ok(false);
                        }
                        let Ok(next) = targets.recv() else {
                            return Ok(false);
                        };
                        target = next;
                        skipped = 0;
                    } else {
                        account_7z_skip(&mut skipped, entry.size)?;
                    }
                    index += 1;
                    Ok(true)
                });
                if let Err(err) = result {
                    // A disconnected receiver means this block was abandoned.
                    let _ = results.send(Err(err));
                }
            })
            .map_err(|err| StorageError::io(path, err))?;
        Ok(Self {
            block,
            next: 0,
            requests,
            replies,
        })
    }

    fn read(&mut self, index: usize) -> Result<Vec<u8>, sevenz_rust2::Error> {
        self.requests
            .send(index)
            .map_err(|_| sevenz_rust2::Error::FileNotFound)?;
        self.next = index + 1;
        self.replies
            .recv()
            .map_err(|_| sevenz_rust2::Error::FileNotFound)?
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use sevenz_rust2::{ArchiveWriter, SourceReader};
    use std::io::Write;
    use zip::{ZipWriter, write::SimpleFileOptions};

    type TestResult = Result<(), Box<dyn std::error::Error>>;

    fn cbz(path: &Path, data: &[u8]) -> TestResult {
        let mut writer = ZipWriter::new(File::create(path)?);
        for (name, bytes) in [("1.png", data), ("2.png", b"second".as_slice())] {
            writer.start_file(name, SimpleFileOptions::default())?;
            writer.write_all(bytes)?;
        }
        writer.finish()?;
        Ok(())
    }

    fn entry(path: &Path, name: &str) -> PageLocation {
        PageLocation::ArchiveEntry {
            archive_path: path.to_string_lossy().into_owned(),
            entry_name: name.to_owned(),
        }
    }

    fn solid_book(path: &Path) -> TestResult {
        let mut writer = ArchiveWriter::create(path)?;
        writer.push_archive_entry(ArchiveEntry::new_directory("1.png"), None::<&[u8]>)?;
        writer.push_archive_entries(
            vec![
                ArchiveEntry::new_file("notes.txt"),
                ArchiveEntry::new_file("1.png"),
            ],
            vec![
                SourceReader::new(b"notes".as_slice()),
                SourceReader::new(b"page".as_slice()),
            ],
        )?;
        writer.finish()?;
        Ok(())
    }

    #[test]
    fn invalid_duplicate_does_not_shadow_a_readable_7z_page() -> TestResult {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("book.7z");
        solid_book(&path)?;
        assert_eq!(image_names(&path)?, ["1.png"]);
        for budget in [0, 1024] {
            let reader = LocalPageReader::with_budget_bytes(budget);
            assert_eq!(reader.read_page_bytes(&entry(&path, "1.png"))?, b"page");
            assert!(reader.read_page_bytes(&entry(&path, "notes.txt")).is_err());
        }
        Ok(())
    }

    #[test]
    fn both_decoders_reject_oversized_skips_before_draining() -> TestResult {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("book.7z");
        solid_book(&path)?;
        let mut file = File::open(&path)?;
        let mut archive = open_7z_archive(&mut file)?;
        assert!(archive.is_solid);
        assert_eq!(archive.files[1].name, "notes.txt");
        archive.files[1].size = MAX_ENCODED_PAGE_BYTES + 1;
        let err = LocalPageReader::read_7z_oneshot(&path, &archive, &mut file, "1.png")
            .err()
            .ok_or("one-shot decoder accepted oversized skip")?;
        assert!(err.to_string().contains("7z skip limit"), "{err}");
        let mut stream = BlockStream::start(&path, Arc::new(archive), 0, file)?;
        let err = stream
            .read(2)
            .err()
            .ok_or("stream accepted oversized skip")?;
        assert!(err.to_string().contains("7z skip limit"), "{err}");
        let mut skipped = 0;
        for _ in 0..4 {
            account_7z_skip(&mut skipped, MAX_ENCODED_PAGE_BYTES)?;
        }
        assert!(account_7z_skip(&mut skipped, 1).is_err());
        Ok(())
    }

    #[test]
    fn solid_worker_uses_the_handle_that_supplied_the_header() -> TestResult {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("book.7z");
        solid_book(&path)?;
        let mut file = File::open(&path)?;
        let archive = open_7z_archive(&mut file)?;
        fs::rename(&path, dir.path().join("original.7z"))?;
        fs::write(&path, b"replacement")?;
        let mut stream = BlockStream::start(&path, Arc::new(archive), 0, file)?;
        assert_eq!(stream.read(2)?, b"page");
        Ok(())
    }

    #[test]
    fn duplicate_zip_names_are_listed_once() -> TestResult {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("book.cbz");
        cbz(&path, b"first")?;
        // ZipWriter disallows duplicates. Rename in both local and central headers.
        let mut bytes = fs::read(&path)?;
        while let Some(i) = bytes.windows(5).position(|s| s == b"2.png") {
            bytes[i] = b'1';
        }
        fs::write(&path, bytes)?;
        assert_eq!(image_names(&path)?, ["1.png"]);
        Ok(())
    }

    #[test]
    fn concurrent_cbz_reads_share_a_bounded_pool() -> TestResult {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("book.cbz");
        cbz(&path, b"first")?;
        let reader = LocalPageReader::new();
        let start = std::sync::Barrier::new(8);
        std::thread::scope(|scope| {
            for i in 0..8 {
                let (name, expected) = if i % 2 == 0 {
                    ("1.png", "first")
                } else {
                    ("2.png", "second")
                };
                let location = entry(&path, name);
                let reader = reader.clone();
                let start = &start;
                scope.spawn(move || {
                    start.wait();
                    for _ in 0..16 {
                        assert!(matches!(reader.read_page_bytes(&location), Ok(bytes) if bytes == expected.as_bytes()));
                    }
                });
            }
        });
        let pool = reader
            .zips
            .get(ArchiveKey::new(&path, &fs::metadata(&path)?)?)?;
        let idle = pool.lock().map_err(|_| "poisoned")?.len();
        assert!((1..=MAX_IDLE_ZIPS).contains(&idle));
        Ok(())
    }

    #[test]
    fn cbz_replacement_invalidates_idle_handles() -> TestResult {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("book.cbz");
        cbz(&path, b"first")?;
        let reader = LocalPageReader::new();
        let location = entry(&path, "1.png");
        assert_eq!(reader.read_page_bytes(&location)?, b"first");
        let replacement = dir.path().join("new.cbz");
        cbz(&replacement, b"a very different page")?;
        fs::rename(replacement, &path)?;
        assert_eq!(reader.read_page_bytes(&location)?, b"a very different page");
        Ok(())
    }

    #[test]
    fn bounded_reads_reject_large_metadata_and_underreported_lengths() -> TestResult {
        let file = tempfile::NamedTempFile::new()?;
        file.as_file().set_len(MAX_ENCODED_PAGE_BYTES + 1)?;
        let location = PageLocation::LocalFile {
            path: file.path().to_string_lossy().into_owned(),
        };
        assert!(matches!(LocalPageReader::new().read_page_bytes(&location),
            Err(StorageError::Io {source, ..}) if source.kind() == io::ErrorKind::InvalidData));
        assert!(read_bounded_with_hint(&b"1234"[..], Some(1), 3).is_err());
        assert_eq!(read_bounded_with_hint(&b"123"[..], None, 3)?, b"123");
        Ok(())
    }
}
