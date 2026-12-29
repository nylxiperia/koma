//! The database and manifest are untrusted inputs. Only derived paths may be used.
use std::{
    fs,
    io::{self, ErrorKind},
    path::{Path, PathBuf},
};

use koma_core::{Chapter, ChapterId, ComicId, DownloadStatus, DownloadTask, PageLocation, PageRef};
use serde::{Deserialize, Serialize};

use crate::{
    content_hash_hex,
    fs_util::{IMAGE_EXTENSIONS, WriteMode, file_matches_hash, image_extension, write_atomic},
};

const MANIFEST: &str = "manifest.json";

#[cfg(test)]
mod tests;

#[derive(Clone)]
pub struct DownloadStore {
    root: PathBuf,
}

#[derive(Clone, Serialize, Deserialize)]
pub struct ChapterFiles {
    comic_id: ComicId,
    chapter_id: ChapterId,
    comic_title: String,
    chapter_title: String,
    #[serde(default)]
    chapter_order: Option<usize>,
    #[serde(default)]
    chapter_group: Option<String>,
    #[serde(default)]
    source_epoch: Option<i64>,
    // Fingerprint URLs so signed query parameters aren't stored in plaintext.
    #[serde(default)]
    page_sources: Vec<String>,
    pages: Vec<String>,
    completed: bool,
    // Empty entries are missing pages. Verify existing bytes when resuming.
    #[serde(default)]
    hashes: Vec<String>,
}

impl ChapterFiles {
    pub fn chapter_id(&self) -> &ChapterId {
        &self.chapter_id
    }

    pub fn is_completed(&self) -> bool {
        self.completed
    }

    pub fn chapter(&self) -> Chapter {
        Chapter {
            id: self.chapter_id.clone(),
            title: self.chapter_title.clone(),
            order: self.chapter_order.unwrap_or(usize::MAX),
            group: self.chapter_group.clone(),
            page_count: Some(self.pages.len()),
        }
    }

    pub fn has_page(&self, index: usize) -> bool {
        self.hashes.get(index).is_some_and(|h| !h.is_empty())
    }
}

fn invalid() -> io::Error {
    io::Error::new(ErrorKind::InvalidData, "下载路径或章节清单无效")
}

fn segments(comic: &ComicId, chapter: &ChapterId) -> [String; 3] {
    [&comic.source_id.0, &comic.raw_id, &chapter.0].map(|id| {
        // 128 bits per component keeps even URL-sized IDs short on Windows.
        content_hash_hex(id.as_bytes())[..32].to_owned()
    })
}

fn regular_non_empty(path: &Path) -> io::Result<bool> {
    match path.symlink_metadata() {
        Ok(m) if m.is_file() && path.canonicalize()? == path => Ok(m.len() > 0),
        Ok(_) => Err(invalid()),
        Err(e) if e.kind() == ErrorKind::NotFound => Ok(false),
        Err(e) => Err(e),
    }
}

fn matches_hash(path: &Path, hash: &str) -> io::Result<bool> {
    if hash.is_empty() || !regular_non_empty(path)? {
        return Ok(false);
    }
    file_matches_hash(path, hash)
}

fn write_download(dir: &Path, name: &str, bytes: &[u8]) -> io::Result<()> {
    // Older downloads can leave this staging name behind. Unlink it without
    // opening or truncating it, even if it is a link.
    if let Err(e) = fs::remove_file(dir.join(format!("{name}.part")))
        && e.kind() != ErrorKind::NotFound
    {
        return Err(e);
    }
    write_atomic(&dir.join(name), bytes, WriteMode::ReplaceSynced)
}

fn page_name(index: usize, extension: &str) -> String {
    format!("{:04}.{extension}", index + 1)
}

fn valid_name(index: usize, name: &str) -> bool {
    name.rsplit_once('.').is_some_and(|(_, ext)| {
        (ext == "img" || IMAGE_EXTENSIONS.contains(&ext)) && name == page_name(index, ext)
    })
}

impl DownloadStore {
    pub fn open(root: &Path) -> io::Result<Self> {
        fs::create_dir_all(root)?;
        let parent = root.parent().ok_or_else(invalid)?.canonicalize()?;
        if root.file_name().is_none() || !root.symlink_metadata()?.is_dir() {
            return Err(invalid());
        }
        // NTFS may return a different spelling of the final component.
        let root = root.canonicalize()?;
        if root.parent() != Some(parent.as_path()) {
            return Err(invalid());
        }
        Ok(Self { root })
    }

    pub fn chapter_dir(&self, comic: &ComicId, chapter: &ChapterId) -> PathBuf {
        self.root
            .join(segments(comic, chapter).iter().collect::<PathBuf>())
    }

    // Validate every ancestor before descending or creating children. Reject
    // junctions and aliases, even those pointing to another chapter in the root.
    fn directory(&self, task: &DownloadTask, create: bool) -> io::Result<Option<PathBuf>> {
        let expected = self.chapter_dir(&task.comic_id, &task.chapter_id);
        if Path::new(&task.local_dir) != expected || self.root.canonicalize()? != self.root {
            return Err(invalid());
        }
        let mut path = self.root.clone();
        for part in segments(&task.comic_id, &task.chapter_id) {
            path.push(part);
            if create
                && let Err(e) = fs::create_dir(&path)
                && e.kind() != ErrorKind::AlreadyExists
            {
                return Err(e);
            }
            match path.symlink_metadata() {
                Ok(m) if m.is_dir() && path.canonicalize()? == path => {}
                Ok(_) => return Err(invalid()),
                Err(e) if !create && e.kind() == ErrorKind::NotFound => return Ok(None),
                Err(e) => return Err(e),
            }
        }
        Ok(Some(path))
    }

    pub fn checked_dir(&self, task: &DownloadTask) -> io::Result<PathBuf> {
        self.directory(task, false)?.ok_or_else(invalid)
    }

    fn read_manifest(dir: &Path, task: &DownloadTask) -> io::Result<Option<ChapterFiles>> {
        let path = dir.join(MANIFEST);
        if !regular_non_empty(&path)? {
            return Ok(None);
        }
        let bytes = fs::read(path)?;
        let Ok(files) = serde_json::from_slice::<ChapterFiles>(&bytes) else {
            return Ok(None);
        };
        Ok((files.comic_id == task.comic_id
            && files.chapter_id == task.chapter_id
            && files
                .pages
                .iter()
                .enumerate()
                .all(|(i, name)| valid_name(i, name)))
        .then_some(files))
    }

    pub fn pages(&self, task: &DownloadTask) -> io::Result<Vec<PageRef>> {
        self.completed_chapter(task).map(|(_, pages)| pages)
    }

    fn completed_manifest(&self, task: &DownloadTask) -> io::Result<(PathBuf, ChapterFiles)> {
        if task.status != DownloadStatus::Completed
            || task.total_pages == 0
            || task.completed_pages != task.total_pages
        {
            return Err(invalid());
        }
        let dir = self.checked_dir(task)?;
        let files = Self::read_manifest(&dir, task)?
            .filter(|m| {
                m.completed
                    && m.pages.len() == task.total_pages
                    && m.hashes.len() == task.total_pages
                    && m.hashes
                        .iter()
                        .all(|hash| blake3::Hash::from_hex(hash).is_ok())
            })
            .ok_or_else(invalid)?;
        Ok((dir, files))
    }

    /// Check availability for listings. Reading still requires full hash verification.
    pub fn completed_chapter_fast(&self, task: &DownloadTask) -> io::Result<Chapter> {
        let (dir, files) = self.completed_manifest(task)?;
        for name in &files.pages {
            if !regular_non_empty(&dir.join(name))? {
                return Err(invalid());
            }
        }
        Ok(files.chapter())
    }

    pub fn completed_chapter(&self, task: &DownloadTask) -> io::Result<(Chapter, Vec<PageRef>)> {
        let (dir, files) = self.completed_manifest(task)?;
        let pages = files
            .pages
            .iter()
            .enumerate()
            .map(|(index, name)| {
                let path = dir.join(name);
                if !matches_hash(&path, &files.hashes[index])? {
                    return Err(invalid());
                }
                Ok(PageRef {
                    index,
                    location: PageLocation::LocalFile {
                        path: path.to_string_lossy().into_owned(),
                    },
                    width: None,
                    height: None,
                })
            })
            .collect::<io::Result<_>>()?;
        Ok((files.chapter(), pages))
    }

    fn manifest(dir: &Path, task: &DownloadTask) -> io::Result<ChapterFiles> {
        Ok(
            Self::read_manifest(dir, task)?.unwrap_or_else(|| ChapterFiles {
                comic_id: task.comic_id.clone(),
                chapter_id: task.chapter_id.clone(),
                comic_title: task.comic_title.clone(),
                chapter_title: task.chapter_title.clone(),
                chapter_order: None,
                chapter_group: None,
                source_epoch: None,
                pages: vec![],
                page_sources: vec![],
                hashes: vec![],
                completed: false,
            }),
        )
    }

    /// Save source metadata even if the queue is paused before loading the page list.
    pub fn record_chapter(&self, task: &DownloadTask, chapter: &Chapter) -> io::Result<()> {
        if chapter.id != task.chapter_id {
            return Err(invalid());
        }
        let dir = self.directory(task, true)?.ok_or_else(invalid)?;
        let mut files = Self::manifest(&dir, task)?;
        files.chapter_title.clone_from(&chapter.title);
        files.chapter_order = Some(chapter.order);
        files.chapter_group.clone_from(&chapter.group);
        files.commit(&dir)
    }

    pub fn prepare(&self, task: &mut DownloadTask, pages: &[PageRef]) -> io::Result<ChapterFiles> {
        self.prepare_for_epoch(task, pages, None)
    }

    /// Partial downloads may only resume across matching source generations.
    pub fn prepare_for_epoch(
        &self,
        task: &mut DownloadTask,
        pages: &[PageRef],
        source_epoch: Option<i64>,
    ) -> io::Result<ChapterFiles> {
        if pages.is_empty() {
            return Err(invalid());
        }
        let dir = self.directory(task, true)?.ok_or_else(invalid)?;
        let mut files = Self::manifest(&dir, task)?;
        let epoch_changed = source_epoch.is_some() && files.source_epoch != source_epoch;
        if files.pages.len() != pages.len() {
            files.pages = (0..pages.len()).map(|i| page_name(i, "img")).collect();
            files.hashes.clear();
        } else if epoch_changed && !files.completed {
            files.hashes.clear();
        }
        files.hashes.resize(pages.len(), String::new());
        files.page_sources.resize(pages.len(), String::new());
        let mut completed = 0;
        for (i, page) in pages.iter().enumerate() {
            let PageLocation::RemoteUrl { source_id, url } = &page.location else {
                return Err(invalid());
            };
            if source_id != &task.comic_id.source_id || url.is_empty() {
                return Err(invalid());
            }
            let source = content_hash_hex(url.as_bytes());
            let hash = &mut files.hashes[i];
            if files.page_sources[i] == source && matches_hash(&dir.join(&files.pages[i]), hash)? {
                completed += 1;
            } else {
                hash.clear();
            }
            files.page_sources[i] = source;
        }
        // A previously complete manifest can become partial during verification.
        if completed != pages.len() {
            if epoch_changed {
                files.hashes.fill(String::new());
                completed = 0;
            }
            files.source_epoch = source_epoch;
        }
        files.commit(&dir)?;
        task.total_pages = pages.len();
        task.completed_pages = completed;
        Ok(files)
    }

    pub fn save_page(
        &self,
        task: &DownloadTask,
        files: &mut ChapterFiles,
        index: usize,
        bytes: &[u8],
    ) -> io::Result<()> {
        if bytes.is_empty()
            || files.comic_id != task.comic_id
            || files.chapter_id != task.chapter_id
            || index >= files.pages.len()
            || files.hashes.len() != files.pages.len()
            || files.has_page(index)
        {
            return Err(invalid());
        }
        let dir = self.checked_dir(task)?;
        let name = page_name(index, image_extension(bytes, None));
        write_download(&dir, &name, bytes)?;
        let mut next = files.clone();
        next.pages[index] = name;
        next.hashes[index] = content_hash_hex(bytes);
        next.commit(&dir)?;
        *files = next;
        Ok(())
    }

    pub fn remove(&self, task: &DownloadTask) -> io::Result<()> {
        if let Some(dir) = self.directory(task, false)? {
            fs::remove_dir_all(dir)?;
        }
        Ok(())
    }
}

impl ChapterFiles {
    fn commit(&mut self, dir: &Path) -> io::Result<()> {
        self.completed = !self.pages.is_empty()
            && self.hashes.len() == self.pages.len()
            && self.hashes.iter().all(|h| !h.is_empty());
        write_download(
            dir,
            MANIFEST,
            &serde_json::to_vec(self).map_err(io::Error::other)?,
        )
    }
}
