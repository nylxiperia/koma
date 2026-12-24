use boa_engine::{
    Context, JsString, JsValue, Source,
    ast::{Declaration, Expression, StatementListItem, scope::Scope},
    builtins::promise::PromiseState,
    interner::Interner,
    job::JobExecutor,
    js_string,
    object::builtins::JsPromise,
    parser::Parser,
};
use koma_core::{
    CategoryCatalog, ChapterId, ComicDetail, ComicSummary, ExploreContent, ExplorePageSpec,
    PageRef, SearchOptionGroup, SourceDescriptor, SourceId, SourcePageResult, SourceSettingSpec,
    SourceStateStore,
};
use serde::{Deserialize, de::DeserializeOwned};
use serde_json::{Value, json};
use std::{cell::RefCell, rc::Rc, sync::Arc, thread, time::Duration};
use tokio::{
    runtime::Builder,
    sync::{mpsc, oneshot},
    task::LocalSet,
    time::{Instant, timeout_at},
};

use crate::{
    HttpClient, SourceJsError, SourceJsResult,
    bridge::{self, Host, InstalledState},
    jobs::Jobs,
};

const DEFAULT_OPERATION_TIMEOUT: Duration = Duration::from_secs(45);

fn validate_id(id: &SourceId) -> SourceJsResult<()> {
    let key = &id.0;
    if key.trim().is_empty()
        || key.trim() != key
        || key.ends_with('.')
        || key.contains(['/', '\\', ':', '%'])
        || key.chars().any(char::is_control)
    {
        return Err(SourceJsError::Invalid("invalid source key".into()));
    }
    Ok(())
}

enum LoadMode {
    Inspect,
    Installed {
        state: InstalledState,
        http: Arc<HttpClient>,
        strict_init: bool,
    },
}

#[derive(Deserialize)]
struct Metadata {
    descriptor: SourceDescriptor,
    settings: Vec<SourceSettingSpec>,
    explore: Vec<ExplorePageSpec>,
    search: Vec<SearchOptionGroup>,
}

enum Reply {
    Json(Value),
    Image(Vec<u8>),
}
struct Command {
    deadline: Instant,
    op: &'static str,
    args: Value,
    reply: oneshot::Sender<SourceJsResult<Reply>>,
}

struct Worker {
    operation_timeout: Duration,
    tx: Option<mpsc::Sender<Command>>,
    thread: Option<thread::JoinHandle<()>>,
}

impl Drop for Worker {
    fn drop(&mut self) {
        self.tx.take();
        if let Some(worker) = self.thread.take()
            && worker.join().is_err()
        {
            eprintln!("Source worker terminated unexpectedly");
        }
    }
}

#[derive(Clone)]
pub struct VeneraSource {
    worker: Arc<Worker>,
    metadata: Arc<Metadata>,
}

impl VeneraSource {
    /// Inspect a fresh import without an installed record, persistent state or init jobs.
    /// The returned ID is untrusted until the caller validates the installation.
    pub async fn inspect_script_metadata(script: String) -> SourceJsResult<SourceDescriptor> {
        let source = Self::start(script, LoadMode::Inspect, DEFAULT_OPERATION_TIMEOUT).await?;
        Ok(source.descriptor())
    }

    /// Use the ID of the installed record, never a key inferred from the script.
    pub async fn load_from_script(
        source_id: SourceId,
        script: String,
        store: Arc<dyn SourceStateStore>,
        http: Arc<HttpClient>,
    ) -> SourceJsResult<Self> {
        Self::load_from_script_with_timeout(
            source_id,
            script,
            store,
            http,
            DEFAULT_OPERATION_TIMEOUT,
        )
        .await
    }

    /// A candidate must finish initialization successfully before replacing a working source.
    /// Restoring an installed source still tolerates transient offline errors.
    pub async fn load_candidate(
        source_id: SourceId,
        script: String,
        store: Arc<dyn SourceStateStore>,
        http: Arc<HttpClient>,
    ) -> SourceJsResult<Self> {
        validate_id(&source_id)?;
        let state = InstalledState {
            id: source_id,
            store,
        };
        Self::start(
            script,
            LoadMode::Installed {
                state,
                http,
                strict_init: true,
            },
            DEFAULT_OPERATION_TIMEOUT,
        )
        .await
    }

    pub async fn load_from_script_with_timeout(
        source_id: SourceId,
        script: String,
        store: Arc<dyn SourceStateStore>,
        http: Arc<HttpClient>,
        operation_timeout: Duration,
    ) -> SourceJsResult<Self> {
        validate_id(&source_id)?;
        let state = InstalledState {
            id: source_id,
            store,
        };
        Self::start(
            script,
            LoadMode::Installed {
                state,
                http,
                strict_init: false,
            },
            operation_timeout,
        )
        .await
    }

    async fn start(
        script: String,
        mode: LoadMode,
        operation_timeout: Duration,
    ) -> SourceJsResult<Self> {
        let deadline = operation_deadline(operation_timeout)?;
        let strict_init = match &mode {
            LoadMode::Inspect => None,
            LoadMode::Installed { strict_init, .. } => Some(*strict_init),
        };
        let (tx, rx) = mpsc::channel(32);
        let (ready, loaded) = oneshot::channel();
        let thread = thread::Builder::new()
            .name("koma-venera".into())
            .stack_size(8 * 1024 * 1024)
            .spawn(move || {
                let setup = || -> SourceJsResult<_> {
                    let rt = Builder::new_current_thread().enable_all().build()?;
                    let jobs = Rc::new(Jobs::default());
                    let mut ctx = jobs.context()?;
                    let (state, client) = match mode {
                        LoadMode::Installed { state, http, .. } => {
                            (Some(state), http.with_isolated_cookies()?)
                        }
                        LoadMode::Inspect => (None, HttpClient::new()?),
                    };
                    let metadata =
                        initialize(&mut ctx, &script, Host::new(state, Arc::new(client)))?;
                    Ok((rt, jobs, ctx, metadata))
                };
                match setup() {
                    Ok((rt, jobs, mut ctx, metadata)) => {
                        if ready.send(Ok(metadata)).is_ok() && strict_init.is_some() {
                            LocalSet::new().block_on(&rt, serve(&mut ctx, jobs, rx));
                        }
                    }
                    Err(err) => {
                        let _ = ready.send(Err(err));
                    }
                }
            })?;
        // Setup and init share a single budget. Until both finish, dropping tx
        // closes the worker without blocking the caller on a slow script.
        let metadata = timeout_at(deadline, loaded)
            .await
            .map_err(|_| SourceJsError::Timeout("load_from_script"))?
            .map_err(|_| SourceJsError::Stopped)??;
        if let Some(strict) = strict_init {
            send_request(&tx, "initialize", json!([strict]), deadline).await?;
        }
        let worker = Arc::new(Worker {
            operation_timeout,
            tx: Some(tx),
            thread: Some(thread),
        });
        Ok(Self {
            worker,
            metadata: Arc::new(metadata),
        })
    }

    pub fn descriptor(&self) -> SourceDescriptor {
        self.metadata.descriptor.clone()
    }
    pub fn settings_schema(&self) -> Vec<SourceSettingSpec> {
        self.metadata.settings.clone()
    }
    pub fn explore_pages(&self) -> Vec<ExplorePageSpec> {
        self.metadata.explore.clone()
    }
    pub fn search_options(&self) -> Vec<SearchOptionGroup> {
        self.metadata.search.clone()
    }

    async fn request(&self, op: &'static str, args: Value) -> SourceJsResult<Reply> {
        let tx = self.worker.tx.as_ref().ok_or(SourceJsError::Stopped)?;
        send_request(
            tx,
            op,
            args,
            operation_deadline(self.worker.operation_timeout)?,
        )
        .await
    }

    async fn call<T: DeserializeOwned>(&self, op: &'static str, args: Value) -> SourceJsResult<T> {
        match self.request(op, args).await? {
            Reply::Json(value) => Ok(serde_json::from_value(value)?),
            Reply::Image(_) => Err(SourceJsError::Invalid("expected source data".into())),
        }
    }

    pub async fn load_explore(
        &self,
        page_index: usize,
        page: u32,
        cursor: Option<String>,
    ) -> SourceJsResult<ExploreContent> {
        self.call("explore", json!([page_index, page, cursor]))
            .await
    }
    pub async fn load_latest(
        &self,
        page: u32,
        cursor: Option<String>,
    ) -> SourceJsResult<SourcePageResult<ComicSummary>> {
        self.call("latest", json!([page, cursor])).await
    }
    pub async fn load_category_catalog(&self) -> SourceJsResult<Option<CategoryCatalog>> {
        self.call("catalog", json!([])).await
    }
    pub async fn load_category_comics(
        &self,
        category: &str,
        param: Option<&str>,
        options: Vec<String>,
        page: u32,
        cursor: Option<String>,
    ) -> SourceJsResult<SourcePageResult<ComicSummary>> {
        self.call("category", json!([category, param, options, page, cursor]))
            .await
    }
    pub async fn search(
        &self,
        keyword: &str,
        options: Vec<String>,
        page: u32,
        cursor: Option<String>,
    ) -> SourceJsResult<SourcePageResult<ComicSummary>> {
        self.call("search", json!([keyword, options, page, cursor]))
            .await
    }
    pub async fn load_comic_detail(&self, raw_id: &str) -> SourceJsResult<ComicDetail> {
        self.call("detail", json!([raw_id, ChapterId::IMPLICIT_SINGLE]))
            .await
    }
    pub async fn load_chapter_pages(
        &self,
        raw_comic_id: &str,
        chapter_id: &str,
    ) -> SourceJsResult<Vec<PageRef>> {
        self.call("pages", json!([raw_comic_id, episode_id(chapter_id)]))
            .await
    }
    pub async fn fetch_image(
        &self,
        url: &str,
        comic_id: Option<&str>,
        ep_id: Option<&str>,
    ) -> SourceJsResult<Vec<u8>> {
        match self
            .request("image", json!([url, comic_id, ep_id.and_then(episode_id)]))
            .await?
        {
            Reply::Image(bytes) => Ok(bytes),
            Reply::Json(_) => Err(SourceJsError::Invalid("expected image data".into())),
        }
    }
    pub async fn run_setting_callback(&self, setting_key: &str) -> SourceJsResult<()> {
        self.call("callback", json!([setting_key])).await
    }
}

fn episode_id(id: &str) -> Option<&str> {
    (id != ChapterId::IMPLICIT_SINGLE).then_some(id)
}

fn operation_deadline(timeout: Duration) -> SourceJsResult<Instant> {
    Instant::now()
        .checked_add(timeout)
        .ok_or_else(|| SourceJsError::Invalid("operation timeout is too large".into()))
}

async fn send_request(
    tx: &mpsc::Sender<Command>,
    op: &'static str,
    args: Value,
    deadline: Instant,
) -> SourceJsResult<Reply> {
    timeout_at(deadline, async {
        let (reply, rx) = oneshot::channel();
        tx.send(Command {
            deadline,
            op,
            args,
            reply,
        })
        .await
        .map_err(|_| SourceJsError::Stopped)?;
        rx.await.map_err(|_| SourceJsError::Stopped)?
    })
    .await
    .map_err(|_| SourceJsError::Timeout(op))?
}

fn source_class(script: &str) -> SourceJsResult<String> {
    let mut interner = Interner::default();
    let ast = Parser::new(Source::from_bytes(script))
        .parse_script(&Scope::new_global(), &mut interner)
        .map_err(|e| SourceJsError::Script(e.to_string()))?;
    for statement in ast.statements().statements() {
        if let StatementListItem::Declaration(decl) = statement
            && let Declaration::ClassDeclaration(class) = decl.as_ref()
            && let Some(Expression::Identifier(parent)) = class.super_ref()
            && interner.get("ComicSource") == Some(parent.sym())
            && let Some(name) = interner.resolve(class.name().sym())
        {
            return Ok(name.to_string());
        }
    }
    Err(SourceJsError::Invalid(
        "missing class extending ComicSource".into(),
    ))
}

fn initialize(ctx: &mut Context, script: &str, host: Host) -> SourceJsResult<Metadata> {
    let name = source_class(script)?;
    host.install(ctx)?;
    ctx.eval(Source::from_bytes(include_str!("adapter.js")))?;
    ctx.eval(Source::from_bytes(script))?;
    // Read the instance directly before trusting anything returned by the JS adapter.
    let declared = ctx
        .eval(Source::from_bytes(&format!(
            "globalThis.__koma_source=new {name}(); __koma_source.key"
        )))?
        .as_string()
        .ok_or_else(|| SourceJsError::Invalid("missing source key".into()))?;
    bridge::host(ctx)?.verify_key(&declared.to_std_string_lossy())?;
    let metadata = ctx.eval(Source::from_bytes("__metadata(__koma_source)"))?;
    let metadata: Metadata = serde_json::from_value(metadata.to_json(ctx)?.unwrap_or_default())?;
    validate_id(&metadata.descriptor.id)?;
    bridge::host(ctx)?.verify_key(&metadata.descriptor.id.0)?;
    Ok(metadata)
}

fn invoke(ctx: &mut Context, command: &Command) -> SourceJsResult<JsPromise> {
    let function = ctx
        .global_object()
        .get(js_string!("__koma_call"), ctx)?
        .as_callable()
        .ok_or_else(|| SourceJsError::Script("missing dispatcher".into()))?;
    let args = [
        JsString::from(command.op).into(),
        JsValue::from_json(&command.args, ctx)?,
    ];
    function
        .call(&JsValue::undefined(), &args, ctx)?
        .as_promise()
        .ok_or_else(|| SourceJsError::Script("expected source promise".into()))
}

fn finish(ctx: &mut Context, op: &str, state: PromiseState) -> SourceJsResult<Reply> {
    match state {
        PromiseState::Fulfilled(v) if op == "image" => Ok(Reply::Image(bridge::bytes(&v)?)),
        PromiseState::Fulfilled(v) => Ok(Reply::Json(v.to_json(ctx)?.unwrap_or_default())),
        PromiseState::Rejected(v) => Err(SourceJsError::Script(format!(
            "{op}: {}",
            v.to_string(ctx)?.to_std_string_lossy()
        ))),
        PromiseState::Pending => Err(SourceJsError::Script("unsettled promise".into())),
    }
}

async fn serve(ctx: &mut Context, jobs: Rc<Jobs>, mut rx: mpsc::Receiver<Command>) {
    let cell = RefCell::new(ctx);
    let mut running = Vec::new();
    let mut pending = Vec::<(JsPromise, Command)>::new();
    loop {
        if let Err(err) = jobs.clone().run_jobs(&mut cell.borrow_mut()) {
            eprintln!("Source job failed: {err}");
        }
        jobs.report_rejections();
        let mut i = 0;
        while i < pending.len() {
            let (promise, cmd) = &pending[i];
            if cmd.reply.is_closed() || Instant::now() >= cmd.deadline {
                let (_, cmd) = pending.swap_remove(i);
                let _ = cmd.reply.send(Err(SourceJsError::Timeout(cmd.op)));
                continue;
            }
            let state = promise.state();
            if matches!(state, PromiseState::Pending) && (!running.is_empty() || !jobs.is_idle()) {
                i += 1;
            } else {
                let (_, cmd) = pending.swap_remove(i);
                let _ = cmd
                    .reply
                    .send(finish(&mut cell.borrow_mut(), cmd.op, state));
            }
        }
        let deadline = pending.iter().map(|(_, cmd)| cmd.deadline).min();
        tokio::select! {
            cmd = rx.recv() => {
                let Some(cmd) = cmd else { break };
                if cmd.reply.is_closed() || Instant::now() >= cmd.deadline {
                    let _ = cmd.reply.send(Err(SourceJsError::Timeout(cmd.op)));
                    continue;
                }
                match invoke(&mut cell.borrow_mut(), &cmd) {
                    Ok(promise) => pending.push((promise, cmd)),
                    Err(err) => { let _ = cmd.reply.send(Err(err)); }
                }
            }
            result = jobs.next(&cell, &mut running, deadline) => {
                if let Err(err) = result { eprintln!("Native source job failed: {err}"); }
            }
        }
    }
}
