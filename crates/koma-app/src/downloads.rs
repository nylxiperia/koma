//! A single background writer owns all state transitions, files and SQLite
//! updates. Canceled jobs retain their slots until their source calls return,
//! but their replies can no longer change files or task state.
use std::{
    collections::{HashMap, HashSet, VecDeque},
    path::{Path, PathBuf},
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    thread,
};

use anyhow::{Result, ensure};
use koma_core::{
    Chapter, ChapterId, ComicDetail, ComicId, ComicSummary, DownloadStatus as Status, DownloadTask,
    PageLocation, PageRef, SourceId,
};
use koma_storage::{
    LibraryDb,
    downloads::{ChapterFiles, DownloadStore},
};
use tokio::{
    sync::{
        Semaphore,
        mpsc::{self, UnboundedReceiver, UnboundedSender},
    },
    task::{Id, JoinSet},
};

use crate::{sources::SourceManager, views::persistence::timestamp};

#[cfg(test)]
mod tests;

const CHAPTER_LIMIT: usize = 2;
const PAGE_LIMIT: usize = 4;
const VALIDATE_LIMIT: usize = 2;
type Key = (ComicId, ChapterId);

fn key(task: &DownloadTask) -> Key {
    (task.comic_id.clone(), task.chapter_id.clone())
}

fn running(status: Status) -> bool {
    matches!(status, Status::Queued | Status::Downloading)
}

enum Command {
    Enqueue(ComicId, String, Vec<Chapter>),
    Pause(Key),
    Resume(Key),
    Remove(Key),
    Recheck(Key),
    PauseAll,
    ResumeAll,
    ClearFailed,
    Shutdown,
}

pub enum Update {
    Changed(DownloadTask, Option<Box<Chapter>>),
    Removed(Key),
    Error(String),
}

pub struct Started {
    pub manager: DownloadManager,
    pub updates: UnboundedReceiver<Update>,
    pub worker: thread::JoinHandle<()>,
}

/// Lightweight handle for background offline-page reads and folder inspection.
#[derive(Clone)]
pub struct DownloadReader {
    store: DownloadStore,
    commands: UnboundedSender<Command>,
}

impl DownloadReader {
    /// For background jobs only. Revalidate the entire chapter on every open.
    pub fn offline_chapter_pages(&self, task: &DownloadTask) -> Option<Vec<PageRef>> {
        if task.status != Status::Completed {
            return None;
        }
        match self.store.pages(task) {
            Ok(pages) => Some(pages),
            Err(e) => {
                eprintln!("Opening downloaded chapter: {e}");
                if self.commands.send(Command::Recheck(key(task))).is_err() {
                    eprintln!("Download worker stopped");
                }
                None
            }
        }
    }

    pub fn checked_dir(&self, task: &DownloadTask) -> Result<PathBuf> {
        Ok(self.store.checked_dir(task)?)
    }
}

pub struct DownloadManager {
    tasks: Vec<DownloadTask>,
    index: HashMap<ComicId, HashMap<ChapterId, usize>>,
    completed: HashMap<Key, Chapter>,
    generation: u64,
    store: DownloadStore,
    commands: UnboundedSender<Command>,
}

impl DownloadManager {
    pub fn start(db: LibraryDb, root: &Path, sources: Option<SourceManager>) -> Result<Started> {
        let store = DownloadStore::open(root)?;
        let mut tasks = db.list_download_tasks()?;
        let mut completed = HashMap::new();
        for task in &mut tasks {
            if running(task.status) {
                task.status = Status::Paused;
                task.error = None;
                db.upsert_download_task(task)?;
            } else if task.status == Status::Completed {
                match store.completed_chapter_fast(task) {
                    Ok(chapter) => {
                        completed.insert(key(task), chapter);
                    }
                    Err(e) => {
                        task.status = Status::Failed;
                        task.error = Some(format!("本地章节不完整。{e}"));
                        db.upsert_download_task(task)?;
                    }
                }
            }
        }
        let mut index: HashMap<ComicId, HashMap<ChapterId, usize>> = HashMap::new();
        for (i, task) in tasks.iter().enumerate() {
            index
                .entry(task.comic_id.clone())
                .or_default()
                .insert(task.chapter_id.clone(), i);
        }
        let (commands, rx) = mpsc::unbounded_channel();
        let (tx, updates) = mpsc::unbounded_channel();
        let runtime = match &sources {
            Some(manager) => manager.runtime.clone(),
            None => Arc::new(tokio::runtime::Builder::new_current_thread().build()?),
        };
        let queue = Queue {
            db,
            sources,
            store: store.clone(),
            tx,
            tasks: tasks.iter().map(|t| (key(t), t.clone())).collect(),
            waiting: VecDeque::new(),
            active: HashMap::new(),
            jobs: JoinSet::new(),
            validate: Arc::new(Semaphore::new(VALIDATE_LIMIT)),
        };
        let worker = thread::Builder::new()
            .name("koma-downloads".into())
            .spawn(move || runtime.block_on(queue.run(rx)))?;
        Ok(Started {
            manager: Self {
                tasks,
                index,
                completed,
                generation: 0,
                store,
                commands,
            },
            updates,
            worker,
        })
    }

    pub fn generation(&self) -> u64 {
        self.generation
    }

    pub fn reader(&self) -> DownloadReader {
        DownloadReader {
            store: self.store.clone(),
            commands: self.commands.clone(),
        }
    }

    pub fn tasks(&self) -> &[DownloadTask] {
        &self.tasks
    }

    pub fn task(&self, comic: &ComicId, chapter: &ChapterId) -> Option<&DownloadTask> {
        let &slot = self.index.get(comic)?.get(chapter)?;
        self.tasks.get(slot)
    }

    fn rebuild_index(&mut self) {
        self.index.clear();
        for (i, task) in self.tasks.iter().enumerate() {
            self.index
                .entry(task.comic_id.clone())
                .or_default()
                .insert(task.chapter_id.clone(), i);
        }
    }

    // The local index is enough to supply the HUD, favorites and detail rows.
    // In particular, do not request a cover or wait for a source to restore.
    pub(crate) fn downloaded_detail(&self, comic: &ComicId) -> Option<ComicDetail> {
        let slots = self.index.get(comic)?;
        let title = slots
            .values()
            .filter_map(|&i| self.tasks.get(i).map(|task| (i, task)))
            .filter(|(_, task)| task.status == Status::Completed)
            .max_by(|(ia, a), (ib, b)| {
                (a.updated_at_unix, std::cmp::Reverse(*ia))
                    .cmp(&(b.updated_at_unix, std::cmp::Reverse(*ib)))
            })?
            .1
            .comic_title
            .clone();
        let mut chapters = self
            .completed
            .iter()
            .filter(|((id, _), _)| id == comic)
            .map(|(_, chapter)| chapter.clone())
            .collect::<Vec<_>>();
        chapters.sort_by(|a, b| (a.order, &a.title, &a.id.0).cmp(&(b.order, &b.title, &b.id.0)));
        Some(ComicDetail {
            summary: ComicSummary {
                id: comic.clone(),
                title,
                subtitle: None,
                cover: None,
                tags: vec![],
            },
            authors: vec![],
            description: None,
            chapters,
        })
    }

    /// Return the derived directory whose images may have changed.
    pub fn apply(&mut self, update: Update) -> Result<Option<PathBuf>> {
        let mut invalidate = None;
        match update {
            Update::Changed(task, chapter) => {
                let k = key(&task);
                if let Some(chapter) = chapter {
                    self.completed.insert(k, *chapter);
                    invalidate = Some(self.store.chapter_dir(&task.comic_id, &task.chapter_id));
                } else if self.completed.remove(&k).is_some() {
                    invalidate = Some(self.store.chapter_dir(&task.comic_id, &task.chapter_id));
                }
                if let Some(&slot) = self
                    .index
                    .get(&task.comic_id)
                    .and_then(|chapters| chapters.get(&task.chapter_id))
                {
                    self.tasks[slot] = task;
                } else {
                    let slot = self.tasks.len();
                    self.index
                        .entry(task.comic_id.clone())
                        .or_default()
                        .insert(task.chapter_id.clone(), slot);
                    self.tasks.push(task);
                }
                self.generation += 1;
            }
            Update::Removed((comic, chapter)) => {
                let removed = self
                    .index
                    .get(&comic)
                    .and_then(|chapters| chapters.get(&chapter))
                    .copied();
                if let Some(slot) = removed {
                    self.tasks.remove(slot);
                    self.rebuild_index();
                }
                invalidate = Some(self.store.chapter_dir(&comic, &chapter));
                self.completed.remove(&(comic, chapter));
                self.generation += 1;
            }
            Update::Error(message) => anyhow::bail!(message),
        }
        Ok(invalidate)
    }

    /// For background jobs only. Revalidate the entire chapter on every open.
    #[cfg(test)]
    pub fn offline_chapter_pages(
        &self,
        comic_id: &ComicId,
        chapter_id: &ChapterId,
    ) -> Option<Vec<PageRef>> {
        let task = self.task(comic_id, chapter_id)?;
        self.reader().offline_chapter_pages(task)
    }

    #[cfg(test)]
    pub fn checked_dir(&self, task: &DownloadTask) -> Result<PathBuf> {
        Ok(self.store.checked_dir(task)?)
    }

    fn send(&self, command: Command) {
        if self.commands.send(command).is_err() {
            eprintln!("Download worker stopped");
        }
    }

    pub fn enqueue_chapter(&self, comic: &ComicSummary, chapter: &Chapter) {
        self.enqueue_chapters(comic, [chapter]);
    }

    pub fn enqueue_chapters<'a>(
        &self,
        comic: &ComicSummary,
        chapters: impl IntoIterator<Item = &'a Chapter>,
    ) {
        if comic.id.source_id.0 == SourceId::LOCAL {
            return;
        }
        self.send(Command::Enqueue(
            comic.id.clone(),
            comic.title.clone(),
            chapters.into_iter().cloned().collect(),
        ));
    }

    pub fn pause(&self, comic: &ComicId, chapter: &ChapterId) {
        self.send(Command::Pause((comic.clone(), chapter.clone())));
    }
    pub fn resume(&self, comic: &ComicId, chapter: &ChapterId) {
        self.send(Command::Resume((comic.clone(), chapter.clone())));
    }
    pub fn remove(&self, comic: &ComicId, chapter: &ChapterId) {
        self.send(Command::Remove((comic.clone(), chapter.clone())));
    }
    pub fn pause_all(&self) {
        self.send(Command::PauseAll);
    }
    pub fn resume_all(&self) {
        self.send(Command::ResumeAll);
    }
    pub fn clear_failed(&self) {
        self.send(Command::ClearFailed);
    }
    pub fn shutdown(&self) {
        self.send(Command::Shutdown);
    }
}

#[derive(Default)]
struct Active {
    jobs: HashSet<Id>,
    canceled: Arc<AtomicBool>,
    pending: VecDeque<(usize, PageRef)>,
    files: Option<ChapterFiles>,
}

enum Reply {
    Pages(Vec<PageRef>),
    Image(usize, Vec<u8>),
}

struct Queue {
    db: LibraryDb,
    sources: Option<SourceManager>,
    store: DownloadStore,
    tasks: HashMap<Key, DownloadTask>,
    waiting: VecDeque<Key>,
    active: HashMap<Key, Active>,
    jobs: JoinSet<Result<Reply>>,
    validate: Arc<Semaphore>,
    tx: UnboundedSender<Update>,
}

impl Queue {
    async fn run(mut self, mut commands: UnboundedReceiver<Command>) {
        loop {
            tokio::select! {
                biased;
                cmd = commands.recv() => match cmd {
                    Some(Command::Shutdown) | None => break,
                    Some(cmd) => self.command(cmd),
                },
                Some(result) = self.jobs.join_next_with_id(), if !self.jobs.is_empty() => {
                    let (id, reply) = match result {
                        Ok(pair) => pair,
                        Err(err) => (err.id(), Err(err.into())),
                    };
                    self.finish(id, reply);
                }
            }
            // A paused chapter can already be queued again while its previous
            // requests drain. Don't let it replace that generation's slots.
            while let Some(sources) = &self.sources
                && self.active.len() < CHAPTER_LIMIT
                && let Some(index) = self
                    .waiting
                    .iter()
                    .position(|k| !self.active.contains_key(k))
                && let Some(k) = self.waiting.remove(index)
            {
                let Some(task) = self.tasks.get(&k).filter(|t| t.status == Status::Queued) else {
                    continue;
                };
                let mut task = task.clone();
                task.status = Status::Downloading;
                let sources = sources.clone();
                let (comic, chapter) = k.clone();
                let active = self.active.entry(k).or_default();
                let canceled = active.canceled.clone();
                let job = self.jobs.spawn(async move {
                    ensure!(!canceled.load(Ordering::Acquire), "下载已取消。");
                    Ok(Reply::Pages(
                        sources.load_chapter_pages(&comic, &chapter).await?,
                    ))
                });
                active.jobs.insert(job.id());
                self.publish(task);
            }
        }
        self.pause_all();
        while let Some(result) = self.jobs.join_next().await {
            if let Err(e) = result {
                eprintln!("Finishing download worker: {e}");
            }
        }
    }

    fn cancel(&mut self, k: &Key) {
        self.waiting.retain(|queued| queued != k);
        if let Some(active) = self.active.get_mut(k) {
            active.canceled.store(true, Ordering::Release);
            active.pending.clear();
            active.files = None;
            if active.jobs.is_empty() {
                self.active.remove(k);
            }
        }
    }

    fn publish(&mut self, mut task: DownloadTask) {
        task.updated_at_unix = timestamp();
        let k = key(&task);
        if let Err(e) = self.db.upsert_download_task(&task) {
            self.cancel(&k);
            let message = format!("保存下载任务失败。{e}");
            task.status = Status::Failed;
            task.error = Some(message);
        }
        let chapter = if task.status == Status::Completed {
            self.active
                .remove(&k)
                .and_then(|a| a.files)
                .map(|f| Box::new(f.chapter()))
        } else {
            None
        };
        self.tasks.insert(k, task.clone());
        let _ = self.tx.send(Update::Changed(task, chapter));
    }

    fn enqueue(&mut self, mut task: DownloadTask, chapter: Option<&Chapter>) {
        let k = key(&task);
        if let Some(old) = self.tasks.get(&k) {
            if running(old.status)
                || (old.status == Status::Completed && self.store.pages(old).is_ok())
            {
                return;
            }
            task.completed_pages = old.completed_pages;
            task.total_pages = old.total_pages;
        }
        if let Some(chapter) = chapter
            && let Err(e) = self.store.record_chapter(&task, chapter)
        {
            task.status = Status::Failed;
            task.error = Some(format!("保存章节清单失败。{e}"));
            self.publish(task);
            return;
        }
        task.status = Status::Queued;
        task.error = None;
        self.waiting.push_back(k);
        self.publish(task);
    }

    fn pause(&mut self, k: &Key) {
        if let Some(mut task) = self.tasks.get(k).filter(|t| running(t.status)).cloned() {
            self.cancel(k);
            task.status = Status::Paused;
            self.publish(task);
        }
    }

    fn pause_all(&mut self) {
        self.waiting.clear();
        for k in self.keys_matching(running) {
            self.pause(&k);
        }
    }

    fn remove(&mut self, k: &Key) {
        let Some(mut task) = self.tasks.get(k).cloned() else {
            return;
        };
        self.cancel(k);
        let result = self.delete_task(&task);
        if let Err(e) = result {
            task.status = Status::Failed;
            task.error = Some(format!("删除下载失败。{e}"));
            self.publish(task);
        } else {
            self.tasks.remove(k);
            let _ = self.tx.send(Update::Removed(k.clone()));
        }
    }

    fn delete_task(&self, task: &DownloadTask) -> Result<()> {
        // An untrusted row must still be removable from the queue. Never
        // follow it, or guess a replacement directory to delete.
        if let Err(e) = self.store.remove(task) {
            if e.kind() != std::io::ErrorKind::InvalidData {
                return Err(e.into());
            }
            eprintln!("Discarding invalid download record without deleting files: {e}");
        }
        self.db
            .remove_download_task(&task.comic_id, &task.chapter_id)?;
        Ok(())
    }

    fn keys_matching(&self, matches: impl Fn(Status) -> bool) -> Vec<Key> {
        self.tasks
            .iter()
            .filter(|(_, t)| matches(t.status))
            .map(|(k, _)| k.clone())
            .collect()
    }

    fn resume(&mut self, k: &Key) {
        if let Some(task) = self
            .tasks
            .get(k)
            .filter(|t| matches!(t.status, Status::Paused | Status::Failed))
        {
            self.enqueue(task.clone(), None);
        }
    }

    fn command(&mut self, command: Command) {
        if self.sources.is_none()
            && matches!(
                command,
                Command::Enqueue(..) | Command::Resume(_) | Command::ResumeAll
            )
        {
            let _ = self
                .tx
                .send(Update::Error("漫画源服务不可用，无法开始下载。".into()));
            return;
        }
        match command {
            Command::Enqueue(comic, title, chapters) => {
                for chapter in chapters {
                    let task = DownloadTask {
                        comic_id: comic.clone(),
                        chapter_id: chapter.id.clone(),
                        comic_title: title.clone(),
                        chapter_title: chapter.title.clone(),
                        total_pages: chapter.page_count.unwrap_or_default(),
                        completed_pages: 0,
                        status: Status::Queued,
                        local_dir: self
                            .store
                            .chapter_dir(&comic, &chapter.id)
                            .to_string_lossy()
                            .into_owned(),
                        error: None,
                        updated_at_unix: timestamp(),
                    };
                    self.enqueue(task, Some(&chapter));
                }
            }
            Command::Pause(k) => self.pause(&k),
            Command::Resume(k) => self.resume(&k),
            Command::Remove(k) => self.remove(&k),
            Command::Recheck(k) => {
                // The reader uses a snapshot. Check the live task again in
                // case it has been removed or repaired in the meantime.
                if let Some(mut task) = self.tasks.get(&k).cloned()
                    && task.status == Status::Completed
                    && let Err(e) = self.store.pages(&task)
                {
                    task.status = Status::Failed;
                    task.error = Some(format!("本地章节不完整。{e}"));
                    self.publish(task);
                }
            }
            Command::PauseAll => self.pause_all(),
            Command::ResumeAll => {
                for k in self.keys_matching(|s| matches!(s, Status::Paused | Status::Failed)) {
                    self.resume(&k);
                }
            }
            Command::ClearFailed => {
                for k in self.keys_matching(|s| s == Status::Failed) {
                    self.remove(&k);
                }
            }
            Command::Shutdown => {}
        }
    }

    fn finish(&mut self, id: Id, reply: Result<Reply>) {
        let Some((k, active)) = self.active.iter_mut().find(|(_, a)| a.jobs.contains(&id)) else {
            return;
        };
        active.jobs.remove(&id);
        if active.canceled.load(Ordering::Acquire) {
            if active.jobs.is_empty() {
                let k = k.clone();
                self.active.remove(&k);
            }
            return;
        }
        let mut task = self.tasks[k].clone();
        match reply.and_then(|reply| active.accept(&mut task, reply, &self.store)) {
            Err(e) => {
                task.status = Status::Failed;
                task.error = Some(e.to_string());
            }
            Ok(()) if task.total_pages == task.completed_pages => task.status = Status::Completed,
            Ok(()) => {
                if let Some(sources) = &self.sources {
                    active.fill(&task, sources, &self.validate, &mut self.jobs);
                }
            }
        }
        if task.status == Status::Failed {
            self.cancel(&key(&task));
        }
        self.publish(task);
    }
}

impl Active {
    fn accept(
        &mut self,
        task: &mut DownloadTask,
        reply: Reply,
        store: &DownloadStore,
    ) -> Result<()> {
        match reply {
            Reply::Pages(pages) => {
                ensure!(!pages.is_empty(), "本话没有可下载的页面。");
                let files = store.prepare(task, &pages)?;
                self.pending = pages
                    .into_iter()
                    .enumerate()
                    .filter(|(i, _)| !files.has_page(*i))
                    .collect();
                self.files = Some(files);
            }
            Reply::Image(index, bytes) => {
                let files = self
                    .files
                    .as_mut()
                    .ok_or_else(|| anyhow::anyhow!("缺少章节清单"))?;
                store.save_page(task, files, index, &bytes)?;
                task.completed_pages += 1;
            }
        }
        Ok(())
    }

    fn fill(
        &mut self,
        task: &DownloadTask,
        sources: &SourceManager,
        validate: &Arc<Semaphore>,
        jobs: &mut JoinSet<Result<Reply>>,
    ) {
        while self.jobs.len() < PAGE_LIMIT
            && let Some((index, page)) = self.pending.pop_front()
        {
            let sources = sources.clone();
            let canceled = self.canceled.clone();
            let validate = validate.clone();
            let (comic, chapter) = key(task);
            let job = jobs.spawn(async move {
                let PageLocation::RemoteUrl { source_id, url } = page.location else {
                    anyhow::bail!("章节图片来源无效。")
                };
                ensure!(!canceled.load(Ordering::Acquire), "下载已取消。");
                let bytes = sources
                    .fetch_image(&source_id, &url, Some(&comic.raw_id), Some(&chapter.0))
                    .await
                    .map_err(anyhow::Error::msg)?;
                ensure!(!canceled.load(Ordering::Acquire), "下载已取消。");
                let _permit = validate
                    .acquire_owned()
                    .await
                    .map_err(|e| anyhow::anyhow!("图片校验信号量不可用。{e}"))?;
                ensure!(!canceled.load(Ordering::Acquire), "下载已取消。");
                let bytes = tokio::task::spawn_blocking(move || {
                    koma_imaging::validate_image_bytes(&bytes)
                        .map_err(|e| anyhow::anyhow!("第 {} 页图片解码失败。{e}", index + 1))?;
                    Ok::<_, anyhow::Error>(bytes)
                })
                .await??;
                Ok(Reply::Image(index, bytes))
            });
            self.jobs.insert(job.id());
        }
    }
}
