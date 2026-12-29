use super::*;
use koma_core::SourceId;

fn pages() -> Vec<PageRef> {
    (0..2)
        .map(|index| PageRef {
            index,
            location: PageLocation::RemoteUrl {
                source_id: SourceId("CON".into()),
                url: format!("https://demo/{index}"),
            },
            width: None,
            height: None,
        })
        .collect()
}

fn task(store: &DownloadStore) -> DownloadTask {
    let comic_id = ComicId {
        source_id: SourceId("CON".into()),
        raw_id: r"..\NUL/../C:\books:stream".into(),
    };
    let chapter_id = ChapterId("https://example.org/../?id=<bad>|*".repeat(200));
    DownloadTask {
        local_dir: store
            .chapter_dir(&comic_id, &chapter_id)
            .to_string_lossy()
            .into_owned(),
        comic_id,
        chapter_id,
        comic_title: "Book".into(),
        chapter_title: "Chapter".into(),
        total_pages: 2,
        completed_pages: 0,
        status: DownloadStatus::Downloading,
        error: None,
        updated_at_unix: 1,
    }
}

#[cfg(windows)]
#[test]
fn root_uses_the_existing_directory_casing() -> io::Result<()> {
    let temp = tempfile::tempdir()?;
    let actual = temp.path().join("DownLoads");
    fs::create_dir(&actual)?;
    let store = DownloadStore::open(&temp.path().join("downloads"))?;
    assert_eq!(store.root, actual.canonicalize()?);
    let mut row = task(&store);
    store.prepare(&mut row, &pages())?;
    store.checked_dir(&row)?;
    Ok(())
}

#[cfg(any(unix, windows))]
#[test]
fn root_cannot_be_a_link_even_to_a_sibling() -> io::Result<()> {
    let temp = tempfile::tempdir()?;
    let target = temp.path().join("real");
    let alias = temp.path().join("alias");
    fs::create_dir(&target)?;
    #[cfg(unix)]
    std::os::unix::fs::symlink(&target, &alias)?;
    #[cfg(windows)]
    if let Err(error) = std::os::windows::fs::symlink_dir(&target, &alias) {
        if error.raw_os_error() == Some(1314) {
            // Creating symlinks requires Developer Mode or elevated privileges.
            return Ok(());
        }
        return Err(error);
    }
    assert!(DownloadStore::open(&alias).is_err());
    Ok(())
}

#[test]
fn epoch_change_discards_only_partial_or_damaged_chapters() -> io::Result<()> {
    let temp = tempfile::tempdir()?;
    let store = DownloadStore::open(&temp.path().join("downloads"))?;
    let mut row = task(&store);
    let mut files = store.prepare(&mut row, &pages())?;
    store.save_page(&row, &mut files, 0, b"legacy")?;
    let dir = store.checked_dir(&row)?;
    let mut old: serde_json::Value = serde_json::from_slice(&fs::read(dir.join(MANIFEST))?)?;
    old.as_object_mut()
        .ok_or_else(invalid)?
        .remove("source_epoch");
    fs::write(dir.join(MANIFEST), serde_json::to_vec(&old)?)?;
    assert!(store.prepare(&mut row, &pages())?.has_page(0));
    let mut files = store.prepare_for_epoch(&mut row, &pages(), Some(1))?;
    assert!(!files.has_page(0));
    store.save_page(&row, &mut files, 0, b"generation one")?;
    assert!(
        store
            .prepare_for_epoch(&mut row, &pages(), Some(1))?
            .has_page(0)
    );
    let mut files = store.prepare_for_epoch(&mut row, &pages(), Some(2))?;
    assert_eq!(row.completed_pages, 0);
    assert_eq!(files.source_epoch, Some(2));
    assert!(!files.has_page(0));
    for i in 0..2 {
        store.save_page(&row, &mut files, i, b"generation two")?;
    }
    let files = store.prepare_for_epoch(&mut row, &pages(), Some(3))?;
    assert!(files.completed);
    assert_eq!(row.completed_pages, 2);
    fs::remove_file(dir.join(&files.pages[1]))?;
    let files = store.prepare_for_epoch(&mut row, &pages(), Some(3))?;
    assert_eq!(row.completed_pages, 0);
    assert!(!files.has_page(0));
    Ok(())
}

#[test]
fn failed_manifest_publication_keeps_task_and_files_retryable() -> io::Result<()> {
    let temp = tempfile::tempdir()?;
    let store = DownloadStore::open(&temp.path().join("downloads"))?;
    let mut row = task(&store);
    let mut files = store.prepare(&mut row, &pages())?;
    store.save_page(&row, &mut files, 0, b"first")?;
    let dir = store.checked_dir(&row)?;
    let before = fs::read(dir.join(MANIFEST))?;
    // A directory at the legacy staging name blocks only the manifest write.
    let blocker = dir.join("manifest.json.part");
    fs::create_dir(&blocker)?;
    let original = row.clone();
    assert!(store.prepare(&mut row, &pages()[..1]).is_err());
    assert_eq!(row, original);
    let bytes = b"\xff\xd8\xffsecond";
    assert!(store.save_page(&row, &mut files, 1, bytes).is_err());
    assert_eq!(fs::read(dir.join("0002.jpg"))?, bytes);
    assert_eq!(serde_json::to_vec(&files)?, before);
    assert_eq!(fs::read(dir.join(MANIFEST))?, before);
    fs::remove_dir(blocker)?;
    store.save_page(&row, &mut files, 1, bytes)?;
    assert!(store.prepare(&mut row, &pages())?.completed);
    assert_eq!(row.completed_pages, 2);
    Ok(())
}

#[test]
fn derived_paths_are_bounded_and_cannot_target_root_siblings_or_outside() -> io::Result<()> {
    let temp = tempfile::tempdir()?;
    let store = DownloadStore::open(&temp.path().join("downloads"))?;
    let mut row = task(&store);
    let dir = store.chapter_dir(&row.comic_id, &row.chapter_id);
    assert_eq!(Path::new(&row.local_dir), dir);
    let relative = dir.strip_prefix(&store.root).map_err(io::Error::other)?;
    assert_eq!(relative.components().count(), 3);
    for part in relative {
        let text = part.to_string_lossy();
        assert_eq!(text.len(), 32);
        assert!(text.bytes().all(|b| b.is_ascii_hexdigit()));
    }
    let sibling = store.chapter_dir(&row.comic_id, &ChapterId("other".into()));
    assert_ne!(sibling, dir);
    let outside = temp.path().join("outside");
    for path in [&outside, &sibling, &store.root] {
        fs::create_dir_all(path)?;
        fs::write(path.join("keep"), b"safe")?;
        row.local_dir = path.to_string_lossy().into_owned();
        assert!(store.checked_dir(&row).is_err());
        assert!(store.prepare(&mut row, &pages()).is_err());
        assert!(store.remove(&row).is_err());
        assert_eq!(fs::read(path.join("keep"))?, b"safe");
    }
    Ok(())
}

#[test]
fn atomic_replacement_and_manifest_validation() -> io::Result<()> {
    let temp = tempfile::tempdir()?;
    let store = DownloadStore::open(&temp.path().join("downloads"))?;
    let mut row = task(&store);
    let mut files = store.prepare(&mut row, &pages())?;
    let dir = store.checked_dir(&row)?;
    let outside = temp.path().join("other");
    fs::write(&outside, b"safe")?;
    fs::hard_link(&outside, dir.join("0001.jpg.part"))?;
    store.save_page(&row, &mut files, 0, b"\xff\xd8\xffjpeg")?;
    assert_eq!(fs::read(&outside)?, b"safe");
    store.save_page(&row, &mut files, 1, b"RIFF1234WEBP")?;
    fs::write(dir.join("0002.webp"), b"damaged")?;
    let mut resumed = store.prepare(&mut row, &pages())?;
    assert_eq!(row.completed_pages, 1);
    assert!(resumed.has_page(0));
    assert!(!resumed.has_page(1));
    store.save_page(&row, &mut resumed, 1, b"RIFF1234WEBP")?;
    assert_eq!(fs::read(dir.join("0002.webp"))?, b"RIFF1234WEBP");
    row.completed_pages = 2;
    row.status = DownloadStatus::Completed;
    assert_eq!(store.pages(&row)?.len(), 2);
    for name in [
        "../other",
        r"..\other",
        "0001.jpg:ads",
        "CON",
        "0002.webp",
        "/absolute.jpg",
    ] {
        resumed.pages[0] = name.into();
        resumed.commit(&dir)?;
        assert!(store.pages(&row).is_err());
    }
    resumed.pages[0] = "0001.jpg".into();
    resumed.chapter_id = ChapterId("other".into());
    resumed.commit(&dir)?;
    assert!(store.pages(&row).is_err());
    fs::write(dir.join(MANIFEST), b"{")?;
    assert!(store.pages(&row).is_err());
    store.remove(&row)?;
    assert!(!dir.exists());
    assert_eq!(fs::read(outside)?, b"safe");
    Ok(())
}

#[test]
fn completed_pages_require_all_hashes_and_matching_bytes() -> io::Result<()> {
    let temp = tempfile::tempdir()?;
    let store = DownloadStore::open(&temp.path().join("downloads"))?;
    let mut row = task(&store);
    let mut files = store.prepare(&mut row, &pages())?;
    for i in 0..2 {
        store.save_page(&row, &mut files, i, b"original")?;
    }
    row.status = DownloadStatus::Completed;
    row.completed_pages = 2;
    assert_eq!(store.pages(&row)?.len(), 2);
    let dir = store.checked_dir(&row)?;
    fs::write(dir.join(&files.pages[1]), b"x")?;
    assert_eq!(
        store.pages(&row).err().map(|e| e.kind()),
        Some(ErrorKind::InvalidData)
    );
    fs::write(dir.join(&files.pages[1]), b"original")?;
    for hashes in [
        vec![content_hash_hex(b"original"), String::new()],
        vec![content_hash_hex(b"original")],
        vec![],
    ] {
        files.hashes = hashes;
        fs::write(dir.join(MANIFEST), serde_json::to_vec(&files)?)?;
        assert!(store.pages(&row).is_err());
    }
    Ok(())
}

#[test]
fn resume_requires_same_count_and_source_at_each_index() -> io::Result<()> {
    let temp = tempfile::tempdir()?;
    let store = DownloadStore::open(&temp.path().join("downloads"))?;
    let mut row = task(&store);
    let mut current = pages();
    let mut files = store.prepare(&mut row, &current)?;
    for i in 0..2 {
        store.save_page(&row, &mut files, i, b"original")?;
    }
    if let PageLocation::RemoteUrl { url, .. } = &mut current[0].location {
        url.push_str("?v=2");
    }
    let mut files = store.prepare(&mut row, &current)?;
    assert_eq!(row.completed_pages, 1);
    assert!(!files.has_page(0));
    assert!(files.has_page(1));
    store.save_page(&row, &mut files, 0, b"replacement")?;
    assert!(store.prepare(&mut row, &current)?.has_page(0));
    assert!(!store.prepare(&mut row, &current[..1])?.has_page(0));
    Ok(())
}

#[cfg(unix)]
#[test]
fn ancestor_symlink_cannot_escape_the_download_root() -> io::Result<()> {
    let temp = tempfile::tempdir()?;
    let store = DownloadStore::open(&temp.path().join("downloads"))?;
    let mut row = task(&store);
    let outside = temp.path().join("other");
    fs::create_dir(&outside)?;
    let [source, _, _] = segments(&row.comic_id, &row.chapter_id);
    std::os::unix::fs::symlink(&outside, store.root.join(source))?;
    assert!(store.prepare(&mut row, &pages()).is_err());
    assert!(store.remove(&row).is_err());
    assert_eq!(fs::read_dir(outside)?.count(), 0);
    Ok(())
}

#[test]
fn fast_listing_checks_paths_manifest_and_presence_but_open_checks_bytes() -> io::Result<()> {
    let temp = tempfile::tempdir()?;
    let store = DownloadStore::open(&temp.path().join("downloads"))?;
    let mut row = task(&store);
    let mut files = store.prepare(&mut row, &pages())?;
    for i in 0..2 {
        store.save_page(&row, &mut files, i, b"original")?;
    }
    assert!(store.completed_chapter_fast(&row).is_err());
    row.status = DownloadStatus::Completed;
    assert!(store.completed_chapter_fast(&row).is_err());
    row.completed_pages = 2;
    assert_eq!(
        store.completed_chapter_fast(&row)?,
        store.completed_chapter(&row)?.0
    );
    let dir = store.checked_dir(&row)?;
    let page = dir.join(&files.pages[1]);
    fs::remove_file(&page)?;
    assert!(store.completed_chapter_fast(&row).is_err());
    fs::write(&page, [])?;
    assert!(store.completed_chapter_fast(&row).is_err());
    fs::write(&page, b"altered")?;
    assert!(store.completed_chapter_fast(&row).is_ok());
    assert!(store.pages(&row).is_err());
    let mut unsafe_row = row.clone();
    unsafe_row.local_dir = temp.path().to_string_lossy().into_owned();
    assert!(store.completed_chapter_fast(&unsafe_row).is_err());
    files.hashes.pop();
    fs::write(dir.join(MANIFEST), serde_json::to_vec(&files)?)?;
    assert!(store.completed_chapter_fast(&row).is_err());
    files.hashes.push(content_hash_hex(b"altered"));
    files.pages[0] = "../outside".into();
    files.commit(&dir)?;
    assert!(store.completed_chapter_fast(&row).is_err());
    Ok(())
}
