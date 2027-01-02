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
            const response = await Network.get(url);
            if (response.headers["set-cookie"] !== "TSID=from-server; Path=/\nnext=2; Path=/other" ||
                response.headers["x-list"] !== "one, two") throw "lost repeated headers";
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
            reader.get_mut().write_all(b"HTTP/1.1 200 OK\r\nSet-Cookie: TSID=from-server; Path=/\r\nSet-Cookie: next=2; Path=/other\r\nX-List: one\r\nX-List: two\r\nConnection: close\r\nContent-Length: 0\r\n\r\n").await?;
        }
        SourceJsResult::Ok(())
    };
    let login = async {
        source.login("user", "password").await?;
        http.fetch_script("https://example.org/script").await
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
            logout: () => sendMessage({method:"delay", time:100}),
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
    let during = async {
        assert!(source.load_favorite_folders(None).await.is_err());
        Ok(())
    };
    tokio::try_join!(biased; source.logout(), during)?;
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
            image: {callback: () => __modify(new ArrayBuffer(1), "for (;;) {}")},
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

#[tokio::test]
async fn direct_bridge_preserves_dom_and_image_values() -> SourceJsResult<()> {
    let script = r#"class Direct extends ComicSource {
        key = "test";
        name = (() => {
            const d = new HtmlDocument("<div __proto__='ok' class='a b'>??<b></b></div>");
            const element = d.querySelector("div");
            const attrs = element.attributes;
            if (element.text !== "??" || element.id !== null || d.querySelector("nope") !== null ||
                !Array.isArray(element.classNames) || element.classNames.join(",") !== "a,b" ||
                attrs.__proto__ !== "ok" || Object.getPrototypeOf(attrs) !== Object.prototype ||
                element.nodes[0].toElement() !== null || element.children.length !== 1 ||
                d.querySelectorAll("div")[0].key !== element.key) throw "bad DOM result";
            const msg = {method:"html",function:"querySelector",doc:undefined,key:d.key,query:"div"};
            if (__sync(msg) !== element.key) throw "undefined field";
            const png = Convert.decodeBase64("iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAQAAAC1HAwCAAAAC0lEQVR42mNk+A8AAQUBAScY42YAAAAASUVORK5CYII=");
            const Original = Image;
            Image = class {};
            __modify(png, input => {
                const image = Original.empty(2, 3);
                __modify(png, inner => inner.copyAndRotate90());
                try { __modify(png, () => { throw "nested failure"; }); } catch (_) {}
                if (input.width !== 1 || image.width !== 2 || image.height !== 3 ||
                    __sync({method:"image",function:"fillImageAt",key:image.key,image:image.key,x:0,y:0}) !== null)
                    throw "bad image result";
                return image;
            });
            Image = Original;
            for (const invalid of [
                () => __sync({...msg, doc:null}), () => d.querySelector("["),
                () => Image.empty(1, 2), () => new Image(0).width,
                () => __modify(null, x => x), () => Convert.hexEncode(undefined),
                () => __modify(png, () => Image.empty(1.5, 2)),
                () => __modify(png, () => Image.empty("2", 2)),
                () => __modify(png, () => Image.empty(2n, 1)),
                () => __modify(png, () => Image.empty(NaN, 1)),
            ]) {
                let failed = false;
                try { invalid(); } catch (_) { failed = true; }
                if (!failed) throw "invalid input accepted";
            }
            d.dispose();
            return "ok";
        })();
    }"#;
    let meta = VeneraSource::inspect_script_metadata(script.into()).await?;
    assert_eq!(meta.name, "ok");
    Ok(())
}

#[tokio::test]
async fn adapter_and_binary_conversion_ignore_global_overrides() -> SourceJsResult<()> {
    let script = r#"class Trusted extends ComicSource {
        key = "test";
        init() {
            this.initialized = true;
            this.timer = setInterval(() => { this.ticked = true; clearInterval(this.timer); }, 5);
            if (this.ticked) throw new Error("synchronous tick");
        }
        settings = { check: { callback: async () => {
            if (!this.initialized) throw "skipped init";
            await sendMessage({method:"delay", time:50});
            if (!this.ticked) throw "interval never fired";
            const data = new Uint8Array([0, 1, 255, 2]).subarray(1, 3);
            const words = new Uint16Array(new Uint8Array([0, 0, 1, 255, 2, 3]).buffer, 2, 1);
            Object.defineProperty(words, "byteOffset", { get(){ throw "spoofed offset"; } });
            if (Convert.hexEncode(data) !== "01ff" ||
                __convert("hex", false, words, null, undefined, undefined, false) !== "01ff" ||
                __convert("hex", false, data, null, undefined, undefined, false) !== "01ff")
                throw "wrong bytes";
        }}};
    }
    for (const key of ["__koma_call", "__koma_source", "__initialize", "__clear_all_cookies"]) {
        if (key in globalThis) throw "exposed " + key;
        globalThis[key] = () => { throw "hijacked " + key; };
    }
    globalThis.__buffer = () => { throw "hijacked buffer"; };
    SourceStateError = class {};
    "#;
    let source = VeneraSource::load_candidate(
        SourceId("test".into()),
        script.into(),
        Arc::new(EmptyStore),
        Arc::new(HttpClient::new()?),
    )
    .await?;
    source.run_setting_callback("check").await?;
    source.logout().await
}

#[tokio::test]
async fn compute_limits_and_job_capacity_reject_and_recover() -> SourceJsResult<()> {
    let script = r#"class Limited extends ComicSource {
        key = "test";
        settings = { check: { callback: async () => {
            const calls = Array.from({length:5}, () => compute(async () => {
                await sendMessage({method:"delay",time:75});
                return true;
            }));
            const results = await Promise.allSettled(calls);
            const failures = results.filter(r => r.status === "rejected");
            if (failures.length !== 1 || !String(failures[0].reason).includes("concurrency limit"))
                throw "compute capacity";
            let nested;
            try { await compute(() => compute(() => 42)); } catch (e) { nested = e; }
            if (!String(nested).includes("nested compute")) throw "recursion accepted";
            if (await compute(() => 42) !== 42) throw "compute permit leaked";

            const jobs = Array.from({length:257}, () => sendMessage({method:"delay",time:1}));
            const queue = await Promise.allSettled(jobs);
            if (queue.filter(r => r.status === "rejected").length !== 1 ||
                !String(queue[256].reason).includes("queue limit")) throw "queue capacity";
            await sendMessage({method:"delay",time:1});
        }}};
    }"#;
    let source = VeneraSource::load_from_script(
        SourceId("test".into()),
        script.into(),
        Arc::new(EmptyStore),
        Arc::new(HttpClient::new()?),
    )
    .await?;
    source.run_setting_callback("check").await
}

#[tokio::test]
async fn cancelled_login_rejects_native_wait_and_allows_retry_and_logout() -> SourceJsResult<()> {
    let script = r#"class Session extends ComicSource {
        key = "test";
        loadData() { return ["user", "secret"]; }
        account = {
            login: async () => {
                if (!this.started) {
                    this.started = true;
                    try { await sendMessage({method:"delay",time:30000}); }
                    catch (e) { this.aborted = e.name === "AbortError"; throw e; }
                    finally { this.cleaned = true; }
                }
                if (!this.cleaned || !this.aborted) throw "login did not unwind";
                this.active = true;
            },
            logout: () => { this.loggedOut = true; }
        };
        comic = { loadEp: () => {
            if (!this.active) throw "Login expired";
            return ["image"];
        }};
        settings = { check: { callback: () => { if (!this.loggedOut) throw "logout"; } } };
    }"#;
    let source = VeneraSource::load_from_script_with_timeout(
        SourceId("test".into()),
        script.into(),
        Arc::new(EmptyStore),
        Arc::new(HttpClient::new()?),
        Duration::from_secs(2),
    )
    .await?;
    let tx = source.worker.tx.as_ref().ok_or(SourceJsError::Stopped)?;
    let first = send_request(
        tx,
        "pages",
        json!(["a", "1"]),
        operation_deadline(Duration::from_millis(200))?,
    )
    .await;
    assert!(matches!(first, Err(SourceJsError::Timeout("pages"))));
    assert_eq!(source.load_chapter_pages("b", "1").await?.len(), 1);
    source.logout().await?;
    source.run_setting_callback("check").await
}

#[tokio::test]
async fn expiring_first_login_waiter_does_not_cancel_second_http_retry() -> SourceJsResult<()> {
    use tokio::{
        io::{AsyncBufReadExt, AsyncWriteExt, BufReader},
        net::TcpListener,
    };
    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let script = r#"class Shared extends ComicSource {
        key = "test";
        loadData() { return ["user","secret"]; }
        account = {login: async () => {
            if (this.started) throw "duplicate login";
            this.started = true;
            await sendMessage({method:"delay", time:50});
            this.active = true;
        }};
        comic = {loadEp: async (id) => {
            if (!this.active) throw "Login expired";
            const response = await Network.get("https://example.org/" + id);
            return [response.body];
        }};
    }"#;
    let source = VeneraSource::load_from_script_with_timeout(
        SourceId("test".into()),
        script.into(),
        Arc::new(EmptyStore),
        Arc::new(HttpClient::for_loopback(listener.local_addr()?)?),
        Duration::from_secs(4),
    )
    .await?;
    let tx = source.worker.tx.as_ref().ok_or(SourceJsError::Stopped)?;
    let deadline = operation_deadline(Duration::from_millis(500))?;
    let server = async {
        let mut connections = std::collections::HashMap::new();
        for _ in 0..2 {
            let (socket, _) = listener.accept().await?;
            let mut reader = BufReader::new(socket);
            let mut line = String::new();
            reader.read_line(&mut line).await?;
            let request = line.trim().to_owned();
            while line != "\r\n" {
                line.clear();
                assert_ne!(reader.read_line(&mut line).await?, 0);
            }
            connections.insert(request, reader.into_inner());
        }
        assert!(connections.contains_key("GET /a HTTP/1.1"));
        tokio::time::sleep_until(deadline + Duration::from_millis(100)).await;
        let mut b = connections
            .remove("GET /b HTTP/1.1")
            .ok_or(SourceJsError::Stopped)?;
        b.write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\nok")
            .await?;
        SourceJsResult::Ok(())
    };
    let requests = async {
        let (a, b) = tokio::join!(biased;
            send_request(tx, "pages", json!(["a","1"]), deadline),
            source.load_chapter_pages("b", "1"),
        );
        assert!(matches!(a, Err(SourceJsError::Timeout("pages"))));
        assert_eq!(b?.len(), 1);
        Ok(())
    };
    tokio::time::timeout(Duration::from_secs(5), async {
        tokio::try_join!(requests, server)
    })
    .await
    .map_err(|_| SourceJsError::Timeout("shared login"))??;
    Ok(())
}

#[tokio::test]
async fn logout_cleans_token_and_cookies_after_first_failure() -> SourceJsResult<()> {
    let source = VeneraSource::load_from_script(
        SourceId("test".into()),
        r#"class Logout extends ComicSource {
            key = "test";
            url = "https://example.org/";
            init() { Network.setCookies(this.url, [{name:"auth",value:"live"}]); }
            deleteData(k) {
                if (k === "account") throw "account failure";
                this.tokenDeleted = true;
                throw "token failure";
            }
            settings = { check: {callback: async () => {
                if (!this.tokenDeleted || (await Network.getCookies(this.url)).length)
                    throw "incomplete cleanup";
            }}};
        }"#
        .into(),
        Arc::new(EmptyStore),
        Arc::new(HttpClient::new()?),
    )
    .await?;
    assert!(
        matches!(source.logout().await, Err(err) if err.to_string().contains("account failure"))
    );
    source.run_setting_callback("check").await
}

#[tokio::test]
async fn cancelling_timer_wrapped_logout_releases_auth_guard() -> SourceJsResult<()> {
    let source = VeneraSource::load_from_script(
        SourceId("test".into()),
        r#"class TimerLogout extends ComicSource {
            key = "test";
            loadData() { return ["user", "secret"]; }
            deleteData(key) { if (key === "token") this.cleaned = true; }
            account = {
                logout: () => new Promise(resolve => setTimeout(resolve, 30000)),
                login: () => { this.active = true; }
            };
            comic = { loadEp: () => {
                if (!this.cleaned) throw "logout did not clean up";
                if (!this.active) throw "Login expired";
                return ["image"];
            } };
        }"#
        .into(),
        Arc::new(EmptyStore),
        Arc::new(HttpClient::new()?),
    )
    .await?;
    let tx = source.worker.tx.as_ref().ok_or(SourceJsError::Stopped)?;
    let result = send_request(
        tx,
        "logout",
        json!([]),
        operation_deadline(Duration::from_millis(200))?,
    )
    .await;
    assert!(matches!(result, Err(SourceJsError::Timeout("logout"))));
    assert_eq!(source.load_chapter_pages("b", "1").await?.len(), 1);
    Ok(())
}

#[tokio::test]
async fn compute_runs_nested_string_modify_image() -> SourceJsResult<()> {
    let script = r#"class NestedCompute extends ComicSource {
        key = "test";
        settings = { check: { callback: async () => {
            const png = "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAQAAAC1HAwCAAAAC0lEQVR42mNk+A8AAQUBAScY42YAAAAASUVORK5CYII=";
            const len = await compute((b64) => {
                const out = __modify(
                    Convert.decodeBase64(b64),
                    "function modifyImage(image) { return image.copyAndRotate90(); }"
                );
                return out.byteLength;
            }, png);
            if (!(len > 0)) throw "missing modified png";
        }}};
    }"#;
    let source = VeneraSource::load_from_script(
        SourceId("test".into()),
        script.into(),
        Arc::new(EmptyStore),
        Arc::new(HttpClient::new()?),
    )
    .await?;
    source.run_setting_callback("check").await
}

#[tokio::test]
async fn cancelled_image_request_skips_on_load_failed() -> SourceJsResult<()> {
    use tokio::{
        io::{AsyncBufReadExt, BufReader},
        net::TcpListener,
    };

    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let script = r#"class CancelImage extends ComicSource {
        key = "test";
        failedHookCalled = false;
        comic = {
            onImageLoad: () => ({
                url: "https://example.org/slow",
                onLoadFailed: () => {
                    this.failedHookCalled = true;
                    return { url: "https://example.org/fallback" };
                }
            })
        };
        settings = { check: { callback: () => {
            if (this.failedHookCalled) throw "onLoadFailed called after cancellation";
        }}};
    }"#;
    let source = VeneraSource::load_from_script_with_timeout(
        SourceId("test".into()),
        script.into(),
        Arc::new(EmptyStore),
        Arc::new(HttpClient::for_loopback(listener.local_addr()?)?),
        Duration::from_millis(200),
    )
    .await?;
    let accept = async {
        let (stream, _) = listener.accept().await?;
        let mut reader = BufReader::new(stream);
        let mut line = String::new();
        while reader.read_line(&mut line).await? != 0 && line != "\r\n" {
            line.clear();
        }
        std::io::Result::Ok(reader)
    };
    let (_socket, fetch_result) =
        tokio::join!(accept, source.fetch_image("orig", Some("1"), Some("1")),);
    assert!(matches!(fetch_result, Err(SourceJsError::Timeout("image"))));
    source.run_setting_callback("check").await
}
