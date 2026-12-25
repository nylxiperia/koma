use std::{
    fs::{self, File},
    io::{Cursor, Write},
    path::Path,
};

use image::{ImageFormat, Rgb, RgbImage};
use koma_core::{ChapterId, ComicId, PageLocation, SourceId};
use koma_storage::{
    LocalPageReader, StorageError, content_hash_hex, is_supported_archive, is_supported_image,
    load_chapter_pages, load_comic_detail, read_page_bytes, scan_roots,
};
use sevenz_rust2::{ArchiveEntry, ArchiveWriter, SourceReader};
use zip::{ZipWriter, write::SimpleFileOptions};

type TestResult = Result<(), Box<dyn std::error::Error>>;

fn encode(format: ImageFormat, color: [u8; 3]) -> image::ImageResult<Vec<u8>> {
    let mut output = Cursor::new(Vec::new());
    RgbImage::from_pixel(8, 8, Rgb(color)).write_to(&mut output, format)?;
    Ok(output.into_inner())
}

fn zip(path: &Path, entries: &[(&str, &[u8])]) -> TestResult {
    let mut writer = ZipWriter::new(File::create(path)?);
    for &(name, bytes) in entries {
        writer.start_file(name, SimpleFileOptions::default())?;
        writer.write_all(bytes)?;
    }
    writer.finish()?;
    Ok(())
}

fn solid(path: &Path, entries: &[(&str, &[u8])]) -> TestResult {
    let mut writer = ArchiveWriter::create(path)?;
    writer.push_archive_entries(
        entries
            .iter()
            .map(|(name, _)| ArchiveEntry::new_file(name))
            .collect(),
        entries
            .iter()
            .map(|&(_, bytes)| SourceReader::new(bytes))
            .collect(),
    )?;
    writer.finish()?;
    assert!(sevenz_rust2::Archive::open(path)?.is_solid);
    Ok(())
}

fn root(path: &Path) -> String {
    path.to_string_lossy().into_owned()
}

#[test]
fn extension_filters_and_hash() {
    for ext in ["jpg", "JPEG", "pNg", "WebP", "AVIF", "jxl", "GIF", "bmp"] {
        assert!(is_supported_image(&format!("page.1.{ext}")));
    }
    for name in [
        "n.jpg.txt",
        "x.tiff",
        "png",
        ".a.png",
        r"a\.x\b.jpg",
        "__MACOSX/p.png",
    ] {
        assert!(!is_supported_image(name));
    }
    for ext in ["Zip", "CBZ", "7Z", "cb7"] {
        assert!(is_supported_archive(&format!("book.{ext}")));
    }
    assert!(!is_supported_archive("book.rar"));
    assert_eq!(
        content_hash_hex(b"abc"),
        "6437b3ac38465133ffb63b75273a8db548c558465d79db03fd359c6cd5bd9d85"
    );
}

#[test]
fn folder_pages_and_canonical_deduplication() -> TestResult {
    let tmp = tempfile::tempdir()?;
    let dir = tmp.path().join("Book.2");
    fs::create_dir(&dir)?;
    let png = encode(ImageFormat::Png, [255, 0, 0])?;
    let jpg = encode(ImageFormat::Jpeg, [0, 0, 255])?;
    fs::write(dir.join("page_10.JPEG"), &jpg)?;
    fs::write(dir.join("page_2.pNg"), &png)?;
    fs::write(dir.join(".cover.jpg"), &jpg)?;
    fs::write(dir.join("notes.txt"), b"text")?;
    let comics = scan_roots(&[root(&dir), root(&dir.join(".")), root(tmp.path())]);
    assert_eq!(comics.len(), 1);
    let comic = &comics[0];
    assert_eq!(comic.id.source_id, SourceId::local());
    assert_eq!(comic.id.raw_id, root(&dir.canonicalize()?));
    assert_eq!(comic.title, "Book.2");
    assert_eq!(comic.subtitle.as_deref(), Some("2 页"));
    let detail = load_comic_detail(&comic.id)?;
    assert_eq!(&detail.summary, comic);
    assert_eq!(detail.chapters.len(), 1);
    let pages = load_chapter_pages(&comic.id, &detail.chapters[0].id)?;
    assert_eq!(pages.len(), 2);
    assert_eq!(comic.cover.as_ref(), Some(&pages[0].location));
    assert!(matches!(pages[0].location, PageLocation::LocalFile { .. }));
    for (i, bytes) in [png, jpg].iter().enumerate() {
        assert_eq!(pages[i].index, i);
        assert_eq!(&read_page_bytes(&pages[i].location)?, bytes);
    }
    assert!(load_chapter_pages(&comic.id, &ChapterId("../other".into())).is_err());
    Ok(())
}

#[test]
fn direct_pages_precede_child_chapters() -> TestResult {
    let tmp = tempfile::tempdir()?;
    let dir = tmp.path().join("Series");
    fs::create_dir_all(dir.join("第10话"))?;
    let png = encode(ImageFormat::Png, [1, 2, 3])?;
    let jpeg = encode(ImageFormat::Jpeg, [4, 5, 6])?;
    fs::write(dir.join("intro.png"), &png)?;
    fs::write(dir.join("第10话/01.jpeg"), &jpeg)?;
    zip(
        &dir.join("第2话.ZIP"),
        &[("a.jpeg", &jpeg), ("b.png", &png)],
    )?;
    let comics = scan_roots(&[root(&dir)]);
    assert_eq!(comics.len(), 1);
    let detail = load_comic_detail(&comics[0].id)?;
    assert_eq!(detail.summary, comics[0]);
    assert_eq!(detail.summary.subtitle.as_deref(), Some("3 话"));
    assert_eq!(detail.chapters.len(), 3);
    for (i, (name, count, first)) in [
        ("Series", 1, &png),
        ("第2话", 2, &jpeg),
        ("第10话", 1, &jpeg),
    ]
    .into_iter()
    .enumerate()
    {
        let chapter = &detail.chapters[i];
        assert_eq!(chapter.title, name);
        assert_eq!(chapter.order, i);
        assert_eq!(chapter.page_count, Some(count));
        assert!(chapter.is_downloaded);
        let pages = load_chapter_pages(&detail.summary.id, &chapter.id)?;
        assert_eq!(pages.len(), count);
        assert_eq!(&read_page_bytes(&pages[0].location)?, first);
    }
    assert_eq!(
        read_page_bytes(detail.summary.cover.as_ref().ok_or("missing cover")?)?,
        png
    );
    Ok(())
}

#[test]
fn library_skips_broken_and_hidden_children() -> TestResult {
    let tmp = tempfile::tempdir()?;
    let dir = tmp.path();
    let png = encode(ImageFormat::Png, [255, 0, 0])?;
    for name in ["Book10/ch10", "Book10/ch2", "book1", ".hidden", "__MACOSX"] {
        fs::create_dir_all(dir.join(name))?;
        fs::write(dir.join(name).join("1.png"), &png)?;
    }
    fs::create_dir(dir.join("empty"))?;
    fs::write(dir.join("corrupt.cbz"), b"corrupt")?;
    zip(&dir.join("empty.zip"), &[("info.txt", b"notes")])?;
    zip(&dir.join("Book2.CBZ"), &[("1.png", &png)])?;
    solid(&dir.join("Book3.CB7"), &[("1.png", &png), ("2.png", &png)])?;
    let comics = scan_roots(&[
        root(dir),
        root(&dir.join("missing")),
        root(&dir.join("Book2.CBZ")),
        root(&dir.join("corrupt.cbz")),
    ]);
    assert_eq!(
        comics.iter().map(|c| c.title.as_str()).collect::<Vec<_>>(),
        ["book1", "Book2", "Book3", "Book10"]
    );
    let detail = load_comic_detail(&comics[3].id)?;
    assert_eq!(detail.summary.subtitle.as_deref(), Some("2 话"));
    assert_eq!(detail.chapters[0].title, "ch2");
    assert_eq!(detail.chapters[1].title, "ch10");
    assert_eq!(
        detail.summary.cover.as_ref(),
        Some(&load_chapter_pages(&comics[3].id, &detail.chapters[0].id)?[0].location)
    );
    Ok(())
}

#[test]
fn archives_are_single_chapters_with_exact_page_bytes() -> TestResult {
    let tmp = tempfile::tempdir()?;
    let png = encode(ImageFormat::Png, [17, 22, 0])?;
    let jpeg = encode(ImageFormat::Jpeg, [190, 12, 94])?;
    let entries: &[(&str, &[u8])] = &[
        ("中文/page10.jpeg", &jpeg),
        ("__MACOSX/1.png", &png),
        ("1/.hidden.png", &png),
        (".folder/1.jpg", &jpeg),
        ("中文/page2.PNG", &png),
        ("notes.txt", b"notes"),
    ];
    for ext in ["cbz", "7z"] {
        let path = tmp.path().join(format!("Book.{ext}"));
        if ext == "cbz" {
            zip(&path, entries)?;
        } else {
            solid(&path, entries)?;
        }
        let comics = scan_roots(&[root(&path)]);
        assert_eq!(comics.len(), 1);
        let comic = &comics[0];
        assert_eq!(comic.title, "Book");
        assert_eq!(comic.subtitle.as_deref(), Some("2 页"));
        let detail = load_comic_detail(&comic.id)?;
        assert_eq!(&detail.summary, comic);
        assert_eq!(detail.chapters.len(), 1);
        let chapter = &detail.chapters[0];
        assert_eq!(chapter.id.0, "default");
        assert_eq!(chapter.title, comic.title);
        assert_eq!(chapter.page_count, Some(2));
        assert!(chapter.is_downloaded);
        let pages = load_chapter_pages(&comic.id, &chapter.id)?;
        assert_eq!(pages.len(), 2);
        assert_eq!(comic.cover.as_ref(), Some(&pages[0].location));
        assert!(
            matches!(&pages[0].location, PageLocation::ArchiveEntry {entry_name, ..}
            if entry_name == "中文/page2.PNG")
        );
        for (i, bytes) in [&png, &jpeg].into_iter().enumerate() {
            assert_eq!(pages[i].index, i);
            assert_eq!(&read_page_bytes(&pages[i].location)?, bytes);
        }
    }
    assert_eq!(fs::read_dir(tmp.path())?.count(), 2);
    Ok(())
}

#[test]
fn zip_listing_and_other_pages_survive_a_bad_entry_crc() -> TestResult {
    let tmp = tempfile::tempdir()?;
    let path = tmp.path().join("damaged.cbz");
    let png = encode(ImageFormat::Png, [12, 34, 56])?;
    let jpg = encode(ImageFormat::Jpeg, [65, 43, 21])?;
    let mut writer = ZipWriter::new(Cursor::new(Vec::new()));
    let options = SimpleFileOptions::default().compression_method(zip::CompressionMethod::Stored);
    writer.start_file("1.png", options)?;
    writer.write_all(&png)?;
    writer.start_file("2.jpg", options)?;
    writer.write_all(&jpg)?;
    let mut bytes = writer.finish()?.into_inner();
    let offset = bytes
        .windows(png.len())
        .position(|part| part == png)
        .ok_or("no PNG")?;
    bytes[offset] ^= 1;
    fs::write(&path, bytes)?;

    let comics = scan_roots(&[root(&path)]);
    assert_eq!(comics.len(), 1);
    let pages = load_chapter_pages(&comics[0].id, &ChapterId("default".into()))?;
    assert_eq!(pages.len(), 2);
    assert_eq!(read_page_bytes(&pages[1].location)?, jpg);
    assert!(read_page_bytes(&pages[0].location).is_err());
    Ok(())
}

#[test]
fn non_solid_seven_zip_supports_random_access() -> TestResult {
    let tmp = tempfile::tempdir()?;
    let path = tmp.path().join("pages.7z");
    let png = encode(ImageFormat::Png, [0, 255, 0])?;
    let jpeg = encode(ImageFormat::Jpeg, [0, 0, 255])?;
    let mut writer = ArchiveWriter::create(&path)?;
    writer.push_archive_entry(ArchiveEntry::new_file("2.png"), Some(png.as_slice()))?;
    writer.push_archive_entry(ArchiveEntry::new_file("1.jpg"), Some(jpeg.as_slice()))?;
    writer.finish()?;
    assert!(!sevenz_rust2::Archive::open(&path)?.is_solid);
    let comics = scan_roots(&[root(&path)]);
    let pages = load_chapter_pages(&comics[0].id, &ChapterId("default".into()))?;
    let reader = LocalPageReader::new();
    assert_eq!(reader.read_page_bytes(&pages[0].location)?, jpeg);
    assert_eq!(reader.read_page_bytes(&pages[1].location)?, png);
    Ok(())
}

#[test]
fn solid_reader_continues_seeks_and_switches_archives() -> TestResult {
    let tmp = tempfile::tempdir()?;
    let a = encode(ImageFormat::Png, [255, 0, 0])?;
    let b = encode(ImageFormat::Png, [0, 255, 0])?;
    let reader = LocalPageReader::with_budget_bytes(a.len().max(b.len()));
    for (book, first, second) in [("a.7z", &a, &b), ("b.cb7", &b, &a)] {
        let path = tmp.path().join(book);
        solid(
            &path,
            &[
                ("1.png", first),
                ("skip.txt", b"text"),
                ("2.png", second),
                ("3.png", first),
            ],
        )?;
        let page = |index| PageLocation::ArchiveEntry {
            archive_path: root(&path),
            entry_name: format!("{index}.png"),
        };
        for (i, expected) in [(1, first), (2, second), (2, second), (3, first), (1, first)] {
            assert_eq!(&reader.clone().read_page_bytes(&page(i))?, expected);
        }
        assert!(reader.read_page_bytes(&page(4)).is_err());
    }
    Ok(())
}

#[test]
fn rejects_remote_locations_and_invalid_comics() -> TestResult {
    let remote = SourceId("remote".into());
    let location = PageLocation::RemoteUrl {
        source_id: remote.clone(),
        url: "https://example.org".into(),
    };
    assert!(matches!(
        read_page_bytes(&location),
        Err(StorageError::UnsupportedLocation)
    ));
    let tmp = tempfile::tempdir()?;
    let path = tmp.path().join("broken.zip");
    fs::write(&path, b"broken")?;
    let mut id = ComicId {
        source_id: remote,
        raw_id: root(&path),
    };
    assert!(matches!(
        load_comic_detail(&id),
        Err(StorageError::InvalidComic(_))
    ));
    id.source_id = SourceId::local();
    assert!(matches!(
        load_comic_detail(&id),
        Err(StorageError::Archive { .. })
    ));
    Ok(())
}
