use super::pipeline::{Fetches, receive};
use super::*;
use image::RgbaImage;
use koma_core::FavoriteImageId;
use koma_imaging::{DecodedImage, decode_bgra8};
use koma_storage::content_hash_hex;

impl MediaWindow {
    fn schedule(
        &mut self,
        kind: &Kind,
        mounted: &[&PageLocation],
        prefetch: &[&PageLocation],
    ) -> Vec<(PageLocation, bool)> {
        self.enqueue(kind, mounted, prefetch);
        self.take_jobs()
            .into_iter()
            .map(|job| (job.key.1, job.render))
            .collect()
    }

    fn next_thumbnail_jobs(&mut self) -> Vec<(PageLocation, bool)> {
        self.refill_drawer();
        self.take_jobs()
            .into_iter()
            .map(|job| (job.key.1, job.render))
            .collect()
    }
}

fn remote_kind(chapter: &str) -> Kind {
    Kind::Page(Some(Arc::new((
        ComicId {
            source_id: koma_core::SourceId("demo".into()),
            raw_id: "book".into(),
        },
        ChapterId(chapter.into()),
    ))))
}

#[test]
fn source_cooldown_skips_only_remote_prefetch() -> anyhow::Result<()> {
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
    let dir = tempfile::tempdir()?;
    let db = koma_storage::LibraryDb::open(dir.path().join("db"), dir.path().join("images"))?;
    let mut manager = SourceManager::new(db, &dir.path().join("sources"))?;
    let listener = manager
        .runtime
        .block_on(tokio::net::TcpListener::bind("127.0.0.1:0"))?;
    manager.use_loopback(listener.local_addr()?)?;
    let server = manager.runtime.spawn(async move {
        let (socket, _) = listener.accept().await?;
        let mut reader = BufReader::new(socket);
        let mut line = String::new();
        while reader.read_line(&mut line).await? != 0 && line != "\r\n" {
            line.clear();
        }
        reader
            .get_mut()
            .write_all(b"HTTP/1.1 429 Too Many Requests\r\nContent-Length: 0\r\n\r\n")
            .await
    });
    let script = dir.path().join("demo.js");
    std::fs::write(
        &script,
        r#"class Demo extends ComicSource {
            key="demo"
            name="Demo"
            version="1"
            async init() {
                const result = await Network.get("https://demo/");
                if (result.status !== 429) throw "expected 429";
            }
        }"#,
    )?;
    manager.change(crate::sources::Change::Import(script), 1, &HashSet::new())?;
    manager.runtime.block_on(server)??;
    let id = koma_core::SourceId("demo".into());
    assert!(manager.is_source_rate_limited(&id));
    let mut media = MediaWindow::new(16, Some(manager), None);
    let [visible, speculative] = ["visible", "later"].map(|url| PageLocation::RemoteUrl {
        source_id: id.clone(),
        url: url.into(),
    });
    let local = PageLocation::LocalFile {
        path: "local.png".into(),
    };
    let page = remote_kind("chapter");
    media.mount_window(page.clone(), &[&visible], &[&speculative, &local], drop);
    assert_eq!(
        media.schedule(&page, &[&visible], &[&speculative, &local]),
        [(visible, true), (local, false)]
    );
    assert!(!media.prefetched.contains(&speculative));
    Ok(())
}

#[test]
fn queue_promotes_pages_and_dispatches_visible_thumbnails_before_prefetch() {
    let mut media = MediaWindow::new(16, None, None);
    let [older, promoted, visible, overscan] = ["older", "page", "visible", "overscan"]
        .map(|path| PageLocation::LocalFile { path: path.into() });
    let page = Kind::Page(None);
    let thumb = Kind::PageThumb(None);
    media.mount_window(page.clone(), &[], &[&older, &promoted], drop);
    media.enqueue(&page, &[], &[&older, &promoted]);
    media.mount(thumb.clone(), &[&visible, &overscan], drop);
    media.thumb_visible = 1;
    media.enqueue(&thumb, &[&visible, &overscan], &[]);
    assert_eq!(
        media.pending.peek().map(|j| j.priority),
        Some(Priority::VisibleThumbOrCover)
    );
    media.mount_window(page.clone(), &[&promoted], &[&older], drop);
    media.enqueue(&page, &[&promoted], &[&older]);
    let jobs = media.take_jobs();
    assert_eq!(jobs.len(), 4);
    assert_eq!(jobs[0].priority, Priority::ActivePage);
    assert_eq!(jobs[0].key.1, promoted);
    assert!(jobs[0].render);
    assert_eq!(jobs[1].key.1, visible);
    assert_eq!(jobs[2].key.1, older);
    assert!(!jobs[2].render);
    assert_eq!(jobs[3].key.1, overscan);
    assert!(jobs[3].render);
    assert_eq!(jobs[3].priority, Priority::Prefetch);
    let active = media.loading[&(page.clone(), older.clone())].clone();
    assert!(!active.should_render());
    media.mount(page.clone(), &[&older], drop);
    media.enqueue(&page, &[&older], &[]);
    assert!(active.should_render() && !active.token.is_cancelled());
    assert!(media.pending.is_empty());
}

#[test]
fn saturated_drawer_defers_head_and_prefetch_reserves_visible_slot() {
    let mut media = MediaWindow::new(16, None, None);
    let locations =
        ["a", "b", "c", "d", "e"].map(|path| PageLocation::LocalFile { path: path.into() });
    let targets = locations.iter().collect::<Vec<_>>();
    let thumb = Kind::PageThumb(None);
    let page = Kind::Page(None);
    media.thumb_visible = 4;
    media.mount(thumb.clone(), &targets[..4], drop);
    media.enqueue(&thumb, &targets[..4], &[]);
    media.enqueue(&page, &[], &targets[4..]);
    let jobs = media.take_jobs();
    assert_eq!(jobs.len(), 4);
    assert_eq!(jobs[3].key.1, locations[4]);
    assert_eq!(media.pending.len(), 1);

    let mut media = MediaWindow::new(16, None, None);
    media.mount_window(page.clone(), &[], &targets[..4], drop);
    assert_eq!(media.schedule(&page, &[], &targets[..4]).len(), 3);
    media.mount_window(page.clone(), &targets[4..], &targets[..4], drop);
    assert_eq!(
        media.schedule(&page, &targets[4..], &targets[..4]),
        [(locations[4].clone(), true)]
    );
}

#[tokio::test]
async fn page_and_drawer_share_one_download_until_last_consumer_leaves() -> anyhow::Result<()> {
    let fetches = Fetches::default();
    let page = remote_kind("chapter");
    let Kind::Page(context) = &page else {
        unreachable!()
    };
    let thumb = Kind::PageThumb(context.clone());
    let location = PageLocation::RemoteUrl {
        source_id: koma_core::SourceId("demo".into()),
        url: "https://demo/page".into(),
    };
    let runtime = tokio::runtime::Handle::current();
    let calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let subscribe = |kind: &Kind| {
        let calls = calls.clone();
        let key = kind
            .disk_key(&location, 7)
            .ok_or_else(|| anyhow::anyhow!("missing key"))?;
        anyhow::Ok(fetches.subscribe(key, &runtime, async move {
            calls.fetch_add(1, AtomicOrdering::Relaxed);
            Ok(vec![1, 2, 3])
        }))
    };
    let first = subscribe(&page)?;
    let second = subscribe(&thumb)?;
    assert!(Arc::ptr_eq(&first, &second));
    drop(first);
    assert_eq!(
        receive(&second, &CancellationToken::new()).await,
        Some(Ok(Arc::from([1, 2, 3])))
    );
    assert_eq!(calls.load(AtomicOrdering::Relaxed), 1);
    Ok(())
}

#[tokio::test]
async fn unmount_cancels_fetch_and_releases_io_without_waiting_for_server() {
    let mut media = MediaWindow::new(16, None, None);
    let thumb = Kind::PageThumb(None);
    let pages =
        ["one", "two", "three", "four"].map(|path| PageLocation::LocalFile { path: path.into() });
    let targets = pages.iter().collect::<Vec<_>>();
    media.mount(thumb.clone(), &targets, drop);
    media.enqueue(&thumb, &targets, &[]);
    assert_eq!(media.take_jobs().len(), 3);
    assert_eq!(media.pending.len(), 1);
    let active = media.loading[&(thumb.clone(), pages[0].clone())].clone();
    let io = media.pipeline.limits.io.clone();
    let permits = io.clone();
    let flight = media.pipeline.fetches.subscribe(
        "one".into(),
        &tokio::runtime::Handle::current(),
        async move {
            let _permit = permits.acquire().await.map_err(|e| e.to_string())?;
            std::future::pending().await
        },
    );
    {
        let fetch = receive(&flight, &active.token);
        tokio::pin!(fetch);
        tokio::select! {
            biased;
            _ = &mut fetch => panic!("fetch completed before cancellation"),
            () = std::future::ready(()) => {}
        }
        tokio::task::yield_now().await;
        assert_eq!(io.available_permits(), 5);
        media.mount(thumb.clone(), &[], drop);
        assert!(active.token.is_cancelled());
        assert!(media.pending.is_empty());
        assert!(matches!(
            tokio::time::timeout(std::time::Duration::from_secs(1), fetch).await,
            Ok(None)
        ));
    }
    drop(flight);
    tokio::task::yield_now().await;
    assert_eq!(io.available_permits(), 6);
    media.mount(thumb.clone(), &[&pages[0]], drop);
    media.complete(
        thumb,
        pages[0].clone(),
        Some(RenderedPage::new(&sample_image())),
    );
    assert!(media.get_thumb(&pages[0]).is_none());
}

#[tokio::test]
async fn cancelled_cpu_waiter_never_decodes_or_populates_cache() -> anyhow::Result<()> {
    let dir = tempfile::tempdir()?;
    let path = dir.path().join("cover.png");
    RgbaImage::new(2, 2).save(&path)?;
    let location = PageLocation::LocalFile {
        path: path.to_string_lossy().into_owned(),
    };
    let mut media = MediaWindow::new(16, None, None);
    media.mount(Kind::Cover, &[&location], drop);
    media.enqueue(&Kind::Cover, &[&location], &[]);
    assert_eq!(media.take_jobs().len(), 1);
    let active = media.loading[&(Kind::Cover, location.clone())].clone();
    let pipeline = media.pipeline.clone();
    let limits = &pipeline.limits;
    let all_cpu = limits
        .cpu
        .acquire_many(limits.cpu.available_permits() as u32)
        .await?;
    let work = pipeline.load_job(&Kind::Cover, &location, &active);
    tokio::pin!(work);
    tokio::select! {
        biased;
        _ = &mut work => panic!("decoded without a CPU permit"),
        () = std::future::ready(()) => {}
    }
    assert_eq!(limits.io.available_permits(), 6);
    media.mount(Kind::Cover, &[], drop);
    assert!(active.token.is_cancelled());
    assert!(
        tokio::time::timeout(std::time::Duration::from_secs(1), work)
            .await?
            .is_none()
    );
    drop(all_cpu);
    assert!(
        pipeline
            .load_job(&Kind::Cover, &location, &active)
            .await
            .is_none()
    );
    assert_eq!(pipeline.covers.entry_count(), 0);
    Ok(())
}

#[test]
fn stale_covers_and_chapters_do_not_occupy_visible_slots() {
    let mut media = MediaWindow::new(16, None, None);
    let locations = (0..5)
        .map(|i| PageLocation::RemoteUrl {
            source_id: koma_core::SourceId("demo".into()),
            url: format!("https://demo/{i}"),
        })
        .collect::<Vec<_>>();
    let mounted = locations.iter().collect::<Vec<_>>();
    // Reuse identical URLs across cover/image hooks and chapters.
    for kind in [Kind::Cover, remote_kind("one"), remote_kind("two")] {
        media.mount(kind.clone(), &mounted, drop);
        let jobs = media.schedule(&kind, &mounted, &[]);
        assert_eq!(jobs.len(), 4);
        assert!(jobs.iter().all(|(_, render)| *render));
        assert_eq!(media.schedule(&kind, &mounted, &[]), []);
    }
    assert_eq!(media.loading.len(), 12);
    let kind = remote_kind("three");
    media.mount(kind.clone(), &mounted, drop);
    assert_eq!(media.schedule(&kind, &mounted, &[]), []);
    media.complete(Kind::Cover, locations[0].clone(), Some(Err("stale".into())));
    assert!(media.get(&locations[0]).is_none());
    assert_eq!(
        media.schedule(&kind, &mounted, &[]),
        [(locations[0].clone(), true)]
    );
}

#[test]
fn remote_prefetch_retains_bytes_across_unmount_and_back_navigation() -> anyhow::Result<()> {
    let mut media = MediaWindow::new(16, None, None);
    let kind = remote_kind("one");
    let location = PageLocation::RemoteUrl {
        source_id: koma_core::SourceId("demo".into()),
        url: "https://demo/page".into(),
    };
    let mut encoded = std::io::Cursor::new(Vec::new());
    RgbaImage::new(2, 2).write_to(&mut encoded, image::ImageFormat::Png)?;
    let bytes: Arc<[u8]> = encoded.get_ref().clone().into();
    let weak = Arc::downgrade(&bytes);
    let key = kind.cache_key(&location, 0);
    media
        .pipeline
        .pages
        .insert_with_source(key, Arc::new(decode_bgra8(&bytes)?), bytes);
    media.mount(kind.clone(), &[&location], drop);
    let result = media.pipeline.load(&kind, &location, true);
    media.complete(kind.clone(), location.clone(), result);
    let Some(Ok(page)) = media.get(&location) else {
        anyhow::bail!("missing page")
    };
    assert_eq!(
        page.source_bytes.as_deref(),
        Some(encoded.get_ref().as_slice())
    );
    media.mount(kind.clone(), &[], drop);
    assert!(weak.upgrade().is_some());
    assert_eq!(media.schedule(&kind, &[], &[&location]), []);
    media.mount(kind.clone(), &[&location], drop);
    assert_eq!(
        media.schedule(&kind, &[&location], &[]),
        [(location.clone(), true)]
    );
    let Some(Ok(back)) = media.pipeline.load(&kind, &location, true) else {
        anyhow::bail!("back navigation required a source manager")
    };
    assert!(
        back.source_bytes
            .is_some_and(|bytes| weak.ptr_eq(&Arc::downgrade(&bytes)))
    );
    Ok(())
}

#[test]
fn settings_change_invalidates_both_layers_for_only_one_source() -> anyhow::Result<()> {
    use koma_core::SourceStateStore;
    let dir = tempfile::tempdir()?;
    let db = koma_storage::LibraryDb::open(dir.path().join("db"), dir.path().join("gallery"))?;
    let manager = SourceManager::new(db.clone(), &dir.path().join("sources"))?;
    let disk = Arc::new(DiskCache::open(dir.path(), 4096)?);
    let media = MediaWindow::new(16, Some(manager), Some(disk.clone()));
    let mut encoded = std::io::Cursor::new(Vec::new());
    RgbaImage::new(2, 2).write_to(&mut encoded, image::ImageFormat::Png)?;
    let locations = ["demo", "other"].map(|id| PageLocation::RemoteUrl {
        source_id: koma_core::SourceId(id.into()),
        url: "https://demo/shared".into(),
    });
    for location in &locations {
        let key = Kind::Cover
            .disk_key(location, 0)
            .ok_or_else(|| anyhow::anyhow!("missing key"))?;
        disk.put(&key, encoded.get_ref())?;
        assert!(matches!(
            media.pipeline.load(&Kind::Cover, location, true),
            Some(Ok(_))
        ));
    }
    db.save_setting("demo", "quality", &true.into())?;
    assert!(matches!(
        media.pipeline.load(&Kind::Cover, &locations[0], true),
        Some(Err(_))
    ));
    disk.clear()?;
    assert!(matches!(
        media.pipeline.load(&Kind::Cover, &locations[1], true),
        Some(Ok(_))
    ));
    Ok(())
}

#[test]
fn disk_hits_warm_l1_for_pages_previews_and_covers_without_a_source() -> anyhow::Result<()> {
    let dir = tempfile::tempdir()?;
    let disk = Arc::new(DiskCache::open(dir.path(), 4096)?);
    let mut media = MediaWindow::new(16, None, Some(disk.clone()));
    let location = PageLocation::RemoteUrl {
        source_id: koma_core::SourceId("demo".into()),
        url: "https://demo/shared".into(),
    };
    let page = remote_kind("one");
    let Kind::Page(context) = &page else {
        unreachable!()
    };
    let thumb = Kind::PageThumb(context.clone());
    let mut encoded = std::io::Cursor::new(Vec::new());
    RgbaImage::new(2, 2).write_to(&mut encoded, image::ImageFormat::Png)?;
    let key = page
        .disk_key(&location, 0)
        .ok_or_else(|| anyhow::anyhow!("missing page key"))?;
    assert_ne!(page.disk_key(&location, 1).as_ref(), Some(&key));
    assert_eq!(thumb.disk_key(&location, 0).as_ref(), Some(&key));
    assert_ne!(
        remote_kind("two").disk_key(&location, 0).as_ref(),
        Some(&key)
    );
    disk.put(&key, encoded.get_ref())?;
    assert!(matches!(
        media.pipeline.load(&Kind::Cover, &location, true),
        Some(Err(_))
    ));
    disk.put(
        &Kind::Cover
            .disk_key(&location, 0)
            .ok_or_else(|| anyhow::anyhow!("missing cover key"))?,
        encoded.get_ref(),
    )?;
    gpui_platform::headless().run(move |cx| {
        media.reset(16, cx);
        let pipeline = &media.pipeline;
        for kind in [&thumb, &Kind::Cover, &page] {
            assert!(matches!(pipeline.load(kind, &location, true), Some(Ok(_))));
        }
        assert!(disk.clear().is_ok());
        media.mount(page.clone(), &[], drop);
        media.mount(page.clone(), &[&location], drop);
        let Some(Ok(back)) = media.pipeline.load(&page, &location, true) else {
            panic!("L1 miss without disk or network")
        };
        assert_eq!(
            back.source_bytes.as_deref(),
            Some(encoded.get_ref().as_slice())
        );
        cx.quit();
    });
    Ok(())
}

fn sample_image() -> DecodedImage {
    DecodedImage {
        width: 1,
        height: 1,
        bgra8: vec![10, 20, 30, 255],
    }
}

#[test]
fn stationary_drawer_refills_bounded_jobs_without_remounting() {
    let mut media = MediaWindow::new(16, None, None);
    let thumb = Kind::PageThumb(None);
    let pages = (0..9)
        .map(|i| PageLocation::LocalFile {
            path: format!("{i}.png"),
        })
        .collect::<Vec<_>>();
    let visible = pages.iter().collect::<Vec<_>>();
    media.mount(thumb.clone(), &visible, drop);
    media.thumb_order = pages.clone();
    let mut jobs = media.schedule(&thumb, &visible, &[]);
    assert_eq!(jobs.len(), 3);
    while let Some((location, _)) = jobs.pop() {
        media.complete(
            thumb.clone(),
            location,
            Some(RenderedPage::new(&sample_image())),
        );
        jobs.extend(media.next_thumbnail_jobs());
        assert_eq!(media.next_thumbnail_jobs(), []);
        assert!(jobs.len() <= 3);
    }
    assert!(
        pages
            .iter()
            .all(|p| matches!(media.get_thumb(p), Some(Ok(_))))
    );
}

#[test]
fn drawer_reuses_canvas_and_releases_only_its_own_textures() -> Result<(), String> {
    let mut media = MediaWindow::new(16, None, None);
    let page = remote_kind("one");
    let Kind::Page(context) = &page else {
        unreachable!()
    };
    let thumb = Kind::PageThumb(context.clone());
    let urls = [0, 1, 2, 3, 4].map(|i| PageLocation::RemoteUrl {
        source_id: koma_core::SourceId("demo".into()),
        url: format!("https://demo/{i}"),
    });
    let visible = urls.iter().collect::<Vec<_>>();
    media.mount(page.clone(), &visible[..1], drop);
    assert_eq!(media.schedule(&page, &visible[..1], &[]).len(), 1);
    media.mount(thumb.clone(), &visible, drop);
    // The pending canvas request takes one of the four slots.
    let jobs = media.schedule(&thumb, &visible, &[]);
    assert_eq!(jobs.len(), 3);
    assert_eq!(jobs[0], (urls[1].clone(), true));
    assert_eq!(media.loading.len(), 4);
    media.complete(
        page,
        urls[0].clone(),
        Some(RenderedPage::new(&sample_image())),
    );
    assert_eq!(media.schedule(&thumb, &visible, &[]), []);
    let main = media.get(&urls[0]).ok_or("missing canvas")?;
    assert!(std::ptr::eq(
        main,
        media.get_thumb(&urls[0]).ok_or("missing preview")?
    ));
    for location in &urls[1..4] {
        media.complete(
            thumb.clone(),
            location.clone(),
            Some(RenderedPage::new(&sample_image())),
        );
    }
    assert_eq!(
        media.schedule(&thumb, &visible, &[]),
        [(urls[4].clone(), true)]
    );
    let mut released = 0;
    media.mount(thumb.clone(), &visible[2..], |_| released += 1);
    assert_eq!(released, 1);
    media.mount(Kind::PageThumb(None), &[], |_| released += 1);
    assert_eq!(released, 3);
    media.complete(
        thumb,
        urls[4].clone(),
        Some(RenderedPage::new(&sample_image())),
    );
    assert!(media.thumb_mounted.is_empty());
    assert!(matches!(media.get(&urls[0]), Some(Ok(_))));
    Ok(())
}

#[test]
fn changing_sources_retires_thumbnail_jobs_and_drops_both_sets_of_tiles() {
    gpui_platform::headless().run(|cx| {
        let mut media = MediaWindow::new(16, None, None);
        let locations = ["main", "preview", "loading"]
            .map(|path| PageLocation::LocalFile { path: path.into() });
        let main = Kind::Page(None);
        let thumb = Kind::PageThumb(None);
        media.mount(main.clone(), &[&locations[0]], drop);
        media.mount(thumb.clone(), &[&locations[1], &locations[2]], drop);
        let mut tiles = Vec::new();
        for (kind, location) in [(main, &locations[0]), (thumb.clone(), &locations[1])] {
            let Ok(page) = RenderedPage::new(&sample_image()) else {
                panic!("invalid test image")
            };
            tiles.push(Arc::downgrade(&page.tiles[0]));
            media.complete(kind, location.clone(), Some(Ok(page)));
        }
        assert_eq!(media.schedule(&thumb, &[&locations[2]], &[]).len(), 1);
        let active = media.loading[&(thumb, locations[2].clone())].clone();
        media.set_sources(None, None, 16, cx);
        assert!(active.token.is_cancelled());
        assert!(tiles.iter().all(|tile| tile.upgrade().is_none()));
        assert!(media.mounted.is_empty() && media.thumb_mounted.is_empty());
        assert_eq!(media.retired_loads, 1);
        cx.quit();
    });
}

#[test]
fn thumbnail_uses_page_prefetch_without_consuming_it_or_sharing_cover_hook() {
    let media = MediaWindow::new(16, None, None);
    let page = remote_kind("one");
    let Kind::Page(context) = &page else {
        unreachable!()
    };
    let thumb = Kind::PageThumb(context.clone());
    let url = PageLocation::RemoteUrl {
        source_id: koma_core::SourceId("demo".into()),
        url: "https://demo/same".into(),
    };
    let pipeline = &media.pipeline;
    pipeline
        .covers
        .insert(Kind::Cover.cache_key(&url, 0), Arc::new(sample_image()));
    // No source is installed. A cover hit must not satisfy an image request.
    assert!(matches!(pipeline.load(&thumb, &url, true), Some(Err(_))));
    pipeline.pages.insert_with_source(
        page.cache_key(&url, 0),
        Arc::new(DecodedImage {
            width: 720,
            height: 360,
            bgra8: vec![0; 720 * 360 * 4],
        }),
        Arc::from([42]),
    );
    let Some(Ok(preview)) = pipeline.load(&thumb, &url, true) else {
        panic!("missing thumbnail")
    };
    assert_eq!((preview.width, preview.height), (360, 180));
    assert!(preview.source_bytes.is_none());
    assert!(pipeline.covers.get(&thumb.cache_key(&url, 0)).is_some());
    let Some(Ok(full)) = pipeline.load(&page, &url, true) else {
        panic!("lost page prefetch")
    };
    assert_eq!((full.width, full.height), (720, 360));
    assert_eq!(full.source_bytes.as_deref(), Some([42].as_slice()));
}

#[test]
fn preserves_bgra_bytes_and_rejects_short_buffers() -> Result<(), String> {
    let mut decoded = sample_image();
    let image = RenderedPage::new(&decoded)?;
    assert_eq!(image.tiles[0].as_bytes(0), Some(decoded.bgra8.as_slice()));
    decoded.width = 2;
    assert!(RenderedPage::new(&decoded).is_err());
    Ok(())
}

#[test]
fn tall_pages_preserve_every_row_in_texture_sized_tiles() -> Result<(), String> {
    let decoded = DecodedImage {
        width: 4,
        height: 20_000,
        bgra8: (0..20_000_u32)
            .flat_map(|row| row.to_le_bytes().repeat(4))
            .collect(),
    };
    let page = RenderedPage::new(&decoded)?;
    assert_eq!((page.width, page.height), (4, 20_000));
    let mut height = 0;
    for tile in page.tiles {
        let size = tile.size(0);
        assert_eq!(size.width.0, 4);
        assert!((1..=16_384).contains(&size.height.0));
        let next = height + size.height.0 as usize;
        assert_eq!(
            tile.as_bytes(0),
            Some(&decoded.bgra8[height * 16..next * 16])
        );
        height = next;
    }
    assert_eq!(height, 20_000);
    let wide = RenderedPage::new(&DecodedImage {
        width: 20_000,
        height: 4,
        ..decoded
    })?;
    assert_eq!((wide.width, wide.height), (16_384, 3));
    Ok(())
}

#[test]
fn replacement_invalidates_local_pixels_tiles_and_late_loads() -> anyhow::Result<()> {
    let mut media = MediaWindow::new(16, None, None);
    let dir = std::env::temp_dir().join(format!("koma-pixels-{}", std::process::id()));
    std::fs::create_dir(&dir)?;
    let path = dir.join("0001.png");
    let location = PageLocation::LocalFile {
        path: path.to_string_lossy().into_owned(),
    };
    let kind = Kind::Page(None);
    let write = |rgba| RgbaImage::from_pixel(1, 1, image::Rgba(rgba)).save(&path);
    write([255, 0, 0, 255])?;
    media.mount(kind.clone(), &[&location], drop);
    let first = media.pipeline.load(&kind, &location, true);
    media.complete(kind.clone(), location.clone(), first);
    assert!(matches!(media.get(&location), Some(Ok(_))));
    let thumb = Kind::PageThumb(None);
    let thumb_key = thumb.cache_key(&location, 0);
    media.mount(thumb.clone(), &[&location], drop);
    let preview = media.pipeline.load(&thumb, &location, true);
    media.complete(thumb.clone(), location.clone(), preview);
    assert!(matches!(
        media.thumb_mounted.get(&location),
        Some(Some(Ok(_)))
    ));
    assert!(media.pipeline.covers.get(&thumb_key).is_some());
    media.pipeline.load(&Kind::Cover, &location, false);
    let key = format!("local/{}", path.display());
    let old = media
        .pipeline
        .pages
        .get(&key)
        .ok_or_else(|| anyhow::anyhow!("missing pixels"))?;
    assert_eq!(old.bgra8, [0, 0, 255, 255]);
    assert!(media.pipeline.covers.get(&key).is_some());
    write([0, 0, 255, 255])?;
    assert_eq!(media.invalidate_local_dir(&dir).len(), 2);
    assert!(media.thumb_mounted.is_empty());
    assert!(media.pipeline.covers.get(&thumb_key).is_none());
    assert!(media.get(&location).is_none());
    assert!(media.pipeline.covers.get(&key).is_none());
    assert!(media.pipeline.pages.get(&key).is_none());
    media.mount(kind.clone(), &[&location], drop);
    assert_eq!(media.schedule(&kind, &[&location], &[]).len(), 1);
    let late = media.pipeline.load(&kind, &location, true);
    let new = media
        .pipeline
        .pages
        .get(&key)
        .ok_or_else(|| anyhow::anyhow!("missing updated pixels"))?;
    assert_ne!(old, new);
    assert_eq!(new.bgra8, [255, 0, 0, 255]);
    let other = PageLocation::LocalFile {
        path: dir.join("0002.png").to_string_lossy().into_owned(),
    };
    media.mount(thumb.clone(), &[&other], drop);
    assert_eq!(media.schedule(&thumb, &[&other], &[]).len(), 1);
    std::fs::remove_file(path)?;
    assert_eq!(media.invalidate_local_dir(&dir).len(), 0);
    let other_key = thumb.cache_key(&other, 0);
    media.pipeline.covers.insert(other_key.clone(), new.clone());
    media.complete(thumb, other, Some(RenderedPage::new(&new)));
    assert!(media.pipeline.covers.get(&other_key).is_none());
    media.mount(kind.clone(), &[&location], drop);
    media.pipeline.pages.insert(key.clone(), new);
    media.complete(kind.clone(), location.clone(), late);
    assert!(media.get(&location).is_none());
    assert!(media.pipeline.pages.get(&key).is_none());
    assert_eq!(media.schedule(&kind, &[&location], &[]).len(), 1);
    std::fs::remove_dir(dir)?;
    Ok(())
}

#[test]
fn prefetch_only_warms_cache_and_late_results_cannot_remount_pages() -> anyhow::Result<()> {
    let mut media = MediaWindow::new(16, None, None);
    let path = std::env::temp_dir().join(format!("koma-prefetch-{}.png", std::process::id()));
    RgbaImage::new(4, 4).save(&path)?;
    let location = PageLocation::LocalFile {
        path: path.to_string_lossy().into_owned(),
    };
    let result = media.pipeline.load(&Kind::Page(None), &location, false);
    std::fs::remove_file(path)?;
    assert!(result.is_none());
    assert_eq!(media.pipeline.pages.weighted_size(), 64);
    assert!(matches!(
        media.pipeline.load(&Kind::Page(None), &location, true),
        Some(Ok(RenderedPage {
            content_id: Some(_),
            ..
        }))
    ));
    media.complete(Kind::Page(None), location.clone(), result);
    assert!(media.mounted.is_empty());

    media.mount(Kind::Page(None), &[&location], drop);
    let result = media.pipeline.load(&Kind::Page(None), &location, true);
    media.complete(Kind::Page(None), location.clone(), result);
    assert!(matches!(media.get(&location), Some(Ok(_))));
    let mut released = 0;
    media.mount(Kind::Page(None), &[], |_| released += 1);
    assert_eq!(released, 1);
    assert!(media.mounted.is_empty());

    media.mount(Kind::Page(None), &[&location], drop);
    let result = media.pipeline.load(&Kind::Page(None), &location, true);
    assert!(matches!(result, Some(Ok(_))));
    media.mount(Kind::Page(None), &[], drop);
    media.complete(Kind::Page(None), location, result);
    assert!(media.mounted.is_empty());
    Ok(())
}

#[test]
fn unmounted_remote_page_serves_cached_thumbnail_without_refetching() -> anyhow::Result<()> {
    let mut media = MediaWindow::new(16, None, None);
    let kind = remote_kind("one");
    let thumb = match &kind {
        Kind::Page(context) => Kind::PageThumb(context.clone()),
        _ => unreachable!(),
    };
    let location = PageLocation::RemoteUrl {
        source_id: koma_core::SourceId("demo".into()),
        url: "https://demo/page".into(),
    };
    let mut encoded = std::io::Cursor::new(Vec::new());
    RgbaImage::new(2, 2).write_to(&mut encoded, image::ImageFormat::Png)?;
    let bytes: Arc<[u8]> = encoded.get_ref().clone().into();
    let expected_id = FavoriteImageId(content_hash_hex(&bytes));
    media.pipeline.pages.insert_with_source(
        kind.cache_key(&location, 0),
        Arc::new(decode_bgra8(&bytes)?),
        bytes,
    );
    media.mount(kind.clone(), &[&location], drop);
    let loaded = media.pipeline.load(&kind, &location, true);
    media.complete(kind.clone(), location.clone(), loaded);
    assert_eq!(
        media
            .get(&location)
            .and_then(|r| r.as_ref().ok())
            .and_then(|p| p.content_id.as_ref()),
        Some(&expected_id)
    );
    // Release the mounted texture while retaining the L1 page.
    media.mount(kind, &[], drop);
    assert!(media.get(&location).is_none());
    // No source manager is configured, so loading the thumbnail succeeds only via cache.
    media.mount(thumb.clone(), &[&location], drop);
    let preview = media.pipeline.load(&thumb, &location, true);
    media.complete(thumb, location.clone(), preview);
    assert!(matches!(media.get_thumb(&location), Some(Ok(_))));
    Ok(())
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
enum ProbePage {
    A = 0,
    B = 1,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
enum ProbeLane {
    Page = 0,
    Thumb = 1,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
enum ProbeOutcome {
    Ok,
    Err,
    CancelledOrPrefetchNone,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
enum ProbeAction {
    OpenDrawer,
    CloseDrawer,
    ViewAWithPrefetchB,
    ViewBWithPrefetchA,
    ViewAOnly,
    ViewBOnly,
    InvalidateA,
    Retry(ProbePage),
    NextFrame,
    Finish(ProbeLane, ProbePage, ProbeOutcome),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
enum SlotTag {
    Absent,
    None,
    Ok,
    Err,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
enum ThumbRecovery {
    None,
    OkNoStaleInFlight,
    OkWithStaleInFlight,
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
struct MediaStateKey {
    mounted: [SlotTag; 2],
    thumb_mounted: [SlotTag; 2],
    thumb_order: Vec<ProbePage>,
    refill_thumbs: bool,
    main_dirty: bool,
    prefetched: [bool; 2],
    cur_view: (Vec<ProbePage>, Vec<ProbePage>),
    invalidated: Vec<(ProbeLane, ProbePage)>,
    loading: Vec<(ProbeLane, ProbePage, bool, bool, bool, bool)>,
    pending: Vec<(u8, usize, ProbeLane, ProbePage, bool)>,
    thumb_recovery: [ThumbRecovery; 2],
    err_used: u8,
    invalidated_a: bool,
}

struct MediaScenario {
    media: MediaWindow,
    loc_a: PageLocation,
    loc_b: PageLocation,
    cur_view: (Vec<ProbePage>, Vec<ProbePage>),
    thumb_gen: [u64; 2],
    in_flight_thumb_gen: [Option<u64>; 2],
    page_ok_thumb_gen: [Option<u64>; 2],
    // Tracks whether an in-flight job ever ran with `should_render == false`,
    // modeling the async race where a prefetch decides `None` before promotion.
    saw_non_render: HashSet<(ProbeLane, ProbePage)>,
    err_used: u8,
    invalidated_a: bool,
}

impl MediaScenario {
    fn new_viewing_b() -> Self {
        let mut s = Self {
            media: MediaWindow::new(16, None, None),
            loc_a: PageLocation::LocalFile {
                path: "a.png".into(),
            },
            loc_b: PageLocation::LocalFile {
                path: "b.png".into(),
            },
            cur_view: (vec![], vec![]),
            thumb_gen: [0; 2],
            in_flight_thumb_gen: [None; 2],
            page_ok_thumb_gen: [None; 2],
            saw_non_render: HashSet::new(),
            err_used: 0,
            invalidated_a: false,
        };
        s.apply(ProbeAction::ViewBWithPrefetchA);
        s
    }

    fn replay(trace: &[ProbeAction]) -> Self {
        let mut s = Self::new_viewing_b();
        for &act in trace {
            s.apply(act);
        }
        s
    }

    fn loc(&self, p: ProbePage) -> &PageLocation {
        match p {
            ProbePage::A => &self.loc_a,
            ProbePage::B => &self.loc_b,
        }
    }

    fn page_id(&self, loc: &PageLocation) -> ProbePage {
        if loc == &self.loc_a {
            ProbePage::A
        } else {
            ProbePage::B
        }
    }

    fn kind(lane: ProbeLane) -> Kind {
        match lane {
            ProbeLane::Page => Kind::Page(None),
            ProbeLane::Thumb => Kind::PageThumb(None),
        }
    }

    fn lane(kind: &Kind) -> ProbeLane {
        if matches!(kind, Kind::PageThumb(_)) {
            ProbeLane::Thumb
        } else {
            ProbeLane::Page
        }
    }

    fn drive_pages(&mut self, mounted: &[ProbePage], prefetch: &[ProbePage]) {
        let m: Vec<_> = mounted.iter().map(|&p| self.loc(p).clone()).collect();
        let pf: Vec<_> = prefetch.iter().map(|&p| self.loc(p).clone()).collect();
        let m_refs: Vec<_> = m.iter().collect();
        let pf_refs: Vec<_> = pf.iter().collect();
        if self.media.reconcile_pages(None, &m_refs, &pf_refs, drop) {
            let _ = self.media.take_jobs();
        }
    }

    fn drive_drawer(&mut self, open: bool) {
        let loc_a = self.loc_a.clone();
        let loc_b = self.loc_b.clone();
        let locs: Vec<(&PageLocation, bool)> = if open {
            vec![(&loc_a, true), (&loc_b, true)]
        } else {
            vec![]
        };
        if self.media.reconcile_reader_thumbnails(None, &locs, drop) {
            let _ = self.media.take_jobs();
        }
    }

    fn sync_observers(&mut self) {
        for p in [ProbePage::A, ProbePage::B] {
            let key = (Kind::PageThumb(None), self.loc(p).clone());
            if self.media.loading.contains_key(&key) {
                if self.in_flight_thumb_gen[p as usize].is_none() {
                    self.thumb_gen[p as usize] += 1;
                    self.in_flight_thumb_gen[p as usize] = Some(self.thumb_gen[p as usize]);
                }
            } else {
                self.in_flight_thumb_gen[p as usize] = None;
            }
        }
        let loc_a = &self.loc_a;
        let loc_b = &self.loc_b;
        let loading = &self.media.loading;
        self.saw_non_render.retain(|&(lane, p)| {
            let loc = match p {
                ProbePage::A => loc_a,
                ProbePage::B => loc_b,
            };
            loading.contains_key(&(Self::kind(lane), loc.clone()))
        });
        for ((k, l), job) in &self.media.loading {
            if !job.should_render() {
                self.saw_non_render.insert((Self::lane(k), self.page_id(l)));
            }
        }
    }

    fn apply(&mut self, action: ProbeAction) {
        match action {
            ProbeAction::OpenDrawer => self.drive_drawer(true),
            ProbeAction::CloseDrawer => self.drive_drawer(false),
            ProbeAction::ViewAWithPrefetchB => {
                self.cur_view = (vec![ProbePage::A], vec![ProbePage::B]);
                self.drive_pages(&[ProbePage::A], &[ProbePage::B]);
            }
            ProbeAction::ViewBWithPrefetchA => {
                self.cur_view = (vec![ProbePage::B], vec![ProbePage::A]);
                self.drive_pages(&[ProbePage::B], &[ProbePage::A]);
            }
            ProbeAction::ViewAOnly => {
                self.cur_view = (vec![ProbePage::A], vec![]);
                self.drive_pages(&[ProbePage::A], &[]);
            }
            ProbeAction::ViewBOnly => {
                self.cur_view = (vec![ProbePage::B], vec![]);
                self.drive_pages(&[ProbePage::B], &[]);
            }
            ProbeAction::InvalidateA => {
                self.invalidated_a = true;
                let _ = self.media.invalidate_local_dir(Path::new("a.png"));
                self.page_ok_thumb_gen[ProbePage::A as usize] = None;
                let (m, pf) = self.cur_view.clone();
                self.drive_pages(&m, &pf);
            }
            ProbeAction::Retry(p) => {
                let loc = self.loc(p).clone();
                self.media.retry_image(&loc);
                let (m, pf) = self.cur_view.clone();
                self.drive_pages(&m, &pf);
            }
            ProbeAction::NextFrame => {
                let (m, pf) = self.cur_view.clone();
                self.drive_pages(&m, &pf);
            }
            ProbeAction::Finish(lane, p, outcome) => {
                if outcome == ProbeOutcome::Err {
                    self.err_used = self.err_used.saturating_add(1);
                }
                let kind = Self::kind(lane);
                let loc = self.loc(p).clone();
                let was_active = self
                    .media
                    .loading
                    .get(&(kind.clone(), loc.clone()))
                    .is_some_and(|j| !j.token.is_cancelled());
                let finished_thumb_gen = if lane == ProbeLane::Thumb {
                    self.in_flight_thumb_gen[p as usize].take()
                } else {
                    None
                };
                self.saw_non_render.remove(&(lane, p));
                let res = match outcome {
                    ProbeOutcome::Ok => Some(RenderedPage::new(&sample_image())),
                    ProbeOutcome::Err => Some(Err("transient".into())),
                    ProbeOutcome::CancelledOrPrefetchNone => None,
                };
                if lane == ProbeLane::Page
                    && outcome == ProbeOutcome::Ok
                    && was_active
                    && self.media.kind == kind
                    && self.media.mounted.contains_key(&loc)
                {
                    self.page_ok_thumb_gen[p as usize] = Some(self.thumb_gen[p as usize]);
                }
                if lane == ProbeLane::Thumb
                    && outcome == ProbeOutcome::Err
                    && was_active
                    && let Some(ok_gen) = self.page_ok_thumb_gen[p as usize]
                    && finished_thumb_gen.is_some_and(|g| g > ok_gen)
                {
                    self.page_ok_thumb_gen[p as usize] = None;
                }
                self.media.complete(kind, loc, res);
                self.media.refill_drawer();
                let _ = self.media.take_jobs();
            }
        }
        self.sync_observers();
    }

    fn state_key(&self) -> MediaStateKey {
        let slot_tag = |s: Option<&LoadResult>| match s {
            None => SlotTag::Absent,
            Some(None) => SlotTag::None,
            Some(Some(Ok(_))) => SlotTag::Ok,
            Some(Some(Err(_))) => SlotTag::Err,
        };
        let mut invalidated: Vec<_> = self
            .media
            .invalidated
            .iter()
            .map(|(k, l)| (Self::lane(k), self.page_id(l)))
            .collect();
        invalidated.sort();
        let mut loading: Vec<_> = self
            .media
            .loading
            .iter()
            .map(|((k, l), j)| {
                let lane = Self::lane(k);
                let p = self.page_id(l);
                (
                    lane,
                    p,
                    j.token.is_cancelled(),
                    j.should_render(),
                    j.speculative.load(AtomicOrdering::Relaxed),
                    self.saw_non_render.contains(&(lane, p)),
                )
            })
            .collect();
        loading.sort();
        // Preserve exact dispatch order (priority + relative FIFO sequence).
        let mut pending_raw: Vec<_> = self
            .media
            .pending
            .iter()
            .map(|j| {
                (
                    j.priority,
                    j.seq,
                    Self::lane(&j.key.0),
                    self.page_id(&j.key.1),
                    j.render,
                )
            })
            .collect();
        pending_raw.sort_by_key(|&(prio, seq, _, _, _)| (std::cmp::Reverse(prio), seq));
        let pending = pending_raw
            .into_iter()
            .enumerate()
            .map(|(rank, (prio, _, lane, p, render))| (prio as u8, rank, lane, p, render))
            .collect();
        let thumb_recovery = [ProbePage::A, ProbePage::B].map(|p| {
            match (
                self.page_ok_thumb_gen[p as usize],
                self.in_flight_thumb_gen[p as usize],
            ) {
                (None, _) => ThumbRecovery::None,
                (Some(ok_g), Some(cur_g)) if cur_g <= ok_g => ThumbRecovery::OkWithStaleInFlight,
                (Some(_), _) => ThumbRecovery::OkNoStaleInFlight,
            }
        });
        MediaStateKey {
            mounted: [
                slot_tag(self.media.mounted.get(&self.loc_a)),
                slot_tag(self.media.mounted.get(&self.loc_b)),
            ],
            thumb_mounted: [
                slot_tag(self.media.thumb_mounted.get(&self.loc_a)),
                slot_tag(self.media.thumb_mounted.get(&self.loc_b)),
            ],
            thumb_order: self
                .media
                .thumb_order
                .iter()
                .map(|l| self.page_id(l))
                .collect(),
            refill_thumbs: self.media.refill_thumbs,
            main_dirty: self.media.main_dirty,
            prefetched: [
                self.media.prefetched.contains(&self.loc_a),
                self.media.prefetched.contains(&self.loc_b),
            ],
            cur_view: self.cur_view.clone(),
            invalidated,
            loading,
            pending,
            thumb_recovery,
            err_used: self.err_used,
            invalidated_a: self.invalidated_a,
        }
    }

    fn legal_actions(&self) -> Vec<ProbeAction> {
        let mut nexts = Vec::new();
        if self.media.thumb_order.is_empty() {
            nexts.push(ProbeAction::OpenDrawer);
        } else {
            nexts.push(ProbeAction::CloseDrawer);
        }
        nexts.push(ProbeAction::ViewAWithPrefetchB);
        nexts.push(ProbeAction::ViewBWithPrefetchA);
        nexts.push(ProbeAction::ViewAOnly);
        nexts.push(ProbeAction::ViewBOnly);
        if !self.invalidated_a
            && (self.media.mounted.contains_key(&self.loc_a)
                || self.media.thumb_mounted.contains_key(&self.loc_a))
        {
            nexts.push(ProbeAction::InvalidateA);
        }
        for p in [ProbePage::A, ProbePage::B] {
            if matches!(self.media.mounted.get(self.loc(p)), Some(Some(Err(_)))) {
                nexts.push(ProbeAction::Retry(p));
            }
        }
        let mut in_flight: Vec<_> = self
            .media
            .loading
            .iter()
            .map(|((k, l), j)| {
                let lane = Self::lane(k);
                let p = self.page_id(l);
                (
                    lane,
                    p,
                    j.token.is_cancelled(),
                    j.should_render(),
                    self.saw_non_render.contains(&(lane, p)),
                )
            })
            .collect();
        in_flight.sort_by_key(|&(l, p, _, _, _)| (l, p));
        for (lane, p, cancelled, should_render, saw_non_render) in in_flight {
            if cancelled || !should_render {
                nexts.push(ProbeAction::Finish(
                    lane,
                    p,
                    ProbeOutcome::CancelledOrPrefetchNone,
                ));
            } else {
                nexts.push(ProbeAction::Finish(lane, p, ProbeOutcome::Ok));
                if self.err_used == 0 {
                    nexts.push(ProbeAction::Finish(lane, p, ProbeOutcome::Err));
                }
                if saw_non_render {
                    nexts.push(ProbeAction::Finish(
                        lane,
                        p,
                        ProbeOutcome::CancelledOrPrefetchNone,
                    ));
                }
            }
        }
        nexts
    }

    fn assert_immediate_invariants(&self, trace: &[ProbeAction]) {
        let mut pend_keys = HashSet::new();
        for job in &self.media.pending {
            assert!(
                pend_keys.insert(&job.key),
                "duplicate pending key {:?} on {trace:?}",
                job.key
            );
            assert!(
                !self.media.loading.contains_key(&job.key),
                "key {:?} in both pending and loading on {trace:?}",
                job.key
            );
        }
        for p in [ProbePage::A, ProbePage::B] {
            assert!(
                !(matches!(self.media.mounted.get(self.loc(p)), Some(Some(Ok(_))))
                    && matches!(
                        self.media.thumb_mounted.get(self.loc(p)),
                        Some(Some(Err(_)))
                    )),
                "stale thumb error alongside Ok page {p:?} on {trace:?}"
            );
        }
    }

    /// Deterministically drain all in-flight and queued jobs under sorted-key
    /// completion order, including any work re-triggered by a final frame pass.
    fn drain_deterministically(&mut self, max_steps: usize) -> Vec<ProbeAction> {
        let mut applied = Vec::new();
        let mut frame_checked = false;
        while applied.len() < max_steps {
            let next_job = self
                .media
                .loading
                .iter()
                .map(|((k, l), j)| {
                    (
                        Self::lane(k),
                        self.page_id(l),
                        j.token.is_cancelled(),
                        j.should_render(),
                    )
                })
                .min_by_key(|&(lane, p, _, _)| (lane, p));
            if let Some((lane, p, cancelled, should_render)) = next_job {
                frame_checked = false;
                let outcome = if cancelled || !should_render {
                    ProbeOutcome::CancelledOrPrefetchNone
                } else {
                    ProbeOutcome::Ok
                };
                let act = ProbeAction::Finish(lane, p, outcome);
                self.apply(act);
                applied.push(act);
            } else if !self.media.pending.is_empty() || !frame_checked {
                frame_checked = true;
                self.apply(ProbeAction::NextFrame);
                applied.push(ProbeAction::NextFrame);
            } else {
                break;
            }
        }
        applied
    }

    fn assert_quiescent_invariants(&mut self, prefix: &[ProbeAction]) {
        let drain_steps = self.drain_deterministically(24);
        assert!(
            self.media.loading.is_empty() && self.media.pending.is_empty(),
            "drain did not reach quiescence (loading={}, pending={}) on prefix={prefix:?}, drain={drain_steps:?}",
            self.media.loading.len(),
            self.media.pending.len()
        );
        for &p in &self.cur_view.0 {
            assert!(
                matches!(self.media.mounted.get(self.loc(p)), Some(Some(_))),
                "mounted page {p:?} missing or stranded at None after drain on prefix={prefix:?}, drain={drain_steps:?}"
            );
        }
        if !self.media.thumb_order.is_empty() {
            for p in [ProbePage::A, ProbePage::B] {
                assert!(
                    self.media.get_thumb(self.loc(p)).is_some(),
                    "drawer thumb {p:?} stranded at None after drain on prefix={prefix:?}, drain={drain_steps:?}"
                );
                if self.page_ok_thumb_gen[p as usize].is_some()
                    && !self.media.mounted.contains_key(self.loc(p))
                {
                    assert!(
                        matches!(self.media.get_thumb(self.loc(p)), Some(Ok(_))),
                        "drawer thumb {p:?} poisoned by stale failure after page succeeded on prefix={prefix:?}, drain={drain_steps:?}"
                    );
                }
            }
        }
    }
}

#[test]
fn stale_thumbnail_interleavings_and_context_boundaries() {
    // 1. Minimal 4-step witness (I3b): stale thumb fails while full page is already Ok.
    let w4 = [
        ProbeAction::OpenDrawer,
        ProbeAction::ViewAWithPrefetchB,
        ProbeAction::Finish(ProbeLane::Page, ProbePage::A, ProbeOutcome::Ok),
        ProbeAction::Finish(ProbeLane::Thumb, ProbePage::A, ProbeOutcome::Err),
    ];
    let mut s = MediaScenario::replay(&w4);
    assert!(
        !matches!(s.media.thumb_mounted.get(&s.loc_a), Some(Some(Err(_)))),
        "4-step witness poisoned thumb_mounted[A] alongside Ok page"
    );
    s.apply(ProbeAction::ViewBWithPrefetchA);
    s.assert_quiescent_invariants(&w4);
    assert!(matches!(s.media.get_thumb(&s.loc_a), Some(Ok(_))));

    // 2. Minimal 5-step witness (I3): user leaves A before stale thumb returns Err.
    let w5 = [
        ProbeAction::OpenDrawer,
        ProbeAction::ViewAWithPrefetchB,
        ProbeAction::Finish(ProbeLane::Page, ProbePage::A, ProbeOutcome::Ok),
        ProbeAction::ViewBWithPrefetchA,
        ProbeAction::Finish(ProbeLane::Thumb, ProbePage::A, ProbeOutcome::Err),
    ];
    let mut s = MediaScenario::replay(&w5);
    s.assert_quiescent_invariants(&w5);
    assert!(matches!(s.media.get_thumb(&s.loc_a), Some(Ok(_))));

    // 3. Stale thumbnail sitting in `pending` (not yet started) is evicted on page success.
    let mut media = MediaWindow::new(16, None, None);
    let pages: Vec<_> = (0..5)
        .map(|i| PageLocation::LocalFile {
            path: format!("p{i}.png"),
        })
        .collect();
    let thumb_locs: Vec<_> = pages.iter().map(|p| (p, true)).collect();
    assert!(media.reconcile_reader_thumbnails(None, &thumb_locs, drop));
    assert_eq!(media.take_jobs().len(), 3); // p0, p1, p2 active; p3, p4 queued in pending
    assert!(
        media
            .pending
            .iter()
            .any(|j| j.key == (Kind::PageThumb(None), pages[3].clone()))
    );
    assert!(media.reconcile_pages(None, &[&pages[3]], &[], drop));
    assert_eq!(media.take_jobs().len(), 1); // takes 4th slot for Page(p3)
    media.complete(
        Kind::Page(None),
        pages[3].clone(),
        Some(RenderedPage::new(&sample_image())),
    );
    assert!(
        !media
            .pending
            .iter()
            .any(|j| j.key == (Kind::PageThumb(None), pages[3].clone())),
        "pending thumbnail for succeeded page should be evicted"
    );

    // 4. Distinct chapter contexts sharing an identical URL do not cancel each other.
    let mut media = MediaWindow::new(16, None, None);
    let shared = PageLocation::RemoteUrl {
        source_id: koma_core::SourceId("demo".into()),
        url: "https://demo/shared".into(),
    };
    let ch1 = (
        ComicId {
            source_id: koma_core::SourceId("demo".into()),
            raw_id: "book".into(),
        },
        ChapterId("ch1".into()),
    );
    let ch2 = (ch1.0.clone(), ChapterId("ch2".into()));
    assert!(media.reconcile_reader_thumbnails(Some(ch1), &[(&shared, true)], drop));
    assert_eq!(media.take_jobs().len(), 1);
    let thumb_ch1 = media.loading[&(
        Kind::PageThumb(Some(Arc::new((ch2.0.clone(), ChapterId("ch1".into()))))),
        shared.clone(),
    )]
        .clone();
    assert!(media.reconcile_pages(Some(ch2.clone()), &[&shared], &[], drop));
    assert_eq!(media.take_jobs().len(), 1);
    media.complete(
        Kind::Page(Some(Arc::new(ch2))),
        shared,
        Some(RenderedPage::new(&sample_image())),
    );
    assert!(
        !thumb_ch1.token.is_cancelled(),
        "different chapter context must not cancel unrelated thumbnail"
    );

    // 5. A genuinely fresh thumbnail started AFTER page success preserves its own Err.
    let mut s = MediaScenario::replay(&[
        ProbeAction::OpenDrawer,
        ProbeAction::Finish(ProbeLane::Page, ProbePage::B, ProbeOutcome::Ok),
        ProbeAction::ViewAWithPrefetchB,
    ]);
    assert!(
        s.media
            .loading
            .get(&(Kind::PageThumb(None), s.loc_b.clone()))
            .is_some_and(|j| !j.token.is_cancelled())
    );
    s.apply(ProbeAction::Finish(
        ProbeLane::Thumb,
        ProbePage::B,
        ProbeOutcome::Err,
    ));
    assert!(matches!(s.media.get_thumb(&s.loc_b), Some(Err(_))));
}

#[test]
fn prefetch_promotion_late_none_reschedules_visible_page() {
    // Prefetch A starts with should_render=false, decides None before UI promotes A to visible,
    // then delivers None after promotion: MediaWindow must immediately reschedule A as ActivePage.
    let mut s = MediaScenario::new_viewing_b();
    assert!(s.saw_non_render.contains(&(ProbeLane::Page, ProbePage::A)));
    s.apply(ProbeAction::ViewAOnly);
    assert!(
        s.media
            .loading
            .get(&(Kind::Page(None), s.loc_a.clone()))
            .is_some_and(|j| j.should_render() && !j.token.is_cancelled())
    );
    s.apply(ProbeAction::Finish(
        ProbeLane::Page,
        ProbePage::A,
        ProbeOutcome::CancelledOrPrefetchNone,
    ));
    assert!(
        s.media
            .loading
            .contains_key(&(Kind::Page(None), s.loc_a.clone())),
        "visible page must be rescheduled after late prefetch None"
    );
    s.assert_quiescent_invariants(&[
        ProbeAction::ViewAOnly,
        ProbeAction::Finish(
            ProbeLane::Page,
            ProbePage::A,
            ProbeOutcome::CancelledOrPrefetchNone,
        ),
    ]);
    assert!(matches!(s.media.get(&s.loc_a), Some(Ok(_))));
}

#[test]
fn multi_page_saturation_respects_slot_and_priority_limits() {
    let mut media = MediaWindow::new(16, None, None);
    let pages: Vec<_> = (0..6)
        .map(|i| PageLocation::LocalFile {
            path: format!("sat_{i}.png"),
        })
        .collect();
    let drawer: Vec<_> = pages.iter().enumerate().map(|(i, p)| (p, i < 3)).collect();
    assert!(media.reconcile_reader_thumbnails(None, &drawer, drop));
    let _ = media.take_jobs();
    assert!(media.reconcile_pages(
        None,
        &[&pages[0]],
        &[&pages[1], &pages[2], &pages[3], &pages[4]],
        drop
    ));
    let _ = media.take_jobs();

    let assert_limits = |media: &MediaWindow| {
        let mut active = 0usize;
        let mut thumbs = 0usize;
        let mut speculative = 0usize;
        for ((kind, _), job) in &media.loading {
            if !job.token.is_cancelled() {
                active += 1;
                thumbs += usize::from(matches!(kind, Kind::PageThumb(_)));
                speculative += usize::from(job.speculative.load(AtomicOrdering::Relaxed));
            }
        }
        assert!(active <= 4, "active={active} exceeded VIEW_LIMIT");
        assert!(thumbs <= 3, "thumbs={thumbs} exceeded VIEW_LIMIT-1");
        assert!(
            speculative <= 3,
            "speculative={speculative} exceeded VIEW_LIMIT-1"
        );
        assert!(media.loading.len() + media.retired_loads <= 12);
    };

    assert_limits(&media);
    // Scroll across pages and drain deterministically, checking limits on every transition.
    for focus in [1usize, 4, 2, 5] {
        let pref: Vec<_> = (0..6)
            .filter(|&i| i != focus && i.abs_diff(focus) <= 2)
            .map(|i| &pages[i])
            .collect();
        if media.reconcile_pages(None, &[&pages[focus]], &pref, drop) {
            let _ = media.take_jobs();
        }
        assert_limits(&media);
        // Complete one deterministic in-flight job if any.
        let next = media
            .loading
            .iter()
            .map(|((k, l), j)| {
                (
                    matches!(k, Kind::PageThumb(_)),
                    l.clone(),
                    k.clone(),
                    j.token.is_cancelled(),
                    j.should_render(),
                )
            })
            .min_by(|a, b| (a.0, format!("{:?}", a.1)).cmp(&(b.0, format!("{:?}", b.1))));
        if let Some((_, loc, kind, cancelled, render)) = next {
            let res = if cancelled || !render {
                None
            } else {
                Some(RenderedPage::new(&sample_image()))
            };
            media.complete(kind, loc, res);
            media.refill_drawer();
            let _ = media.take_jobs();
            assert_limits(&media);
        }
    }
    // Drain all remaining work deterministically.
    for _ in 0..40 {
        let next = media
            .loading
            .iter()
            .map(|((k, l), j)| {
                (
                    matches!(k, Kind::PageThumb(_)),
                    l.clone(),
                    k.clone(),
                    j.token.is_cancelled(),
                    j.should_render(),
                )
            })
            .min_by(|a, b| (a.0, format!("{:?}", a.1)).cmp(&(b.0, format!("{:?}", b.1))));
        if let Some((_, loc, kind, cancelled, render)) = next {
            let res = if cancelled || !render {
                None
            } else {
                Some(RenderedPage::new(&sample_image()))
            };
            media.complete(kind, loc, res);
            media.refill_drawer();
            let _ = media.take_jobs();
            assert_limits(&media);
        } else {
            break;
        }
    }
    assert!(media.loading.is_empty() && media.pending.is_empty());
    assert!(matches!(media.get(&pages[5]), Some(Ok(_))));
    for p in &pages {
        assert!(matches!(media.get_thumb(p), Some(Ok(_))));
    }
}

#[test]
fn media_state_key_prevents_false_merges_and_matches_unpruned_walk() {
    use std::collections::VecDeque;

    // 1. Explicit regression for Codex's prefetched false-merge witness:
    // S0 (initial ViewBWithPrefetchA, prefetched={A}) vs S1 (ViewAWithPrefetchB -> ViewBWithPrefetchA, prefetched={}).
    let s0 = MediaScenario::replay(&[]);
    let s1 = MediaScenario::replay(&[
        ProbeAction::ViewAWithPrefetchB,
        ProbeAction::ViewBWithPrefetchA,
    ]);
    assert_ne!(
        s0.state_key(),
        s1.state_key(),
        "StateKey must distinguish prefetched sets"
    );
    let suffix = [
        ProbeAction::Finish(
            ProbeLane::Page,
            ProbePage::A,
            ProbeOutcome::CancelledOrPrefetchNone,
        ),
        ProbeAction::Finish(ProbeLane::Page, ProbePage::B, ProbeOutcome::Err),
        ProbeAction::Retry(ProbePage::B),
    ];
    let mut a0 = MediaScenario::replay(&[]);
    let mut a1 = MediaScenario::replay(&[
        ProbeAction::ViewAWithPrefetchB,
        ProbeAction::ViewBWithPrefetchA,
    ]);
    for act in suffix {
        a0.apply(act);
        a1.apply(act);
    }
    assert_ne!(
        a0.media
            .loading
            .contains_key(&(Kind::Page(None), a0.loc_a.clone())),
        a1.media
            .loading
            .contains_key(&(Kind::Page(None), a1.loc_a.clone())),
        "S0 and S1 genuinely diverge on suffix and must never be merged"
    );

    // 2. Depth-3 unpruned differential audit: any two distinct paths with identical StateKey
    // must expose identical legal next-action sets and identical immediate observables.
    let mut seen: HashMap<MediaStateKey, (Vec<ProbeAction>, Vec<ProbeAction>)> = HashMap::new();
    let mut queue: VecDeque<Vec<ProbeAction>> = VecDeque::new();
    queue.push_back(Vec::new());
    while let Some(trace) = queue.pop_front() {
        let s = MediaScenario::replay(&trace);
        let key = s.state_key();
        let legal = s.legal_actions();
        if let Some((first_trace, first_legal)) = seen.get(&key) {
            assert_eq!(
                first_legal, &legal,
                "StateKey false merge between {first_trace:?} and {trace:?}"
            );
        } else {
            seen.insert(key, (trace.clone(), legal.clone()));
        }
        if trace.len() < 3 {
            for act in legal {
                let mut next = trace.clone();
                next.push(act);
                queue.push_back(next);
            }
        }
    }
}

#[test]
fn media_bounded_bfs_interleaving_invariants_hold() {
    use std::collections::VecDeque;

    let mut visited: HashSet<MediaStateKey> = HashSet::new();
    let mut queue: VecDeque<Vec<ProbeAction>> = VecDeque::new();
    queue.push_back(Vec::new());

    let max_depth = 5;
    while let Some(trace) = queue.pop_front() {
        let mut s = MediaScenario::replay(&trace);
        if !visited.insert(s.state_key()) {
            continue;
        }
        s.assert_immediate_invariants(&trace);
        let nexts = if trace.len() < max_depth {
            s.legal_actions()
        } else {
            Vec::new()
        };
        // Reuse the same MediaScenario instance for quiescence drain (no double replay).
        s.assert_quiescent_invariants(&trace);
        for act in nexts {
            let mut next = trace.clone();
            next.push(act);
            queue.push_back(next);
        }
    }
}

#[test]
fn local_page_and_thumb_loads_never_deadlock_on_single_threaded_executor() -> anyhow::Result<()> {
    use std::sync::mpsc;
    use std::time::Duration;
    use tokio::sync::Semaphore;

    let dir = tempfile::tempdir()?;
    let page_path = dir.path().join("page.png");
    let thumb_path = dir.path().join("thumb.png");
    RgbaImage::new(8, 6).save(&page_path)?;
    RgbaImage::new(10, 8).save(&thumb_path)?;
    let expected_hash = content_hash_hex(&std::fs::read(&page_path)?);
    let page_loc = PageLocation::LocalFile {
        path: page_path.to_string_lossy().into_owned(),
    };
    let thumb_loc = PageLocation::LocalFile {
        path: thumb_path.to_string_lossy().into_owned(),
    };

    let limits = Limits {
        io: Arc::new(Semaphore::new(1)),
        cpu: Arc::new(Semaphore::new(1)),
        bg_writes: Arc::new(Semaphore::new(1)),
    };
    let media = MediaWindow::with_limits(16, None, None, limits);
    let pipeline = media.pipeline.clone();

    let (tx, rx) = mpsc::channel();
    let worker = std::thread::spawn(move || {
        let result: anyhow::Result<()> = (|| {
            let rt = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()?;
            rt.block_on(async move {
                let io_permit = pipeline.limits.io.clone().acquire_owned().await?;
                let cpu_permit = pipeline.limits.cpu.clone().acquire_owned().await?;

                let p1 = pipeline.clone();
                let loc1 = page_loc.clone();
                let primary_page = tokio::spawn(async move {
                    let job = ActiveJob::new(true);
                    p1.load_job(&Kind::Page(None), &loc1, &job).await
                });

                let p2 = pipeline.clone();
                let loc2 = thumb_loc.clone();
                let thumb_job = tokio::spawn(async move {
                    let job = ActiveJob::new(true);
                    p2.load_job(&Kind::PageThumb(None), &loc2, &job).await
                });

                let p3 = pipeline.clone();
                let loc3 = thumb_loc.clone();
                let secondary_page = tokio::spawn(async move {
                    let job = ActiveJob::new(true);
                    p3.load_job(&Kind::Page(None), &loc3, &job).await
                });

                // Poll spawned tasks while io/cpu are saturated; blocking the
                // single-threaded executor would starve this releaser forever.
                for _ in 0..4 {
                    tokio::task::yield_now().await;
                }
                drop(io_permit);
                for _ in 0..4 {
                    tokio::task::yield_now().await;
                }
                drop(cpu_permit);

                let Some(Ok(page)) = primary_page.await? else {
                    anyhow::bail!("local Kind::Page load did not succeed");
                };
                assert_eq!(page.original_size, (8, 6));
                assert_eq!(page.content_id, Some(FavoriteImageId(expected_hash)));

                let Some(Ok(thumb)) = thumb_job.await? else {
                    anyhow::bail!("local Kind::PageThumb load did not succeed");
                };
                assert!(thumb.width > 0 && thumb.height > 0);

                let Some(Ok(second)) = secondary_page.await? else {
                    anyhow::bail!("second local Kind::Page load did not succeed");
                };
                assert_eq!(second.original_size, (10, 8));
                assert!(second.content_id.is_some());
                Ok(())
            })
        })();
        let _ = tx.send(result);
    });

    let outcome = rx
        .recv_timeout(Duration::from_secs(5))
        .map_err(|_| anyhow::anyhow!("single-threaded executor deadlocked on local page load"))?;
    worker
        .join()
        .map_err(|_| anyhow::anyhow!("test worker panicked"))?;
    outcome
}
