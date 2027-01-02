use koma_core::{
    CategoryCatalog, ChapterId, ComicDetail, ComicSummary, ExploreContent, ExplorePageSpec,
    FavoriteFoldersResult, PageRef, SearchOptionGroup, SourceAccountSpec, SourceDescriptor,
    SourceId, SourcePageResult, SourceSettingSpec, SourceStateStore,
};
use oxc_allocator::Allocator;
use oxc_ast::ast::{Expression, Statement};
use oxc_parser::Parser;
use oxc_span::SourceType;
use rquickjs::{
    CatchResultExt, Ctx, Function, Object, Promise, Value as JsValue,
    context::EvalOptions,
    function::{Constructor, Opt},
    promise::PromiseState,
};
use serde::{Deserialize, de::DeserializeOwned};
use serde_json::{Value, json};
use std::{rc::Rc, sync::Arc, thread, time::Duration};
use tokio::{
    runtime::Builder,
    sync::{mpsc, oneshot, watch},
    task::LocalSet,
    time::{Instant, timeout_at},
};

use crate::{
    HttpClient, SourceJsError, SourceJsResult,
    bridge::{self, Host, InstalledState},
    jobs::{self, Budget, Jobs, Operation},
};

const DEFAULT_OPERATION_TIMEOUT: Duration = Duration::from_secs(45);
const WORKER_STACK_SIZE: usize = 8 * 1024 * 1024;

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
    #[serde(default)]
    account: SourceAccountSpec,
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

impl Command {
    fn expired(&self) -> bool {
        self.reply.is_closed() || Instant::now() >= self.deadline
    }

    fn complete(self, jobs: &Jobs<'_>, owner: &Operation, result: SourceJsResult<Reply>) {
        let expired = self.expired();
        jobs.end(owner, expired);
        let _ = self.reply.send(if expired {
            Err(SourceJsError::Timeout(self.op))
        } else {
            result
        });
    }
}

struct Worker {
    operation_timeout: Duration,
    tx: Option<mpsc::Sender<Command>>,
    shutdown: Option<watch::Sender<()>>,
    thread: Option<thread::JoinHandle<()>>,
}

impl Drop for Worker {
    fn drop(&mut self) {
        self.shutdown.take();
        self.tx.take();
        if let Some(worker) = self.thread.take() {
            let join = move || {
                if worker.join().is_err() {
                    eprintln!("Source worker terminated unexpectedly");
                }
            };
            if let Ok(handle) = tokio::runtime::Handle::try_current() {
                handle.spawn_blocking(join);
            } else {
                join();
            }
        }
    }
}

#[derive(Clone)]
pub struct VeneraSource {
    worker: Arc<Worker>,
    metadata: Arc<Metadata>,
    http: Arc<HttpClient>,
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
        let (strict_init, state, client) = match mode {
            LoadMode::Inspect => (None, None, HttpClient::new()?),
            LoadMode::Installed {
                strict_init,
                state,
                http,
            } => (
                Some(strict_init),
                Some(state),
                http.with_isolated_cookies()?,
            ),
        };
        let http = Arc::new(client);
        let worker_http = http.clone();
        let (tx, rx) = mpsc::channel(32);
        let (ready, loaded) = oneshot::channel();
        let (shutdown, closed) = watch::channel(());
        let thread = thread::Builder::new()
            .name("koma-venera".into())
            .stack_size(WORKER_STACK_SIZE)
            .spawn(move || {
                let setup = || -> SourceJsResult<_> {
                    let rt = Builder::new_current_thread()
                        .thread_stack_size(WORKER_STACK_SIZE)
                        .enable_all()
                        .build()?;
                    let budget = Budget::new(deadline, closed);
                    let context = budget.context(256 * 1024 * 1024)?;
                    if let Some(installed) = &state {
                        worker_http.restore_cookies(installed, strict_init == Some(true))?;
                    }
                    Ok((rt, budget, context, Host::new(state, worker_http)))
                };
                match setup() {
                    Ok((rt, budget, context, host)) => context.with(|ctx| {
                        let jobs = Jobs::new(budget, operation_timeout);
                        let result = initialize(&ctx, &script, host, &jobs);
                        if jobs.budget.expired() {
                            let _ = ready.send(Err(SourceJsError::Timeout("load_from_script")));
                            return;
                        }
                        match result {
                            Ok((metadata, call)) => {
                                if ready.send(Ok(metadata)).is_ok() && strict_init.is_some() {
                                    LocalSet::new().block_on(&rt, serve(&ctx, &jobs, &call, rx));
                                }
                            }
                            Err(err) => {
                                let _ = ready.send(Err(err));
                            }
                        }
                    }),
                    Err(err) => {
                        let _ = ready.send(Err(err));
                    }
                }
            })?;
        // Setup and init share a single budget. Until both finish, dropping tx
        // closes the worker without blocking the caller on a slow script.
        let mut metadata = timeout_at(deadline, loaded)
            .await
            .map_err(|_| SourceJsError::Timeout("load_from_script"))?
            .map_err(|_| SourceJsError::Stopped)??;
        if let Some(strict) = strict_init {
            let Reply::Json(capabilities) =
                send_request(&tx, "initialize", json!([strict]), deadline).await?
            else {
                return Err(SourceJsError::Invalid(
                    "expected source capabilities".into(),
                ));
            };
            metadata.descriptor.capabilities = serde_json::from_value(capabilities)?;
        }
        let worker = Arc::new(Worker {
            operation_timeout,
            tx: Some(tx),
            shutdown: Some(shutdown),
            thread: Some(thread),
        });
        Ok(Self {
            worker,
            metadata: Arc::new(metadata),
            http,
        })
    }

    pub fn is_rate_limited(&self) -> bool {
        self.http.is_rate_limited()
    }

    pub fn same_worker(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.worker, &other.worker)
    }

    /// Retired workers can still have outstanding image requests. Their
    /// responses must never write cookies back after removal or replacement.
    pub fn detach_cookies(&self) {
        self.http.detach_cookies();
    }

    /// Drain cookie writes, keeping them paused during the transaction.
    /// A failed commit releases the writer without detaching the worker.
    pub fn retire_on_commit<T, E>(&self, commit: impl FnOnce() -> Result<T, E>) -> Result<T, E> {
        self.http.retire_on_commit(commit)
    }

    /// Serialize the store switch with cookie writes from init jobs.
    /// Merge the trusted snapshot only after isolated initialization succeeded.
    pub fn commit_candidate<E: From<SourceJsError>>(
        &self,
        live: Option<Value>,
        commit: impl FnOnce() -> Result<(), E>,
    ) -> Result<(), E> {
        self.http.commit_candidate(live, commit)
    }

    pub fn clear_cookies(&self) -> SourceJsResult<()> {
        self.http.clear_all_cookies()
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
    pub fn account_spec(&self) -> SourceAccountSpec {
        self.metadata.account.clone()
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
    pub async fn login(&self, account: &str, password: &str) -> SourceJsResult<bool> {
        self.call("login", json!([account, password])).await
    }
    pub async fn login_with_cookies(&self, values: Vec<String>) -> SourceJsResult<bool> {
        self.call("login_cookies", json!([values])).await
    }
    pub async fn logout(&self) -> SourceJsResult<()> {
        self.call("logout", json!([])).await
    }
    pub async fn is_logged(&self) -> SourceJsResult<bool> {
        self.call("is_logged", json!([])).await
    }
    pub async fn load_favorite_folders(
        &self,
        comic_id: Option<&str>,
    ) -> SourceJsResult<FavoriteFoldersResult> {
        self.call("favorite_folders", json!([comic_id])).await
    }
    pub async fn load_favorite_comics(
        &self,
        folder_id: Option<&str>,
        page: u32,
        cursor: Option<String>,
    ) -> SourceJsResult<SourcePageResult<ComicSummary>> {
        self.call("favorite_comics", json!([folder_id, page, cursor]))
            .await
    }
    pub async fn add_favorite_folder(&self, name: &str) -> SourceJsResult<()> {
        self.call("add_favorite_folder", json!([name])).await
    }

    pub async fn delete_favorite_folder(&self, folder_id: &str) -> SourceJsResult<()> {
        self.call("delete_favorite_folder", json!([folder_id]))
            .await
    }

    pub async fn add_or_del_favorite(
        &self,
        comic_id: &str,
        folder_id: Option<&str>,
        is_adding: bool,
    ) -> SourceJsResult<()> {
        self.call(
            "add_or_del_favorite",
            json!([comic_id, folder_id, is_adding]),
        )
        .await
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

fn source_class(script: &str) -> SourceJsResult<&str> {
    // QuickJS global lexical bindings aren't properties of globalThis. Only
    // look up an identifier parsed from a top-level class declaration.
    let allocator = Allocator::default();
    let parsed = Parser::new(&allocator, script, SourceType::script()).parse();
    if let Some(error) = parsed.diagnostics.first() {
        return Err(SourceJsError::Script(error.to_string()));
    }
    for statement in &parsed.program.body {
        if let Statement::ClassDeclaration(class) = statement
            && let Some(heritage) = &class.heritage
            && let Expression::Identifier(parent) = heritage.expression.without_parentheses()
            && parent.name == "ComicSource"
            && let Some(name) = &class.id
        {
            return Ok(name.span.source_text(script));
        }
    }
    Err(SourceJsError::Invalid(
        "missing class extending ComicSource".into(),
    ))
}

fn initialize<'js>(
    ctx: &Ctx<'js>,
    script: &str,
    host: Host,
    jobs: &Rc<Jobs<'js>>,
) -> SourceJsResult<(Metadata, Function<'js>)> {
    let name = source_class(script)?;
    let host = host.install(ctx, jobs).catch(ctx)?;
    let factory: Function = ctx.eval(include_str!("adapter.js")).catch(ctx)?;
    let queue = Rc::downgrade(jobs);
    let join_login = Function::new(
        ctx.clone(),
        move |ctx: Ctx<'js>, login: Opt<Function<'js>>| {
            queue
                .upgrade()
                .ok_or(rquickjs::Error::Unknown)?
                .join_login(&ctx, login.0)
        },
    )?;
    let adapter: Object = factory.call((join_login,)).catch(ctx)?;
    let metadata_fn: Function = adapter.get("metadata").catch(ctx)?;
    let call: Function = adapter.get("call").catch(ctx)?;
    let mut options = EvalOptions::default();
    options.strict = false;
    ctx.eval_with_options::<(), _>(script, options).catch(ctx)?;
    let constructor: Constructor = ctx.eval(name).catch(ctx)?;
    let source: Object = constructor.construct(()).catch(ctx)?;
    // Verify the actual instance before trusting anything from the adapter.
    let declared: JsValue = source.get("key").catch(ctx)?;
    let key = declared
        .as_string()
        .ok_or_else(|| SourceJsError::Invalid("missing source key".into()))?
        .to_string()?;
    host.verify_key(&key)?;
    let metadata: JsValue = metadata_fn.call((source,)).catch(ctx)?;
    let metadata: Metadata = serde_json::from_value(bridge::json(&metadata).catch(ctx)?)?;
    validate_id(&metadata.descriptor.id)?;
    host.verify_key(&metadata.descriptor.id.0)?;
    Ok((metadata, call))
}

struct Invocation<'js> {
    promise: Promise<'js>,
    cancel: Option<Function<'js>>,
}

fn invoke<'js>(
    ctx: &Ctx<'js>,
    function: &Function<'js>,
    command: &Command,
) -> SourceJsResult<Invocation<'js>> {
    let args = ctx.json_parse(command.args.to_string()).catch(ctx)?;
    // Cancelling a timer suppresses its callback, so a script-created wrapper
    // promise may never settle. Give the logout guard its own release signal.
    let (signal, cancel) = if command.op == "logout" {
        let (signal, resolve, _) = ctx.promise().catch(ctx)?;
        (Some(signal), Some(resolve))
    } else {
        (None, None)
    };
    let promise = function.call((command.op, args, signal)).catch(ctx)?;
    Ok(Invocation { promise, cancel })
}

fn finish(promise: &Promise<'_>, op: &str) -> SourceJsResult<Reply> {
    let ctx = promise.ctx();
    let value: JsValue = promise
        .result()
        .ok_or_else(|| SourceJsError::Script("unsettled promise".into()))?
        .catch(ctx)
        .map_err(|err| {
            SourceJsError::Script(format!("{op}: {}", crate::error::script_message(&err)))
        })?;
    if op == "image" {
        Ok(Reply::Image(bridge::required_bytes(&value).catch(ctx)?))
    } else {
        Ok(Reply::Json(bridge::json(&value).catch(ctx)?))
    }
}

async fn serve<'js>(
    ctx: &Ctx<'js>,
    jobs: &Jobs<'js>,
    call: &Function<'js>,
    mut rx: mpsc::Receiver<Command>,
) {
    let mut incoming: Option<Command> = None;
    let mut pending = Vec::<(Invocation, Command, Operation)>::new();
    loop {
        let unexpired_deadline = pending
            .iter()
            .filter(|(_, cmd, _)| !cmd.expired())
            .map(|(_, cmd, _)| cmd.deadline)
            .min();
        if let Some(deadline) = unexpired_deadline {
            jobs.set_deadline(Some(deadline));
            if let Err(err) = jobs::drain(ctx) {
                eprintln!("Source job failed: {err}");
            }
        } else if pending.is_empty() {
            // Bound post-cancellation cleanup microtasks so a runaway handler
            // cannot hold the worker for a full operation timeout.
            jobs.set_deadline(Some(jobs.cleanup_deadline()));
            if let Err(err) = jobs::drain(ctx) {
                eprintln!("Source job failed: {err}");
            }
        }
        let mut i = 0;
        let mut completed = false;
        while i < pending.len() {
            let (invocation, cmd, _) = &pending[i];
            let expired = cmd.expired();
            let unsettled = invocation.promise.state() == PromiseState::Pending;
            if !expired && unsettled && (!jobs.is_idle() || completed) {
                i += 1;
                continue;
            }
            let (invocation, cmd, owner) = pending.swap_remove(i);
            completed = true;
            if unsettled
                && let Some(cancel) = invocation.cancel
                && let Err(err) = cancel.call::<_, ()>(()).catch(ctx)
            {
                eprintln!("Failed to release logout guard: {err}");
            }
            let result = if expired {
                Err(SourceJsError::Timeout(cmd.op))
            } else {
                jobs.activate(&owner);
                finish(&invocation.promise, cmd.op)
            };
            cmd.complete(jobs, &owner, result);
        }
        jobs.reap_login();
        // Rejecting a cancelled job enqueues catch/finally microtasks even
        // when there are no other commands or native events to wake us.
        if completed {
            continue;
        }
        jobs::report_rejections(ctx);
        // A dropped receiver and its replacement command can become ready
        // together. Finish cancellation and cleanup before dispatching it.
        if let Some(cmd) = incoming.take() {
            if cmd.expired() {
                let _ = cmd.reply.send(Err(SourceJsError::Timeout(cmd.op)));
                continue;
            }
            let owner = jobs.begin(cmd.deadline);
            match invoke(ctx, call, &cmd) {
                Ok(invocation) => pending.push((invocation, cmd, owner)),
                Err(err) => cmd.complete(jobs, &owner, Err(err)),
            }
            continue;
        }
        let deadline = pending.iter().map(|(_, cmd, _)| cmd.deadline).min();
        tokio::select! {
            // Register the worker waker with every pending receiver. Dropping
            // a fetch must release its native jobs even on an idle worker.
            () = std::future::poll_fn(|cx| {
                for (_, cmd, _) in &mut pending {
                    if cmd.reply.poll_closed(cx).is_ready() {
                        return std::task::Poll::Ready(());
                    }
                }
                std::task::Poll::Pending
            }) => {}
            () = async { if let Some(at) = deadline { tokio::time::sleep_until(at).await; } },
                if deadline.is_some() => {}
            cmd = rx.recv() => {
                let Some(cmd) = cmd else { break };
                incoming = Some(cmd);
            }
            result = jobs.next() => {
                if let Err(err) = result.catch(ctx) { eprintln!("Native source job failed: {err}"); }
            }
        }
    }
}

#[cfg(test)]
mod tests;
