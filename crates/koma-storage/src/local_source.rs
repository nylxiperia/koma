//! Local library discovery. Scanning uses directory entries and archive metadata;
//! encoded page data is read only on demand.

use std::{
    collections::HashSet,
    fs,
    path::{Path, PathBuf},
};

use koma_core::{
    Chapter, ChapterId, ComicDetail, ComicId, ComicSummary, PageLocation, PageRef, SourceId,
};

use crate::{StorageError, StorageResult, archive, natural_cmp};

pub use crate::archive::LocalPageReader;

pub fn content_hash_hex(bytes: &[u8]) -> String {
    blake3::hash(bytes).to_hex().to_string()
}

fn hidden(name: &str) -> bool {
    name != "." && (name.starts_with('.') || name.eq_ignore_ascii_case("__MACOSX"))
}

pub fn is_supported_image(name: &str) -> bool {
    !name.split(['/', '\\']).any(hidden)
        && name.rsplit_once('.').is_some_and(|(_, ext)| {
            ["jpg", "jpeg", "png", "webp", "avif", "jxl", "gif", "bmp"]
                .iter()
                .any(|suffix| ext.eq_ignore_ascii_case(suffix))
        })
}

pub fn is_supported_archive(name: &str) -> bool {
    !name.split(['/', '\\']).any(hidden) && archive::Format::of(Path::new(name)).is_some()
}

/// Discover comics in each selected root. A folder with pages of its own is
/// one comic. Otherwise it is a library of immediate child comics.
pub fn scan_roots(roots: &[String]) -> Vec<ComicSummary> {
    let mut scanned = HashSet::new();
    let mut comics = HashSet::new();
    let mut summaries = Vec::new();
    let mut include = |path: &Path, listing: Listing| {
        let id = ComicId {
            source_id: SourceId::local(),
            raw_id: path.to_string_lossy().into_owned(),
        };
        if comics.insert(id.clone())
            && let Ok(detail) = listing.detail(id)
        {
            summaries.push(detail.summary);
        }
    };

    // Discovery is best-effort. A broken root or archive must not hide its siblings,
    // but failures are logged explicitly instead of being silently discarded.
    for root in roots {
        let path = match fs::canonicalize(root) {
            Ok(path) => path,
            Err(err) => {
                eprintln!("Skipping inaccessible library root '{root}': {err}");
                continue;
            }
        };
        if !scanned.insert(path.clone()) {
            continue;
        }
        let listing = match Listing::read(&path) {
            Ok(listing) => listing,
            Err(err) => {
                eprintln!(
                    "Skipping unreadable library root '{}': {err}",
                    path.display()
                );
                continue;
            }
        };
        if listing.images.is_empty() {
            for name in listing.children {
                let child = path.join(name);
                match Listing::read(&child) {
                    Ok(listing) => include(&child, listing),
                    Err(err) => {
                        eprintln!(
                            "Skipping unreadable library entry '{}': {err}",
                            child.display()
                        );
                    }
                }
            }
        } else {
            include(&path, listing);
        }
    }
    summaries.sort_unstable_by(|a, b| {
        natural_cmp(&a.title, &b.title).then_with(|| a.id.raw_id.cmp(&b.id.raw_id))
    });
    summaries
}

fn comic_path(id: &ComicId) -> StorageResult<&Path> {
    if id.source_id.0 != SourceId::LOCAL || id.raw_id.is_empty() {
        return Err(StorageError::InvalidComic(id.raw_id.clone()));
    }
    Ok(Path::new(&id.raw_id))
}

pub fn load_comic_detail(comic_id: &ComicId) -> StorageResult<ComicDetail> {
    Listing::read(comic_path(comic_id)?)?.detail(comic_id.clone())
}

pub fn load_chapter_pages(
    comic_id: &ComicId,
    chapter_id: &ChapterId,
) -> StorageResult<Vec<PageRef>> {
    let path = comic_path(comic_id)?;
    let invalid = || StorageError::InvalidChapter(chapter_id.0.clone());
    let mut listing = Listing::read(path)?;
    if chapter_id.0 != listing.root_id() {
        // Resolve only names actually found in the comic. Never join arbitrary
        // chapter IDs (absolute paths, parent components, etc.) onto its path.
        if !listing.children.contains(&chapter_id.0) {
            return Err(invalid());
        }
        listing = Listing::read(&path.join(&chapter_id.0))?;
    }
    if listing.images.is_empty() {
        return Err(invalid());
    }
    listing.images.sort_unstable_by(|a, b| natural_cmp(a, b));
    let base = listing.path;
    Ok(listing
        .images
        .into_iter()
        .enumerate()
        .map(|(index, name)| PageRef {
            index,
            location: location(&base, listing.archive, name),
            width: None,
            height: None,
        })
        .collect())
}

/// Read a single page without retaining state. Reuse a [`LocalPageReader`] for
/// sequential access to solid 7z archives.
pub fn read_page_bytes(location: &PageLocation) -> StorageResult<Vec<u8>> {
    LocalPageReader::with_budget_bytes(0).read_page_bytes(location)
}

fn location(path: &Path, archive: bool, name: String) -> PageLocation {
    if archive {
        PageLocation::ArchiveEntry {
            archive_path: path.to_string_lossy().into_owned(),
            entry_name: name,
        }
    } else {
        PageLocation::LocalFile {
            path: path.join(name).to_string_lossy().into_owned(),
        }
    }
}

#[derive(Default)]
struct Listing {
    path: PathBuf,
    archive: bool,
    images: Vec<String>,
    children: Vec<String>,
}

impl Listing {
    fn read(path: &Path) -> StorageResult<Self> {
        let mut listing = Self {
            path: path.to_owned(),
            ..Self::default()
        };
        let metadata = fs::metadata(path).map_err(|err| StorageError::io(path, err))?;
        if metadata.is_file()
            && path
                .file_name()
                .and_then(|s| s.to_str())
                .is_some_and(is_supported_archive)
        {
            listing.archive = true;
            listing.images = archive::image_names(path)?;
        } else if metadata.is_dir() {
            let entries = fs::read_dir(path).map_err(|err| StorageError::io(path, err))?;
            for entry in entries {
                let entry = entry.map_err(|err| StorageError::io(path, err))?;
                let Ok(name) = entry.file_name().into_string() else {
                    continue;
                };
                if hidden(&name) {
                    continue;
                }
                let kind = entry
                    .file_type()
                    .map_err(|err| StorageError::io(&entry.path(), err))?;
                if kind.is_file() && is_supported_image(&name) {
                    listing.images.push(name);
                } else if kind.is_dir() || (kind.is_file() && is_supported_archive(&name)) {
                    listing.children.push(name);
                }
            }
        } else {
            return Err(StorageError::InvalidComic(path.display().to_string()));
        }
        Ok(listing)
    }

    fn root_id(&self) -> &'static str {
        if self.archive { "default" } else { "." }
    }

    fn title(&self) -> String {
        let name = if self.archive {
            self.path.file_stem()
        } else {
            self.path.file_name()
        };
        name.unwrap_or(self.path.as_os_str())
            .to_string_lossy()
            .into_owned()
    }

    fn detail(mut self, id: ComicId) -> StorageResult<ComicDetail> {
        let mut chapters = Vec::new();
        let mut cover = None;
        let mut add = |chapter_id: &str, listing: &Self| {
            if listing.images.is_empty() {
                return;
            }
            if cover.is_none() {
                cover = listing
                    .images
                    .iter()
                    .min_by(|a, b| natural_cmp(a, b))
                    .map(|name| location(&listing.path, listing.archive, name.clone()));
            }
            chapters.push(Chapter {
                id: ChapterId(chapter_id.to_owned()),
                title: listing.title(),
                order: chapters.len(),
                page_count: Some(listing.images.len()),
                group: None,
                is_downloaded: true,
            });
        };

        // Direct pages always come first. The remaining chapter IDs are
        // relative filenames, including the suffix for child archives.
        add(self.root_id(), &self);
        self.children.sort_unstable_by(|a, b| natural_cmp(a, b));
        for name in &self.children {
            // Unreadable children are not chapters. An explicitly requested
            // chapter still reports its underlying I/O or archive error.
            if let Ok(child) = Self::read(&self.path.join(name)) {
                add(name, &child);
            }
        }

        let subtitle = match chapters.as_slice() {
            [] => return Err(StorageError::InvalidComic(id.raw_id)),
            [chapter] => format!("{} 页", chapter.page_count.unwrap_or_default()),
            _ => format!("{} 话", chapters.len()),
        };
        Ok(ComicDetail {
            summary: ComicSummary {
                id,
                title: self.title(),
                subtitle: Some(subtitle),
                cover,
                tags: Vec::new(),
            },
            description: None,
            authors: Vec::new(),
            chapters,
        })
    }
}
