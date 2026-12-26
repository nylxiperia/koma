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
    CatchResultExt, Ctx, Function, Object, Promise, Value as JsValue, context::EvalOptions,
    function::Constructor, promise::PromiseState,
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
            .stack_size(8 * 1024 * 1024)
            .spawn(move || {
                let setup = || -> SourceJsResult<_> {
                    let rt = Builder::new_current_thread().enable_all().build()?;
                    let budget = Budget::new(deadline, closed);
                    let context = budget.context()?;
                    if let Some(installed) = &state {
                        worker_http.restore_cookies(installed, strict_init == Some(true));
                    }
                    Ok((rt, budget, context, Host::new(state, worker_http)))
                };
                match setup() {
                    Ok((rt, budget, context, host)) => context.with(|ctx| {
                        let jobs = Jobs::new(budget, operation_timeout);
                        let result = initialize(&ctx, &script, host, &jobs);
                        let result = if jobs.budget.expired() {
                            Err(SourceJsError::Timeout("load_from_script"))
                        } else {
                            result
                        };
                        let installed = result.is_ok() && strict_init.is_some();
                        if ready.send(result).is_ok() && installed {
                            LocalSet::new().block_on(&rt, serve(&ctx, &jobs, rx));
                        }
                    }),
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
) -> SourceJsResult<Metadata> {
    let name = source_class(script)?;
    let host = host.install(ctx, jobs).catch(ctx)?;
    ctx.eval::<(), _>(include_str!("adapter.js")).catch(ctx)?;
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
    ctx.globals().set("__koma_source", source).catch(ctx)?;
    let metadata: JsValue = ctx.eval("__metadata(__koma_source)").catch(ctx)?;
    let metadata: Metadata = serde_json::from_value(bridge::json(&metadata).catch(ctx)?)?;
    validate_id(&metadata.descriptor.id)?;
    host.verify_key(&metadata.descriptor.id.0)?;
    Ok(metadata)
}

fn invoke<'js>(ctx: &Ctx<'js>, command: &Command) -> SourceJsResult<Promise<'js>> {
    let function: Function = ctx.globals().get("__koma_call").catch(ctx)?;
    let args = ctx.json_parse(command.args.to_string()).catch(ctx)?;
    Ok(function.call((command.op, args)).catch(ctx)?)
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
        Ok(Reply::Image(bridge::bytes(&value).catch(ctx)?))
    } else {
        Ok(Reply::Json(bridge::json(&value).catch(ctx)?))
    }
}

async fn serve<'js>(ctx: &Ctx<'js>, jobs: &Jobs<'js>, mut rx: mpsc::Receiver<Command>) {
    let mut pending = Vec::<(Promise, Command, Operation)>::new();
    loop {
        if let Err(err) = jobs::drain(ctx) {
            eprintln!("Source job failed: {err}");
        }
        let mut i = 0;
        while i < pending.len() {
            let (promise, cmd, _) = &pending[i];
            let expired = cmd.expired();
            if !expired && promise.state() == PromiseState::Pending && !jobs.is_idle() {
                i += 1;
                continue;
            }
            let (promise, cmd, owner) = pending.swap_remove(i);
            jobs.activate(&owner);
            let result = if expired {
                Err(SourceJsError::Timeout(cmd.op))
            } else {
                finish(&promise, cmd.op)
            };
            cmd.complete(jobs, &owner, result);
        }
        jobs::report_rejections(ctx);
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
            cmd = rx.recv() => {
                let Some(cmd) = cmd else { break };
                if cmd.expired() {
                    let _ = cmd.reply.send(Err(SourceJsError::Timeout(cmd.op)));
                    continue;
                }
                let owner = jobs.begin(cmd.deadline);
                match invoke(ctx, &cmd) {
                    Ok(promise) => pending.push((promise, cmd, owner)),
                    Err(err) => cmd.complete(jobs, &owner, Err(err)),
                }
            }
            result = jobs.next() => {
                if let Err(err) = result.catch(ctx) { eprintln!("Native source job failed: {err}"); }
            }
            () = async { if let Some(at) = deadline { tokio::time::sleep_until(at).await; } },
                if deadline.is_some() => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use koma_core::CoreResult;

    struct EmptyStore;
    impl SourceStateStore for EmptyStore {
        fn load_data(&self, _: &str, _: &str) -> CoreResult<Option<Value>> {
            Ok(None)
        }
        fn save_data(&self, _: &str, _: &str, _: &Value) -> CoreResult<()> {
            Ok(())
        }
        fn delete_data(&self, _: &str, _: &str) -> CoreResult<()> {
            Ok(())
        }
        fn load_setting(&self, _: &str, _: &str) -> CoreResult<Option<Value>> {
            Ok(None)
        }
        fn save_setting(&self, _: &str, _: &str, _: &Value) -> CoreResult<()> {
            Ok(())
        }
    }

    #[tokio::test]
    async fn only_top_level_declarations_select_the_constructor() -> SourceJsResult<()> {
        let decoys = r"
            const text = `class Fake extends ComicSource {}`;
            const regex = /class Wrong extends ComicSource/;
            const expression = class Nested extends ComicSource {};
            { class Local extends ComicSource {} }
            /* class Comment extends ComicSource {} */
        ";
        assert!(matches!(
            VeneraSource::inspect_script_metadata(format!("{decoys} throw 'ran'")).await,
            Err(SourceJsError::Invalid(_))
        ));
        let class = r#"class /* name */ $漫画\u0031
            extends /* parent */ ComicSource {
                key = "test";
                view = new Uint8Array([1, 255, 0, 9]).subarray(1,3);
                name = Convert.hexEncode(this.view) + __convert("hex", false, this.view,
                    undefined, undefined, undefined, false);
            }"#;
        let meta = VeneraSource::inspect_script_metadata(format!("{decoys}{class}")).await?;
        assert_eq!(meta.name, "ff00ff00");
        Ok(())
    }

    #[tokio::test]
    async fn missing_login_cookie_reports_actionable_error_to_js() -> SourceJsResult<()> {
        let script = r#"class Login extends ComicSource {
            key = "test";
            account = { login: () => {
                Network.setCookies("https://example.org/", [new Cookie({name:"TSID", value:undefined})]);
            }};
        }"#;
        let source = VeneraSource::load_from_script(
            SourceId("test".into()),
            script.into(),
            Arc::new(EmptyStore),
            Arc::new(HttpClient::new()?),
        )
        .await?;
        let Err(error) = source.login("user", "password").await else {
            panic!("missing token accepted")
        };
        let message = error.to_string();
        assert!(
            message.contains("TSID")
                && message.contains("站点未返回登录凭证")
                && !message.contains("missing field"),
            "{message}"
        );
        Ok(())
    }

    #[tokio::test]
    async fn js_preserves_response_cookie_and_supplies_one_user_agent() -> SourceJsResult<()> {
        use tokio::{
            io::{AsyncBufReadExt, AsyncWriteExt, BufReader},
            net::TcpListener,
        };
        let listener = TcpListener::bind("127.0.0.1:0").await?;
        let http = Arc::new(HttpClient::for_loopback(listener.local_addr()?)?);
        let script = r#"class Login extends ComicSource {
            key = "test";
            account = { login: async () => {
                const url = "https://example.org/";
                await Network.get(url);
                Network.setCookies(url, [new Cookie({name:"TSID", value:undefined})]);
                Network.setCookies(url, [{name:"TSID", value:null}]);
                if ((await Network.getCookies(url))[0].value !== "from-server") throw "lost cookie";
                await Network.fetchBytes("GET", url, {"UsEr-AgEnT":"Test/123"});
            }};
        }"#;
        let source = VeneraSource::load_from_script(
            SourceId("test".into()),
            script.into(),
            Arc::new(EmptyStore),
            http.clone(),
        )
        .await?;
        let server = async {
            let default = concat!("Koma/", env!("CARGO_PKG_VERSION"));
            for expected in [default, "Test/123", default] {
                let (socket, _) = listener.accept().await?;
                let mut reader = BufReader::new(socket);
                let mut line = String::new();
                let mut agents = Vec::new();
                while reader.read_line(&mut line).await? != 0 && line != "\r\n" {
                    if let Some((name, value)) = line.split_once(':')
                        && name.eq_ignore_ascii_case("user-agent")
                    {
                        agents.push(value.trim().to_owned());
                    }
                    line.clear();
                }
                assert_eq!(agents, [expected]);
                reader.get_mut().write_all(b"HTTP/1.1 200 OK\r\nSet-Cookie: TSID=from-server; Path=/\r\nConnection: close\r\nContent-Length: 0\r\n\r\n").await?;
            }
            SourceJsResult::Ok(())
        };
        let login = async {
            source.login("user", "password").await?;
            http.fetch_text("https://example.org/script").await
        };
        tokio::try_join!(server, login)?;
        Ok(())
    }

    #[tokio::test]
    async fn binary_http_requests_run_concurrently() -> SourceJsResult<()> {
        use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
        use tokio::net::TcpListener;

        let listener = TcpListener::bind("127.0.0.1:0").await?;
        let script = r#"class Binary extends ComicSource {
            key = "test";
            settings = { run: { callback: async () => {
                const data = new Uint8Array([7, 255, 0, 128, 8]).subarray(1, 4);
                const send = () => Network.fetchBytes("POST", "https://example.org/", {}, data);
                const responses = await Promise.all([send(), send()]);
                for (const {body} of responses) {
                    if (!(body instanceof ArrayBuffer) || Convert.hexEncode(body) !== "ff0080")
                        throw "invalid response body";
                }
            }}};
        }"#;
        let source = VeneraSource::load_from_script_with_timeout(
            SourceId("test".into()),
            script.into(),
            Arc::new(EmptyStore),
            Arc::new(HttpClient::for_loopback(listener.local_addr()?)?),
            Duration::from_secs(3),
        )
        .await?;
        let server = async {
            // Withhold both responses until both requests are in flight.
            let mut sockets = Vec::new();
            for _ in 0..2 {
                let (socket, _) = listener.accept().await?;
                let mut reader = BufReader::new(socket);
                let mut line = String::new();
                while reader.read_line(&mut line).await? != 0 && line != "\r\n" {
                    line.clear();
                }
                let mut data = [0; 3];
                reader.read_exact(&mut data).await?;
                assert_eq!(data, [255, 0, 128]);
                sockets.push(reader.into_inner());
            }
            for mut socket in sockets {
                socket
                    .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 3\r\n\r\n\xff\x00\x80")
                    .await?;
            }
            SourceJsResult::Ok(())
        };
        tokio::try_join!(source.run_setting_callback("run"), server)?;
        Ok(())
    }

    #[tokio::test]
    async fn dropping_image_request_closes_idle_workers_http_connection() -> SourceJsResult<()> {
        use tokio::{
            io::{AsyncBufReadExt, AsyncReadExt, BufReader},
            net::TcpListener,
        };

        let listener = TcpListener::bind("127.0.0.1:0").await?;
        let source = VeneraSource::load_from_script(
            SourceId("test".into()),
            r#"class ImageSource extends ComicSource { key = "test"; }"#.into(),
            Arc::new(EmptyStore),
            Arc::new(HttpClient::for_loopback(listener.local_addr()?)?),
        )
        .await?;
        let request = async {
            let (stream, _) = listener.accept().await?;
            let mut reader = BufReader::new(stream);
            let mut line = String::new();
            while reader.read_line(&mut line).await? != 0 && line != "\r\n" {
                line.clear();
            }
            std::io::Result::Ok(reader)
        };
        let mut socket = tokio::select! {
            request = request => request?,
            result = source.fetch_image("https://demo/image", None, None) => panic!("early completion: {result:?}"),
        };
        // Keep the source alive without sending a command to wake its worker.
        let mut byte = [0];
        let closed = tokio::time::timeout(Duration::from_secs(2), socket.read(&mut byte)).await;
        assert!(
            matches!(closed, Ok(Ok(0))),
            "socket remained open: {closed:?}"
        );
        drop(source);
        Ok(())
    }

    async fn auth_fixture() -> SourceJsResult<VeneraSource> {
        let script = r#"class Auth extends ComicSource {
            key = "test";
            data = { account: ["user", "secret"] };
            loadData(k) { return this.data[k]; }
            deleteData(k) { delete this.data[k]; }
            attempts = 0;
            account = {
                login: () => {
                    if (++this.attempts === 1) throw "sync failure";
                    this.data.token = "renewed";
                },
                logout: async () => {
                    // A request started inside the logout window expires before it ends.
                    try { await __favorite_folders(this, null); } catch (_) {}
                },
            };
            favorites = {
                multiFolder: true,
                loadFolders: () => {
                    if (!this.data.token) throw "Login expired";
                    return { folders: { ok: "OK" } };
                }
            };
            settings = { check: { callback: () => {
                if (this.attempts || this.data.token || this.data.account) throw "late login";
            }}};
        }"#;
        VeneraSource::load_from_script(
            SourceId("test".into()),
            script.into(),
            Arc::new(EmptyStore),
            Arc::new(HttpClient::new()?),
        )
        .await
    }

    #[tokio::test]
    async fn synchronous_login_failure_does_not_poison_retry() -> SourceJsResult<()> {
        let source = auth_fixture().await?;
        assert!(source.load_favorite_folders(None).await.is_err());
        assert_eq!(source.load_favorite_folders(None).await?.folders.len(), 1);
        Ok(())
    }

    #[tokio::test]
    async fn logout_blocks_relogin_until_credentials_are_cleared() -> SourceJsResult<()> {
        let source = auth_fixture().await?;
        source.logout().await?;
        source.run_setting_callback("check").await
    }

    #[tokio::test]
    async fn runaway_callbacks_release_the_worker() -> SourceJsResult<()> {
        let script = r#"class Loops extends ComicSource {
            key = "test";
            settings = {
                sync: {callback: () => { while (true) {} }},
                async: {callback: async () => {
                    await new Promise(r => setTimeout(r, 1));
                    for (;;) {}
                }},
                microtasks: {callback: async () => { while (true) await 0; }},
                isolated: {callback: () => compute(() => { while (true) {} })},
                image: {callback: () => __modify(null, "for (;;) {}")},
                late: {callback: async () => {
                    await new Promise(r => setTimeout(r, 350));
                    this.late = true;
                }},
                ok: {callback: () => { if (this.late) throw "late callback"; }}
            };
        }"#;
        let source = VeneraSource::load_from_script_with_timeout(
            SourceId("test".into()),
            script.into(),
            Arc::new(EmptyStore),
            Arc::new(HttpClient::new()?),
            Duration::from_millis(250),
        )
        .await?;
        for key in ["late", "sync", "async", "microtasks", "isolated", "image"] {
            let result = source.run_setting_callback(key).await;
            assert!(
                matches!(result, Err(SourceJsError::Timeout("callback"))),
                "{key}: {result:?}"
            );
            source.run_setting_callback("ok").await?;
        }
        Ok(())
    }
}
