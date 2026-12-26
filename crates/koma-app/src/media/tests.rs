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
