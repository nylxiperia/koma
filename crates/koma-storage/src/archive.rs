use std::{
    collections::{HashMap, HashSet, VecDeque},
    fs::{self, File},
    io::{self, BufReader, Read},
    path::{Path, PathBuf},
    sync::{Arc, Mutex, mpsc},
    time::SystemTime,
};

use koma_core::PageLocation;
use sevenz_rust2::{Archive, BlockDecoder, Password};
use zip::ZipArchive;

use crate::{StorageError, StorageResult, is_supported_image};

/// Maximum encoded bytes allowed for a single comic page read from disk or an archive (128 MiB).
pub(crate) const MAX_ENCODED_PAGE_BYTES: u64 = 128 * 1024 * 1024;

fn read_bounded(reader: impl Read, limit: u64) -> io::Result<Vec<u8>> {
    let mut bytes = Vec::new();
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

fn open_zip(path: &Path) -> StorageResult<ZipArchive<BufReader<File>>> {
    let file = File::open(path).map_err(|err| StorageError::io(path, err))?;
    ZipArchive::new(BufReader::new(file)).map_err(|err| error(path, err))
}

pub(crate) fn image_names(path: &Path) -> StorageResult<Vec<String>> {
    let mut names = Vec::new();
    match Format::of(path) {
        Some(Format::Zip) => {
            let zip = open_zip(path)?;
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
                    if is_supported_image(&name) {
                        names.push(name.into_owned());
                    }
                }
            }
        }
        Some(Format::SevenZ) => {
            let archive = Archive::open(path).map_err(|err| error(path, err))?;
            let mut seen = HashSet::new();
            for (index, entry) in archive.files.iter().enumerate() {
                if entry.has_stream
                    && !entry.is_directory
                    && !entry.is_anti_item
                    && entry.size > 0
                    && entry.size <= MAX_ENCODED_PAGE_BYTES
                    && !archive.is_file_encrypted(index)
                    && is_supported_image(&entry.name)
                    && seen.insert(entry.name.clone())
                {
                    names.push(entry.name.clone());
                }
            }
        }
        None => return Err(error(path, "unsupported archive extension")),
    }
    Ok(names)
}

/// Reuse across page turns. Clones share a single solid block decoder and a
/// bounded history of encoded pages. Other formats bypass the lock entirely.
#[derive(Clone)]
pub struct LocalPageReader {
    active: Arc<Mutex<Option<SolidArchive>>>,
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
            budget,
        }
    }

    pub fn read_page_bytes(&self, location: &PageLocation) -> StorageResult<Vec<u8>> {
        match location {
            PageLocation::LocalFile { path } => {
                let p = Path::new(path);
                let mut file = File::open(p).map_err(|err| StorageError::io(p, err))?;
                read_bounded(&mut file, MAX_ENCODED_PAGE_BYTES)
                    .map_err(|err| StorageError::io(p, err))
            }
            PageLocation::RemoteUrl { .. } => Err(StorageError::UnsupportedLocation),
            PageLocation::ArchiveEntry {
                archive_path,
                entry_name,
            } => {
                let path = Path::new(archive_path);
                match Format::of(path) {
                    Some(Format::Zip) => {
                        let mut zip = open_zip(path)?;
                        let mut entry = zip.by_name(entry_name).map_err(|err| error(path, err))?;
                        if entry.size() > MAX_ENCODED_PAGE_BYTES {
                            return Err(error(path, "encoded page exceeds maximum size limit"));
                        }
                        read_bounded(&mut entry, MAX_ENCODED_PAGE_BYTES)
                            .map_err(|err| error(path, err))
                    }
                    Some(Format::SevenZ) => self.read_7z(path, entry_name),
                    None => Err(error(path, "unsupported archive extension")),
                }
            }
        }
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
            .position(|entry| entry.name == name)
            .ok_or_else(|| error(path, name))?;
        if archive.files[index].size > MAX_ENCODED_PAGE_BYTES {
            return Err(error(path, "encoded page exceeds maximum size limit"));
        }
        let block = archive.stream_map.file_block_index[index]
            .ok_or_else(|| error(path, "entry has no data stream"))?;
        let mut cursor = archive.stream_map.block_first_file_index[block];
        let password = Password::empty();
        let decoder = BlockDecoder::new(1, block, archive, &password, file);
        let mut output = None;
        decoder
            .for_each_entries(&mut |_, reader| {
                if cursor == index {
                    output = Some(read_bounded(reader, MAX_ENCODED_PAGE_BYTES)?);
                    return Ok(false);
                }
                cursor += 1;
                Ok(true)
            })
            .map_err(|err| error(path, err))?;
        output.ok_or_else(|| error(path, name))
    }

    fn read_7z(&self, path: &Path, name: &str) -> StorageResult<Vec<u8>> {
        if self.budget == 0 {
            let mut file = File::open(path).map_err(|err| StorageError::io(path, err))?;
            let archive =
                Archive::read(&mut file, &Password::empty()).map_err(|err| error(path, err))?;
            return Self::read_7z_oneshot(path, &archive, &mut file, name);
        }
        let mut active = self
            .active
            .lock()
            .map_err(|_| error(path, "reader lock poisoned"))?;
        let metadata = fs::metadata(path).map_err(|err| StorageError::io(path, err))?;
        let modified = metadata
            .modified()
            .map_err(|err| StorageError::io(path, err))?;
        if let Some(solid) = active.as_mut()
            && solid.path == path
            && solid.modified == modified
            && solid.len == metadata.len()
        {
            return solid.read(name, self.budget);
        }

        *active = None;
        let mut file = File::open(path).map_err(|err| StorageError::io(path, err))?;
        let archive =
            Archive::read(&mut file, &Password::empty()).map_err(|err| error(path, err))?;
        if !archive.is_solid {
            return Self::read_7z_oneshot(path, &archive, &mut file, name);
        }
        // Keep the first matching index for each entry name so lookup agrees with discovery deduplication.
        let mut indices = HashMap::new();
        for (i, entry) in archive.files.iter().enumerate() {
            indices.entry(entry.name.clone()).or_insert(i);
        }
        active
            .insert(SolidArchive {
                path: path.to_owned(),
                modified,
                len: metadata.len(),
                archive: Arc::new(archive),
                indices,
                stream: None,
                history: VecDeque::new(),
                bytes: 0,
            })
            .read(name, self.budget)
    }
}

struct SolidArchive {
    path: PathBuf,
    modified: SystemTime,
    len: u64,
    archive: Arc<Archive>,
    indices: HashMap<String, usize>,
    stream: Option<BlockStream>,
    history: VecDeque<(usize, Box<[u8]>)>,
    bytes: usize,
}

impl SolidArchive {
    fn read(&mut self, name: &str, budget: usize) -> StorageResult<Vec<u8>> {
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
            _ => BlockStream::start(&self.path, self.archive.clone(), block)?,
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
    fn start(path: &Path, archive: Arc<Archive>, block: usize) -> StorageResult<Self> {
        let mut file = File::open(path).map_err(|err| StorageError::io(path, err))?;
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
                let result = decoder.for_each_entries(&mut |_, reader| {
                    if target == index {
                        let bytes = read_bounded(reader, MAX_ENCODED_PAGE_BYTES)?;
                        if results.send(Ok(bytes)).is_err() {
                            return Ok(false);
                        }
                        let Ok(next) = targets.recv() else {
                            return Ok(false);
                        };
                        target = next;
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
