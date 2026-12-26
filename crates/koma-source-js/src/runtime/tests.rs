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
            const image = Image.empty(2, 3);
            if (image.width !== 2 || image.height !== 3 ||
                __sync({method:"image",function:"fillImageAt",key:image.key,image:image.key,x:0,y:0}) !== null)
                throw "bad image result";
            for (const invalid of [
                () => __sync({...msg, doc:null}), () => d.querySelector("["),
                () => Image.empty(1.5, 2), () => Image.empty("2", 2),
                () => Image.empty(2n, 1), () => Image.empty(NaN, 1),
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
