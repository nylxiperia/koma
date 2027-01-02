use koma_core::PageLocation;
use std::{
    io::{self, Write},
    path::Path,
};
use tempfile::NamedTempFile;

use crate::{StorageError, StorageResult};

pub fn content_hash_hex(bytes: &[u8]) -> String {
    blake3::hash(bytes).to_hex().to_string()
}

pub fn read_page_bytes(location: &PageLocation) -> StorageResult<Vec<u8>> {
    match location {
        PageLocation::LocalFile { path } => {
            let path = Path::new(path);
            std::fs::read(path).map_err(|err| StorageError::io(path, err))
        }
        PageLocation::RemoteUrl { .. } => Err(StorageError::UnsupportedLocation),
    }
}

pub(crate) fn file_matches_hash(path: &Path, hash: &str) -> io::Result<bool> {
    let mut hasher = blake3::Hasher::new();
    hasher.update_reader(std::fs::File::open(path)?)?;
    Ok(hasher.finalize().to_hex().as_str() == hash)
}

#[derive(Clone, Copy)]
pub(crate) enum WriteMode {
    ReplaceSynced,
    CreateSynced,
}

pub(crate) fn write_atomic(path: &Path, bytes: &[u8], mode: WriteMode) -> io::Result<()> {
    let parent = path.parent().ok_or(io::ErrorKind::InvalidInput)?;
    let mut temp = NamedTempFile::new_in(parent)?;
    temp.write_all(bytes)?;
    temp.as_file().sync_all()?;
    if matches!(mode, WriteMode::CreateSynced) {
        return temp.persist_noclobber(path).map(drop).map_err(|e| e.error);
    }

    match temp.persist(path) {
        Ok(_) => Ok(()),
        // A scanner can briefly hold the target open. Never unlink the old
        // version first, even when replacement fails twice.
        #[cfg(windows)]
        Err(e)
            if matches!(
                e.error.kind(),
                io::ErrorKind::PermissionDenied | io::ErrorKind::AlreadyExists
            ) || matches!(e.error.raw_os_error(), Some(32 | 33)) =>
        {
            std::thread::sleep(std::time::Duration::from_millis(10));
            e.file.persist(path).map(drop).map_err(|e| e.error)
        }
        Err(e) => Err(e.error),
    }
}

pub(crate) const IMAGE_EXTENSIONS: &[&str] =
    &["jpg", "jpeg", "png", "webp", "avif", "jxl", "gif", "bmp"];

fn is_avif_signature(bytes: &[u8]) -> bool {
    if bytes.len() < 12 || bytes.get(4..8) != Some(b"ftyp") {
        return false;
    }
    let major = &bytes[8..12];
    if matches!(major, b"avif" | b"avis") {
        return true;
    }
    if matches!(major, b"mif1" | b"msf1" | b"miaf") {
        let box_len = u32::from_be_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]) as usize;
        let header_end = if box_len >= 12 {
            box_len.min(bytes.len())
        } else {
            bytes.len().min(64)
        };
        if header_end >= 16 {
            return bytes[16..header_end]
                .as_chunks::<4>()
                .0
                .iter()
                .any(|brand| matches!(brand, b"avif" | b"avis"));
        }
    }
    false
}

fn is_jxl_signature(bytes: &[u8]) -> bool {
    bytes.starts_with(&[0xff, 0x0a])
        || bytes.starts_with(&[
            0x00, 0x00, 0x00, 0x0c, b'J', b'X', b'L', b' ', 0x0d, 0x0a, 0x87, 0x0a,
        ])
}

pub(crate) fn image_extension(bytes: &[u8], hint: Option<&str>) -> &'static str {
    if let Some(hint) = hint
        && let Some(ext) = IMAGE_EXTENSIONS
            .iter()
            .find(|ext| ext.eq_ignore_ascii_case(hint))
    {
        return ext;
    }
    if bytes.starts_with(b"\xff\xd8\xff") {
        "jpg"
    } else if bytes.starts_with(b"\x89PNG\r\n\x1a\n") {
        "png"
    } else if bytes.starts_with(b"RIFF") && bytes.get(8..12) == Some(b"WEBP") {
        "webp"
    } else if is_avif_signature(bytes) {
        "avif"
    } else if is_jxl_signature(bytes) {
        "jxl"
    } else if bytes.starts_with(b"GIF87a") || bytes.starts_with(b"GIF89a") {
        "gif"
    } else if bytes.starts_with(b"BM") {
        "bmp"
    } else {
        "img"
    }
}

pub(crate) fn image_stem(title: Option<&str>, page: Option<usize>, hash: &str) -> String {
    let title: String = title
        .unwrap_or_default()
        .chars()
        .take(64)
        .map(|c| {
            if c.is_control() || r#"<>:"/\|?*"#.contains(c) {
                '_'
            } else {
                c
            }
        })
        .collect();
    let title = title.trim_matches([' ', '.']);
    if title.is_empty() {
        return hash.to_owned();
    }
    // A Windows device name is reserved even if followed by a dot and more text.
    let reserved = title.split_once('.').is_some_and(|(base, _)| {
        let base = base.trim_end().to_ascii_uppercase();
        matches!(base.as_str(), "CON" | "PRN" | "AUX" | "NUL")
            || base
                .strip_prefix("COM")
                .or_else(|| base.strip_prefix("LPT"))
                .is_some_and(|n| {
                    matches!(
                        n,
                        "1" | "2" | "3" | "4" | "5" | "6" | "7" | "8" | "9" | "¹" | "²" | "³"
                    )
                })
    });
    let prefix = if reserved { "_" } else { "" };
    let page = page.map_or_default(|i| format!("-p{}", i.saturating_add(1)));
    format!("{prefix}{title}{page}-{}", &hash[..8])
}
