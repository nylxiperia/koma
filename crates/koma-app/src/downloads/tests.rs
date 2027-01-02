use super::*;
use crate::{media::PageReader, sources::Change};
use anyhow::Context;
use koma_core::SourceId;
use koma_storage::AppPaths;
use std::{collections::HashSet, fs, io::Cursor, time::Duration};
use tokio::{
    io::{AsyncBufReadExt, AsyncWriteExt, BufReader},
    net::TcpListener,
    runtime::Runtime,
    sync::watch,
    time::timeout,
};

// Separate hosts let each chapter fill its four download slots while the
// loopback server deliberately holds both chapters' responses.
const SCRIPT: &str = r#"class TestSource extends ComicSource {
    key="demo"
    name="Offline fixture"
    version="1"
    comic={
        loadInfo:()=>{throw "no detail endpoint"},
        loadEp:(id,ep)=>({images:Array.from({length:7},(_,i)=>"https://"+ep+".demo/"+ep+"/"+i+"?name=fake.jpg")}),
        onImageLoad:(url,id,ep)=>({
            headers:{"X-Chapter":id+"-"+ep},
            modifyImage:"function modifyImage(image){return image.copyRange(1,0,1,1);}"
        })
    }
}"#;

fn with_library(
    name: &str,
    test: impl FnOnce(&AppPaths, LibraryDb, SourceManager) -> Result<()>,
) -> Result<()> {
    let root = std::env::temp_dir().join(format!("koma-download-{name}-{}", std::process::id()));
    fs::create_dir(&root)?;
    let paths = AppPaths::under_root(&root);
    let db = LibraryDb::open(paths.library_db(), paths.favorite_images_dir())?;
    let sources = SourceManager::new(db.clone(), &paths.sources_dir())?;
    let result = test(&paths, db, sources);
    fs::remove_dir_all(root)?;
    result
}

fn book() -> ComicSummary {
    ComicSummary {
        id: ComicId {
            source_id: SourceId("demo".into()),
            raw_id: "book".into(),
        },
        title: "Book".into(),
        cover: None,
        subtitle: None,
        tags: vec![],
    }
}

fn chapter(order: usize) -> Chapter {
    Chapter {
        id: ChapterId(format!("ep{order}")),
        title: format!("Chapter {order}"),
        order,
        group: None,
        page_count: None,
    }
}

#[test]
fn apply_keeps_task_slots_and_sorted_downloads_in_sync() -> Result<()> {
    let root = tempfile::tempdir()?;
    let mut manager = DownloadManager {
        tasks: Vec::new(),
        index: HashMap::new(),
        completed: HashMap::new(),
        store: DownloadStore::open(root.path())?,
        commands: mpsc::unbounded_channel().0,
    };
    let comic = book().id;
    let other = ComicId {
        raw_id: "other".into(),
        ..comic.clone()
    };
    let task = |id: &ComicId, ch: &Chapter, status| DownloadTask {
        comic_id: id.clone(),
        chapter_id: ch.id.clone(),
        comic_title: "Book".into(),
        chapter_title: ch.title.clone(),
        total_pages: 1,
        completed_pages: usize::from(status == Status::Completed),
        status,
        local_dir: String::new(),
        error: None,
        updated_at_unix: 0,
    };
    let first = chapter(1);
    let second = chapter(2);
    let queued = task(&comic, &second, Status::Queued);
    manager.apply(Update::Changed(queued.clone(), None))?;
    assert!(!manager.is_downloaded(&comic, &second.id));
    assert_eq!(manager.task(&comic, &second.id), Some(&queued));
    assert!(manager.downloaded_detail(&comic).is_none());

    let done = task(&comic, &second, Status::Completed);
    let foreign = task(&other, &second, Status::Completed);
    let earlier = task(&comic, &first, Status::Completed);
    for (task, ch) in [(&done, &second), (&foreign, &second), (&earlier, &first)] {
        manager.apply(Update::Changed(task.clone(), Some(Box::new(ch.clone()))))?;
    }
    assert!(manager.is_downloaded(&comic, &first.id));
    assert!(manager.is_downloaded(&comic, &second.id));
    assert!(manager.is_downloaded(&other, &second.id));
    assert_eq!(manager.tasks().len(), 3);
    assert_eq!(manager.task(&comic, &second.id), Some(&done));
    let detail = manager
        .downloaded_detail(&comic)
        .context("completed chapters")?;
    assert_eq!(detail.chapters, [first.clone(), second.clone()]);

    // Removing the first slot shifts both a different comic and a sibling chapter.
    manager.apply(Update::Removed(key(&done)))?;
    assert!(!manager.is_downloaded(&comic, &second.id));
    assert!(manager.is_downloaded(&comic, &first.id));
    assert!(manager.task(&comic, &second.id).is_none());
    assert_eq!(manager.task(&other, &second.id), Some(&foreign));
    assert_eq!(manager.task(&comic, &first.id), Some(&earlier));
    assert_eq!(
        manager
            .downloaded_detail(&comic)
            .context("remaining chapter")?
            .chapters,
        [first]
    );
    manager.apply(Update::Removed(key(&earlier)))?;
    assert!(!manager.is_downloaded(&comic, &earlier.chapter_id));
    assert!(!manager.index.contains_key(&comic));
    assert!(manager.downloaded_detail(&comic).is_none());
    assert_eq!(manager.task(&other, &second.id), Some(&foreign));
    Ok(())
}

fn wait_for(
    rt: &Runtime,
    queue: &mut Started,
    ready: impl Fn(&[DownloadTask]) -> bool,
) -> Result<()> {
    rt.block_on(async {
        timeout(Duration::from_secs(12), async {
            while !ready(queue.manager.tasks()) {
                let update = queue.updates.recv().await.context("worker closed")?;
                if let Update::Changed(task, _) = &update {
                    ensure!(
                        task.status != Status::Failed,
                        "download failed: {:?}",
                        task.error
                    );
                }
                queue.manager.apply(update)?;
            }
            Ok(())
        })
        .await
        .with_context(|| format!("timed out: {:?}", queue.manager.tasks()))?
    })
}

fn wait_for_failure(rt: &Runtime, queue: &mut Started) -> Result<DownloadTask> {
    rt.block_on(async {
        timeout(Duration::from_secs(10), async {
            loop {
                let update = queue.updates.recv().await.context("worker stopped")?;
                queue.manager.apply(update)?;
                let task = &queue.manager.tasks()[0];
                match task.status {
                    Status::Failed => return Ok(task.clone()),
                    Status::Completed => anyhow::bail!("unexpected completion"),
                    _ => {}
                }
            }
        })
        .await?
    })
}

fn stop(queue: Started) -> Result<()> {
    queue.manager.shutdown();
    queue
        .worker
        .join()
        .map_err(|_| anyhow::anyhow!("download worker panicked"))
}

#[test]
fn restart_pauses_queued_and_downloading_rows_in_sqlite() -> Result<()> {
    with_library("startup", |paths, db, sources| {
        let store = DownloadStore::open(&paths.downloads_dir())?;
        let comic = book();
        for (i, status) in [Status::Queued, Status::Downloading]
            .into_iter()
            .enumerate()
        {
            let chapter = chapter(i);
            db.upsert_download_task(&DownloadTask {
                local_dir: store
                    .chapter_dir(&comic.id, &chapter.id)
                    .to_string_lossy()
                    .into_owned(),
                comic_id: comic.id.clone(),
                chapter_id: chapter.id,
                comic_title: comic.title.clone(),
                chapter_title: chapter.title,
                total_pages: 7,
                completed_pages: i,
                status,
                error: None,
                updated_at_unix: 1,
            })?;
        }
        let mut queue =
            DownloadManager::start(db.clone(), &paths.downloads_dir(), Some(sources.clone()))?;
        let rows = db.list_download_tasks()?;
        assert_eq!(rows.len(), 2);
        assert_eq!(rows, queue.manager.tasks());
        assert!(rows.iter().all(|t| t.status == Status::Paused));
        assert_eq!(rows[1].completed_pages, 1);
        assert!(queue.updates.try_recv().is_err());
        stop(queue)?;

        let outside = paths.data_dir.join("outside");
        fs::create_dir(&outside)?;
        fs::write(outside.join("keep"), b"safe")?;
        let mut unsafe_row = rows[0].clone();
        unsafe_row.local_dir = outside.to_string_lossy().into_owned();
        unsafe_row.status = Status::Completed;
        unsafe_row.completed_pages = unsafe_row.total_pages;
        db.upsert_download_task(&unsafe_row)?;
        let mut queue =
            DownloadManager::start(db.clone(), &paths.downloads_dir(), Some(sources.clone()))?;
        assert_eq!(queue.manager.tasks()[0].status, Status::Failed);
        queue.manager.clear_failed();
        wait_for(&sources.runtime, &mut queue, |tasks| tasks.len() == 1)?;
        stop(queue)?;
        assert_eq!(db.list_download_tasks()?, rows[1..]);
        assert_eq!(fs::read(outside.join("keep"))?, b"safe");
        Ok(())
    })
}

// Hold all requests except the first page behind an explicit gate. A failed
// hook or missing chapter context is a real HTTP failure, not a timing check.
async fn serve(
    listener: TcpListener,
    release: watch::Receiver<bool>,
    requests: UnboundedSender<String>,
) -> Result<()> {
    let image =
        image::RgbaImage::from_raw(2, 1, vec![255, 0, 0, 255, 0, 0, 255, 255]).context("pixels")?;
    let mut bytes = Cursor::new(Vec::new());
    image.write_to(&mut bytes, image::ImageFormat::Png)?;
    let mut connections = JoinSet::new();
    loop {
        let (mut socket, _) = listener.accept().await?;
        let body = bytes.get_ref().clone();
        let requests = requests.clone();
        let mut release = release.clone();
        connections.spawn(async move {
            let mut input = BufReader::new(&mut socket);
            let mut line = String::new();
            input.read_line(&mut line).await?;
            let uri = line
                .split_whitespace()
                .nth(1)
                .context("request URI")?
                .to_owned();
            let episode = uri.split('/').nth(1).context("episode")?;
            let mut headers = String::new();
            loop {
                line.clear();
                if input.read_line(&mut line).await? == 0 || line == "\r\n" {
                    break;
                }
                headers.push_str(&line.to_ascii_lowercase());
            }
            let valid = headers.contains(&format!("x-chapter: book-{episode}\r\n"));
            requests.send(uri.clone())?;
            if uri != "/ep0/0?name=fake.jpg" {
                release.wait_for(|&v| v).await?;
            }
            let status = if valid { "200 OK" } else { "403 Forbidden" };
            let body = if uri.ends_with("error.html") {
                b"<html>Bad gateway</html>".to_vec()
            } else {
                body
            };
            let response = format!(
                "HTTP/1.1 {status}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                body.len()
            );
            socket.write_all(response.as_bytes()).await?;
            socket.write_all(&body).await?;
            Ok::<_, anyhow::Error>(())
        });
    }
}

struct MockServer {
    release: watch::Sender<bool>,
    requests: UnboundedReceiver<String>,
    server: tokio::task::JoinHandle<Result<()>>,
}

impl MockServer {
    fn next_request(&mut self, rt: &Runtime) -> Result<String> {
        rt.block_on(async { timeout(Duration::from_secs(3), self.requests.recv()).await })?
            .context("expected HTTP request")
    }

    fn expect_full_slots(&mut self, rt: &Runtime, episodes: [&str; CHAPTER_LIMIT]) -> Result<()> {
        rt.block_on(async {
            let mut hits = HashSet::new();
            timeout(Duration::from_secs(3), async {
                for _ in 0..CHAPTER_LIMIT * PAGE_LIMIT {
                    let uri = self.requests.recv().await.context("request")?;
                    ensure!(hits.insert(uri), "duplicate request");
                }
                Ok::<_, anyhow::Error>(())
            })
            .await??;
            for episode in episodes {
                assert_eq!(
                    hits.iter().filter(|uri| uri.starts_with(episode)).count(),
                    PAGE_LIMIT
                );
            }
            assert!(
                timeout(Duration::from_millis(150), self.requests.recv())
                    .await
                    .is_err()
            );
            Ok(())
        })
    }

    fn start(paths: &AppPaths, sources: &mut SourceManager, code: &str) -> Result<Self> {
        let rt = sources.runtime.clone();
        let listener = rt.block_on(TcpListener::bind("127.0.0.1:0"))?;
        sources.use_loopback(listener.local_addr()?)?;
        let (release, gate) = watch::channel(false);
        let (send, requests) = mpsc::unbounded_channel();
        let server = rt.spawn(serve(listener, gate, send));
        let script = paths.data_dir.join("demo.js");
        fs::write(&script, code)?;
        sources.change(Change::Import(script), 1, &HashSet::new())?;
        Ok(Self {
            release,
            requests,
            server,
        })
    }
}

#[test]
fn html_with_success_status_fails_before_write_and_can_retry() -> Result<()> {
    with_library("invalid", |paths, db, mut sources| {
        let rt = sources.runtime.clone();
        let code = SCRIPT
            .replace("modifyImage:", "unused:")
            .replace("fake.jpg", "error.html")
            .replace("length:7", "length:1");
        let mock = MockServer::start(paths, &mut sources, &code)?;
        mock.release.send(true)?;
        let mut queue =
            DownloadManager::start(db.clone(), &paths.downloads_dir(), Some(sources.clone()))?;
        let comic = book();
        let ep = chapter(0);
        queue.manager.enqueue_chapter(&comic, &ep);
        wait_for_failure(&rt, &mut queue)?;
        let row = &db.list_download_tasks()?[0];
        assert_eq!(row.status, Status::Failed);
        assert!(
            row.error
                .as_deref()
                .is_some_and(|e| e.contains("图片解码失败"))
        );
        assert_eq!(row.completed_pages, 0);
        let dir = queue.manager.checked_dir(row)?;
        assert_eq!(fs::read_dir(dir)?.count(), 1); // manifest only
        sources.change(
            Change::Replace {
                catalog: None,
                source_id: comic.id.source_id.clone(),
                script: SCRIPT.replace("length:7", "length:1"),
            },
            2,
            &HashSet::new(),
        )?;
        queue.manager.resume(&comic.id, &ep.id);
        wait_for(&rt, &mut queue, |tasks| {
            tasks[0].status == Status::Completed
        })?;
        stop(queue)
    })
}

#[test]
fn pause_and_remove_free_slots_before_source_replies() -> Result<()> {
    with_library("slots", |paths, db, mut sources| {
        let rt = sources.runtime.clone();
        let mut mock = MockServer::start(paths, &mut sources, SCRIPT)?;
        let mut queue = DownloadManager::start(db.clone(), &paths.downloads_dir(), Some(sources))?;
        let comic = book();
        let parts = [chapter(1), chapter(2), chapter(3), chapter(4)];
        queue.manager.enqueue_chapters(&comic, &parts);
        mock.expect_full_slots(&rt, ["/ep1/", "/ep2/"])?;
        let paused = queue.manager.store.chapter_dir(&comic.id, &parts[0].id);
        let removed = queue.manager.store.chapter_dir(&comic.id, &parts[1].id);
        let manifest = fs::read(paused.join("manifest.json"))?;
        queue.manager.pause(&comic.id, &parts[0].id);
        queue.manager.remove(&comic.id, &parts[1].id);
        mock.expect_full_slots(&rt, ["/ep3/", "/ep4/"])?;
        mock.release.send(true)?;
        wait_for(&rt, &mut queue, |tasks| {
            tasks.len() == 3
                && tasks[0].status == Status::Paused
                && tasks[1..].iter().all(|t| t.status == Status::Completed)
        })?;
        stop(queue)?;
        assert_eq!(fs::read(paused.join("manifest.json"))?, manifest);
        assert_eq!(fs::read_dir(paused)?.count(), 1);
        assert!(!removed.exists());
        let rows = db.list_download_tasks()?;
        assert_eq!(rows.len(), 3);
        assert!(rows.iter().any(|t| t.chapter_id == parts[0].id
            && t.status == Status::Paused
            && t.completed_pages == 0));
        Ok(())
    })
}

#[test]
fn immediate_resume_cancels_stalled_page_list_for_same_chapter() -> Result<()> {
    with_library("page-list", |paths, db, mut sources| {
        let rt = sources.runtime.clone();
        let script = SCRIPT.replace(
            "loadEp:(id,ep)=>(",
            "loadEp:async (id,ep)=>(await Network.get('https://'+ep+'.demo/'+ep+'/list'),",
        );
        let mut mock = MockServer::start(paths, &mut sources, &script)?;
        let queue = DownloadManager::start(db.clone(), &paths.downloads_dir(), Some(sources))?;
        let comic = book();
        let ep = chapter(1);
        queue.manager.enqueue_chapter(&comic, &ep);
        assert_eq!(mock.next_request(&rt)?, "/ep1/list");
        let dir = queue.manager.store.chapter_dir(&comic.id, &ep.id);
        let before = fs::read(dir.join("manifest.json"))?;
        queue.manager.pause(&comic.id, &ep.id);
        queue.manager.resume(&comic.id, &ep.id);
        assert_eq!(mock.next_request(&rt)?, "/ep1/list");
        stop(queue)?;
        assert_eq!(fs::read(dir.join("manifest.json"))?, before);
        assert_eq!(db.list_download_tasks()?[0].status, Status::Paused);
        Ok(())
    })
}

#[test]
fn shutdown_joins_with_stalled_http_and_persists_pause() -> Result<()> {
    with_library("shutdown", |paths, db, mut sources| {
        let rt = sources.runtime.clone();
        let mut mock = MockServer::start(paths, &mut sources, SCRIPT)?;
        let queue = DownloadManager::start(db.clone(), &paths.downloads_dir(), Some(sources))?;
        queue.manager.enqueue_chapter(&book(), &chapter(1));
        mock.next_request(&rt)?;
        queue.manager.shutdown();
        rt.block_on(async {
            timeout(
                Duration::from_millis(1500),
                tokio::task::spawn_blocking(move || queue.worker.join()),
            )
            .await
        })??
        .map_err(|_| anyhow::anyhow!("download worker panicked"))?;
        let rows = db.list_download_tasks()?;
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].status, Status::Paused);
        assert_eq!(rows[0].completed_pages, 0);
        Ok(())
    })
}

fn replace_transform(sources: &SourceManager) -> Result<()> {
    sources.change(
        Change::Replace {
            catalog: None,
            source_id: book().id.source_id,
            script: SCRIPT.replace("copyRange(1,", "copyRange(0,"),
        },
        2,
        &HashSet::new(),
    )?;
    Ok(())
}

#[test]
fn resume_after_transform_change_refetches_every_page_at_identical_urls() -> Result<()> {
    with_library("transform", |paths, db, mut sources| {
        let rt = sources.runtime.clone();
        let mock = MockServer::start(paths, &mut sources, SCRIPT)?;
        let mut queue = DownloadManager::start(db, &paths.downloads_dir(), Some(sources.clone()))?;
        let comic = book();
        let ep = chapter(0);
        queue.manager.enqueue_chapter(&comic, &ep);
        wait_for(&rt, &mut queue, |tasks| {
            tasks.first().is_some_and(|t| t.completed_pages == 1)
        })?;
        queue.manager.pause(&comic.id, &ep.id);
        wait_for(&rt, &mut queue, |tasks| tasks[0].status == Status::Paused)?;
        let dir = queue.manager.checked_dir(&queue.manager.tasks()[0])?;
        assert_eq!(
            image::open(dir.join("0001.png"))?.to_rgba8().as_raw(),
            &[0, 0, 255, 255]
        );
        replace_transform(&sources)?;
        queue.manager.resume(&comic.id, &ep.id);
        mock.release.send(true)?;
        wait_for(&rt, &mut queue, |tasks| {
            tasks[0].status == Status::Completed
        })?;
        let pages = queue
            .manager
            .offline_chapter_pages(&comic.id, &ep.id)
            .context("offline chapter")?;
        assert_eq!(pages.len(), 7);
        for page in pages {
            let PageLocation::LocalFile { path } = page.location else {
                anyhow::bail!("missing local page")
            };
            assert_eq!(image::open(path)?.to_rgba8().as_raw(), &[255, 0, 0, 255]);
        }
        stop(queue)
    })
}

#[test]
fn replaced_source_cannot_commit_in_flight_images() -> Result<()> {
    with_library("stale", |paths, db, mut sources| {
        let rt = sources.runtime.clone();
        let mut mock = MockServer::start(paths, &mut sources, SCRIPT)?;
        let mut queue = DownloadManager::start(db, &paths.downloads_dir(), Some(sources.clone()))?;
        queue.manager.enqueue_chapter(&book(), &chapter(1));
        mock.next_request(&rt)?;
        replace_transform(&sources)?;
        mock.release.send(true)?;
        let failed = wait_for_failure(&rt, &mut queue)?;
        assert_eq!(failed.completed_pages, 0);
        assert!(
            failed
                .error
                .as_deref()
                .is_some_and(|s| s.contains("漫画源已变更"))
        );
        let dir = queue.manager.checked_dir(&queue.manager.tasks()[0])?;
        assert_eq!(fs::read_dir(&dir)?.count(), 1);
        queue.manager.clear_failed();
        wait_for(&rt, &mut queue, <[DownloadTask]>::is_empty)?;
        assert!(!dir.exists());
        stop(queue)
    })
}

#[test]
fn resume_refetches_changed_first_url_with_same_page_count() -> Result<()> {
    with_library("revision", |paths, db, mut sources| {
        let rt = sources.runtime.clone();
        let mut mock = MockServer::start(paths, &mut sources, SCRIPT)?;
        let mut queue = DownloadManager::start(db, &paths.downloads_dir(), Some(sources.clone()))?;
        let comic = book();
        let ep = chapter(0);
        queue.manager.enqueue_chapter(&comic, &ep);
        wait_for(&rt, &mut queue, |tasks| {
            tasks.first().is_some_and(|t| t.completed_pages == 1)
        })?;
        queue.manager.pause(&comic.id, &ep.id);
        wait_for(&rt, &mut queue, |tasks| tasks[0].status == Status::Paused)?;
        mock.release.send(true)?;
        sources.change(
            Change::Replace {
                catalog: None,
                source_id: comic.id.source_id.clone(),
                script: SCRIPT
                    .replace("+i+", r#"+(i===0?"new":i)+"#)
                    .replace("copyRange(1,", "copyRange(0,"),
            },
            2,
            &HashSet::new(),
        )?;
        queue.manager.resume(&comic.id, &ep.id);
        wait_for(&rt, &mut queue, |tasks| {
            tasks[0].status == Status::Completed
        })?;
        let dir = queue.manager.checked_dir(&queue.manager.tasks()[0])?;
        assert_eq!(
            image::open(dir.join("0001.png"))?.to_rgba8().as_raw(),
            &[255, 0, 0, 255]
        );
        let mut hits = vec![];
        while let Ok(path) = mock.requests.try_recv() {
            hits.push(path);
        }
        assert!(hits.iter().any(|p| p == "/ep0/new?name=fake.jpg"));
        stop(queue)
    })
}

#[test]
fn failed_repair_stays_protected_across_restart_until_explicit_remove() -> Result<()> {
    with_library("repair", |paths, db, mut sources| {
        let rt = sources.runtime.clone();
        let mock = MockServer::start(paths, &mut sources, SCRIPT)?;
        mock.release.send(true)?;
        let comic = book();
        let ep = chapter(0);
        let mut queue =
            DownloadManager::start(db.clone(), &paths.downloads_dir(), Some(sources.clone()))?;
        queue.manager.enqueue_chapter(&comic, &ep);
        wait_for(&rt, &mut queue, |tasks| {
            tasks.first().is_some_and(|t| t.status == Status::Completed)
        })?;
        let dir = queue.manager.checked_dir(&queue.manager.tasks()[0])?;
        let saved = fs::read(dir.join("0001.png"))?;
        fs::remove_file(dir.join("0007.png"))?;
        assert!(
            queue
                .manager
                .offline_chapter_pages(&comic.id, &ep.id)
                .is_none()
        );
        assert_eq!(wait_for_failure(&rt, &mut queue)?.completed_pages, 7);
        sources.change(
            Change::Replace {
                catalog: None,
                source_id: comic.id.source_id.clone(),
                script: SCRIPT
                    .replace("modifyImage:", "unused:")
                    .replace("fake.jpg", "error.html"),
            },
            2,
            &HashSet::new(),
        )?;
        queue.manager.resume(&comic.id, &ep.id);
        assert_eq!(wait_for_failure(&rt, &mut queue)?.completed_pages, 0);
        stop(queue)?;
        let mut queue = DownloadManager::start(db.clone(), &paths.downloads_dir(), None)?;
        queue.manager.clear_failed();
        let update = rt
            .block_on(async { timeout(Duration::from_secs(3), queue.updates.recv()).await })?
            .context("protected repair notification")?;
        assert!(matches!(update, Update::Error(e) if e.contains("已保留")));
        assert_eq!(fs::read(dir.join("0001.png"))?, saved);
        queue.manager.remove(&comic.id, &ep.id);
        wait_for(&rt, &mut queue, <[DownloadTask]>::is_empty)?;
        assert!(!dir.exists());
        stop(queue)
    })
}

#[test]
#[cfg(windows)]
fn locked_manifest_preserves_completed_download_on_restart_recheck_and_enqueue() -> Result<()> {
    use std::os::windows::fs::OpenOptionsExt;

    with_library("locked", |paths, db, mut sources| {
        let rt = sources.runtime.clone();
        let mock = MockServer::start(paths, &mut sources, SCRIPT)?;
        mock.release.send(true)?;
        let comic = book();
        let ep = chapter(0);
        let mut queue =
            DownloadManager::start(db.clone(), &paths.downloads_dir(), Some(sources.clone()))?;
        queue.manager.enqueue_chapter(&comic, &ep);
        wait_for(&rt, &mut queue, |tasks| {
            tasks.first().is_some_and(|t| t.status == Status::Completed)
        })?;
        let task = queue.manager.tasks()[0].clone();
        let dir = queue.manager.checked_dir(&task)?;
        stop(queue)?;

        let manifest = dir.join("manifest.json");
        let saved = fs::read(&manifest)?;
        let lock = fs::OpenOptions::new()
            .read(true)
            .share_mode(0)
            .open(&manifest)?;
        let mut queue = DownloadManager::start(db.clone(), &paths.downloads_dir(), Some(sources))?;
        assert_eq!(queue.manager.tasks(), std::slice::from_ref(&task));
        assert_eq!(
            queue
                .manager
                .downloaded_detail(&comic.id)
                .context("offline detail")?
                .chapters[0]
                .id,
            ep.id
        );
        assert!(
            queue
                .manager
                .offline_chapter_pages(&comic.id, &ep.id)
                .is_none()
        );
        queue.manager.enqueue_chapter(&comic, &ep);
        for _ in 0..3 {
            let update = rt
                .block_on(async { timeout(Duration::from_secs(3), queue.updates.recv()).await })?
                .context("temporary failure notification")?;
            assert!(matches!(update, Update::Error(e) if e.contains("暂时无法验证")));
        }
        queue.manager.clear_failed();
        stop(queue)?;
        assert_eq!(db.list_download_tasks()?, std::slice::from_ref(&task));
        drop(lock);
        assert_eq!(fs::read(&manifest)?, saved);
        let queue = DownloadManager::start(db.clone(), &paths.downloads_dir(), None)?;
        assert_eq!(
            queue
                .manager
                .offline_chapter_pages(&comic.id, &ep.id)
                .context("offline pages")?
                .len(),
            7
        );
        stop(queue)?;

        // A stale SQLite row alone cannot establish that a directory is disposable.
        let mut stale = task;
        stale.status = Status::Failed;
        stale.completed_pages -= 1;
        db.upsert_download_task(&stale)?;
        for locked in [false, true] {
            let _lock = locked
                .then(|| {
                    fs::OpenOptions::new()
                        .read(true)
                        .share_mode(0)
                        .open(&manifest)
                })
                .transpose()?;
            let queue = DownloadManager::start(db.clone(), &paths.downloads_dir(), None)?;
            queue.manager.clear_failed();
            stop(queue)?;
            assert_eq!(db.list_download_tasks()?, std::slice::from_ref(&stale));
            assert!(dir.join("0001.png").is_file());
        }
        assert_eq!(fs::read(&manifest)?, saved);
        Ok(())
    })
}

#[test]
fn offline_detail_keeps_source_order_and_groups_without_source_services() -> Result<()> {
    with_library("order", |paths, db, mut sources| {
        let rt = sources.runtime.clone();
        let mock = MockServer::start(paths, &mut sources, SCRIPT)?;
        mock.release.send(true)?;
        let mut queue = DownloadManager::start(db.clone(), &paths.downloads_dir(), Some(sources))?;
        let comic = book();
        for order in [3, 1] {
            let mut ep = chapter(order);
            ep.group = Some(format!("Volume {order}"));
            queue.manager.enqueue_chapter(&comic, &ep);
            wait_for(&rt, &mut queue, |tasks| {
                tasks
                    .iter()
                    .any(|t| t.chapter_id == ep.id && t.status == Status::Completed)
            })?;
        }
        let live = queue
            .manager
            .downloaded_detail(&comic.id)
            .context("live detail")?;
        stop(queue)?;
        let mut queue = DownloadManager::start(db.clone(), &paths.downloads_dir(), None)?;
        let detail = queue
            .manager
            .downloaded_detail(&comic.id)
            .context("offline detail")?;
        assert_eq!(detail, live);
        assert_eq!(detail.chapters.len(), 2);
        for (ep, order) in detail.chapters.iter().zip([1, 3]) {
            assert_eq!(ep.order, order);
            assert_eq!(ep.id, chapter(order).id);
            assert_eq!(ep.group, Some(format!("Volume {order}")));
            assert_eq!(
                queue
                    .manager
                    .offline_chapter_pages(&comic.id, &ep.id)
                    .context("offline pages")?
                    .len(),
                7
            );
        }
        queue.manager.enqueue_chapter(&comic, &chapter(4));
        let update = rt
            .block_on(async { timeout(Duration::from_secs(5), queue.updates.recv()).await })?
            .context("enqueue error")?;
        assert!(matches!(update, Update::Error(e) if e.contains("漫画源服务不可用")));
        for ep in detail.chapters {
            queue.manager.remove(&comic.id, &ep.id);
        }
        wait_for(&rt, &mut queue, <[DownloadTask]>::is_empty)?;
        assert_eq!(db.list_download_tasks()?, []);
        stop(queue)
    })
}

#[test]
fn venera_pause_resume_offline_and_remove() -> Result<()> {
    with_library("venera", |paths, db, mut sources| {
        let rt = sources.runtime.clone();
        let MockServer {
            release,
            mut requests,
            server,
        } = MockServer::start(paths, &mut sources, SCRIPT)?;
        let mut queue =
            DownloadManager::start(db.clone(), &paths.downloads_dir(), Some(sources.clone()))?;
        let comic = book();
        let parts = [chapter(0), chapter(1), chapter(2)];
        let ep = &parts[0].id;
        queue.manager.enqueue_chapters(&comic, &parts);
        queue.manager.enqueue_chapter(&comic, &parts[0]);
        wait_for(&rt, &mut queue, |tasks| {
            tasks.len() == 3 && tasks[0].completed_pages == 1 && tasks[1].total_pages == 7
        })?;
        let tasks = queue.manager.tasks();
        assert_eq!(tasks[2].status, Status::Queued);
        let dir = queue.manager.checked_dir(&tasks[0])?;
        let other = queue.manager.checked_dir(&tasks[1])?;
        let mut hits = Vec::new();
        rt.block_on(async {
            timeout(Duration::from_secs(8), async {
                while hits.len() < 9 {
                    hits.push(requests.recv().await.context("request")?);
                }
                Ok::<_, anyhow::Error>(())
            })
            .await?
        })?;
        assert_eq!(hits.iter().filter(|p| p.starts_with("/ep0/")).count(), 5);
        assert_eq!(hits.iter().filter(|p| p.starts_with("/ep1/")).count(), 4);
        queue.manager.pause(&comic.id, ep);
        queue.manager.remove(&comic.id, &parts[1].id);
        queue.manager.pause_all();
        wait_for(&rt, &mut queue, |tasks| {
            tasks.len() == 2 && tasks.iter().all(|t| t.status == Status::Paused)
        })?;
        assert!(!other.exists());
        assert!(dir.join("0001.png").is_file());
        assert!(queue.manager.offline_chapter_pages(&comic.id, ep).is_none());
        assert_eq!(db.list_download_tasks()?.len(), 2);
        queue.manager.remove(&comic.id, &parts[2].id);
        wait_for(&rt, &mut queue, |tasks| tasks.len() == 1)?;
        release.send(true)?;
        stop(queue)?;
        let mut queue =
            DownloadManager::start(db.clone(), &paths.downloads_dir(), Some(sources.clone()))?;
        fs::write(dir.join("0002.png.part"), b"partial")?;
        fs::write(dir.join("manifest.json.part"), b"{")?;
        queue.manager.resume(&comic.id, ep);
        wait_for(&rt, &mut queue, |tasks| {
            tasks[0].status == Status::Completed
        })?;
        assert_eq!(queue.manager.tasks()[0].completed_pages, 7);
        while let Ok(path) = requests.try_recv() {
            hits.push(path);
        }
        assert_eq!(hits.iter().filter(|p| p.starts_with("/ep0/0?")).count(), 1);
        assert!(!other.exists());
        for entry in fs::read_dir(&dir)? {
            assert!(!entry?.file_name().to_string_lossy().ends_with(".part"));
        }
        let manifest: serde_json::Value =
            serde_json::from_slice(&fs::read(dir.join("manifest.json"))?)?;
        assert_eq!(manifest["completed"], true);
        assert_eq!(manifest["pages"][6], "0007.png");
        server.abort();
        assert!(rt.block_on(server).is_err_and(|e| e.is_cancelled()));
        let record = sources.installed()?.pop().context("installed source")?;
        sources.change(Change::Toggle(record), 2, &HashSet::new())?;
        assert!(sources.source(&comic.id.source_id).is_err());
        let pages = queue
            .manager
            .offline_chapter_pages(&comic.id, ep)
            .context("offline pages")?;
        assert_eq!(pages.len(), 7);
        for (index, page) in pages.iter().enumerate() {
            assert_eq!(page.index, index);
            assert!(matches!(page.location, PageLocation::LocalFile { .. }));
            let bytes = PageReader::default()
                .read_page_bytes_any(&page.location, None)
                .map_err(anyhow::Error::msg)?;
            let pixels = image::load_from_memory(&bytes)?.to_rgba8();
            assert_eq!(pixels.dimensions(), (1, 1));
            assert_eq!(pixels.as_raw(), &[0, 0, 255, 255]);
        }
        queue.manager.enqueue_chapter(&comic, &parts[0]);
        stop(queue)?;
        assert_eq!(db.list_download_tasks()?[0].status, Status::Completed);
        let mut queue =
            DownloadManager::start(db.clone(), &paths.downloads_dir(), Some(sources.clone()))?;
        let outside = paths.data_dir.join("keep");
        fs::write(&outside, b"keep")?;
        fs::remove_file(dir.join("0007.png"))?;
        assert!(queue.manager.offline_chapter_pages(&comic.id, ep).is_none());
        let update = rt
            .block_on(async { timeout(Duration::from_secs(5), queue.updates.recv()).await })?
            .context("missing file notification")?;
        queue.manager.apply(update)?;
        assert_eq!(queue.manager.tasks()[0].status, Status::Failed);
        assert_eq!(db.list_download_tasks()?[0].status, Status::Failed);
        queue.manager.clear_failed();
        let update = rt
            .block_on(async { timeout(Duration::from_secs(5), queue.updates.recv()).await })?
            .context("protected download notification")?;
        assert!(matches!(update, Update::Error(e) if e.contains("已保留")));
        assert!(dir.join("0001.png").is_file());
        queue.manager.remove(&comic.id, ep);
        wait_for(&rt, &mut queue, <[DownloadTask]>::is_empty)?;
        stop(queue)?;
        assert_eq!(db.list_download_tasks()?, []);
        assert!(!dir.exists());
        assert_eq!(fs::read(outside)?, b"keep");
        Ok(())
    })
}
