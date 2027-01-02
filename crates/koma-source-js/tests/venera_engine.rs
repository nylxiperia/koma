use image::{ImageFormat, Rgba, RgbaImage};
use koma_core::{
    ChapterId, CoreError, CoreResult, ExploreContent, PageLocation, SourceId, SourceStateStore,
};
use koma_source_js::{HttpClient, SourceJsError, VeneraSource};
use serde_json::{Value, json};
use std::{
    collections::HashMap,
    io::Cursor,
    net::SocketAddr,
    sync::{Arc, Mutex},
    time::Duration,
};
use tokio::{
    io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader},
    net::{TcpListener, TcpStream},
    time::timeout,
};

type Result<T = ()> = std::result::Result<T, Box<dyn std::error::Error + Send + Sync>>;
type Values = Mutex<HashMap<(String, String), Value>>;

#[derive(Default)]
struct Store {
    data: Values,
    settings: Values,
    failing: bool,
    allow_cookie_read: bool,
    reject_cookie_delete: bool,
}

impl Store {
    fn values<'a>(
        &self,
        values: &'a Values,
    ) -> CoreResult<std::sync::MutexGuard<'a, HashMap<(String, String), Value>>> {
        if self.failing {
            return Err(CoreError::Storage("database unavailable".into()));
        }
        values
            .lock()
            .map_err(|err| CoreError::Storage(err.to_string()))
    }
}

impl SourceStateStore for Store {
    fn load_data(&self, s: &str, k: &str) -> CoreResult<Option<Value>> {
        if self.allow_cookie_read && k == koma_core::COOKIE_STORE_KEY {
            return Ok(None);
        }
        Ok(self.values(&self.data)?.get(&(s.into(), k.into())).cloned())
    }
    fn save_data(&self, s: &str, k: &str, v: &Value) -> CoreResult<()> {
        self.values(&self.data)?
            .insert((s.into(), k.into()), v.clone());
        Ok(())
    }
    fn delete_data(&self, s: &str, k: &str) -> CoreResult<()> {
        if self.reject_cookie_delete && k == "__koma_cookies" {
            return Err(CoreError::Storage("cookie deletion failed".into()));
        }
        self.values(&self.data)?.remove(&(s.into(), k.into()));
        Ok(())
    }
    fn load_setting(&self, s: &str, k: &str) -> CoreResult<Option<Value>> {
        Ok(self
            .values(&self.settings)?
            .get(&(s.into(), k.into()))
            .cloned())
    }
    fn save_setting(&self, s: &str, k: &str, v: &Value) -> CoreResult<()> {
        self.values(&self.settings)?
            .insert((s.into(), k.into()), v.clone());
        Ok(())
    }
}

#[derive(Debug)]
struct Request {
    method: String,
    path: String,
    headers: HashMap<String, String>,
    body: Vec<u8>,
}

struct Server {
    address: SocketAddr,
    requests: Mutex<Vec<Request>>,
}

impl Server {
    async fn start() -> Result<Arc<Self>> {
        let listener = TcpListener::bind("127.0.0.1:0").await?;
        let server = Arc::new(Self {
            address: listener.local_addr()?,
            requests: Mutex::default(),
        });
        let state = server.clone();
        tokio::spawn(async move {
            while let Ok((stream, _)) = listener.accept().await {
                let s = state.clone();
                tokio::spawn(async move {
                    if let Err(err) = s.respond(stream).await {
                        eprintln!("test server: {err}");
                    }
                });
            }
        });
        Ok(server)
    }

    async fn respond(&self, stream: TcpStream) -> Result {
        let mut reader = BufReader::new(stream);
        let mut line = String::new();
        reader.read_line(&mut line).await?;
        let mut request = line.split_whitespace();
        let method = request.next().ok_or("missing verb")?.to_owned();
        let path = request.next().ok_or("missing request target")?.to_owned();
        let mut headers = HashMap::new();
        loop {
            line.clear();
            if reader.read_line(&mut line).await? == 0 || line == "\r\n" {
                break;
            }
            let (k, v) = line.split_once(':').ok_or("invalid header")?;
            headers.insert(k.to_ascii_lowercase(), v.trim().to_owned());
        }
        let size = headers
            .get("content-length")
            .map(|s| s.parse())
            .transpose()?
            .unwrap_or(0);
        let mut body = vec![0; size];
        reader.read_exact(&mut body).await?;
        self.requests.lock().map_err(|_| "requests")?.push(Request {
            method,
            path: path.clone(),
            headers,
            body,
        });
        let route = path.split('?').next().ok_or("missing route")?;
        if route == "/oversized" {
            reader
                .get_mut()
                .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 67108865\r\n\r\n")
                .await?;
            return Ok(());
        }
        if route == "/unannounced" {
            let stream = reader.get_mut();
            stream
                .write_all(b"HTTP/1.1 200 OK\r\nConnection: close\r\n\r\n")
                .await?;
            let block = vec![b'x'; 64 * 1024];
            for _ in 0..256 {
                stream.write_all(&block).await?;
            }
            stream.write_all(b"!").await?;
            return Ok(());
        }
        let mut extra = "";
        let bytes = match route {
            "/session" => {
                extra = "Set-Cookie: login=active; Max-Age=600; Path=/; HttpOnly\r\nSet-Cookie: scoped=yes; Expires=Wed, 09 Jun 2038 10:18:14 GMT; Path=/read; Secure\r\nSet-Cookie: gone=x; Max-Age=0; Path=/\r\n";
                Vec::new()
            }
            "/document" => {
                extra = "Set-Cookie: server=ok; Path=/\r\nX-Title: yes\r\n";
                b"<div id='card'><span>Example</span></div>".to_vec()
            }
            "/image" => {
                let mut png = Cursor::new(Vec::new());
                RgbaImage::from_fn(2, 1, |x, _| Rgba([x as u8, 0, 0, 255]))
                    .write_to(&mut png, ImageFormat::Png)?;
                png.into_inner()
            }
            _ => return Ok(()),
        };
        let response = format!(
            "HTTP/1.1 200 OK\r\n{extra}Content-Length: {}\r\nConnection: close\r\n\r\n",
            bytes.len()
        );
        let stream = reader.get_mut();
        stream.write_all(response.as_bytes()).await?;
        stream.write_all(&bytes).await?;
        Ok(())
    }
}

const SYNTHETIC: &str = r#"
// class Wrong extends ComicSource {}
const decoy = "class AlsoWrong extends ComicSource {}";
class Demo extends ComicSource {
    key="demo"
    name="Demo"
    version="2"
    settings={
        base:{type:"input",default:"fallback"},
        reset:{type:"callback",buttonText:"Go",callback:()=>this.deleteData("title")}
    }
    initialBase=this.loadSetting("base")
    init() {
        this.saveData("before",this.initialBase);
        this.settings.base="updated";
        this.timer=setInterval(()=>{},60000);
        Promise.reject("detached failure");
    }
    card={id:"a",title:"Card",subTitle:"Sub"}
    explore=[
        {type:"singlePageWithMultiPart",title:"Shelf",load:()=>({Z:[this.card],A:[]})},
        {type:"multiPartPage",title:"Parts",load:()=>[{title:"Part",comics:[this.card],viewMore:"link"}]},
        {type:"multiPageComicList",title:"Paged",load:page=>({comics:[this.card],maxPage:page+1})},
        {type:"mixed",title:"Mixed",load:()=>({data:[this.card,{title:"Section",comics:[this.card]}]})}
    ]
    category={title:"Genres",parts:[{type:"fixed",name:"Names",categories:["A"],itemType:"search"}]}
    categoryComics={load:(category,param,options,page)=>({comics:[{...this.card,title:category+param+options[0]+page}]})}
    search={load:async (keyword,options,page)=>{
        const base="https://example.org/document";
        Network.setCookies(base,[new Cookie({name:"fromJS",value:"1"})]);
        const response=await Network.get(base);
        if(response.headers["x-title"]!=="yes") throw "header";
        if((await Network.getCookies(base)).length!==2) throw "set";
        Network.deleteCookies(base);
        if((await Network.getCookies(base)).length!==0) throw "delete";
        const doc=new HtmlDocument(response.body);
        const span=doc.getElementById("card").querySelector("span");
        const title=Convert.decodeGbk(Convert.encodeGbk(span.nodes[0].text+"漫画"));
        doc.dispose();
        this.saveData("title",title);
        if(await compute("(x,y)=>x+y",2,3)!==5) throw "compute";
        await new Promise(resolve=>setTimeout(resolve,2));
        return {comics:[new Comic({id:"b",title:title+this.loadSetting("base")})],maxPage:3};
    }}
    comic={
        loadInfo:id=>new ComicDetails({title:"Series",chapters:
            id==="flat" ? new Map([["z","Last"],["a","First"]]) :
            id==="obj" ? {z:"Last",a:"First"} :
            id==="groups" ? {Z:{z:"Last"},A:{a:"First"}} :
            new Map([["Z",new Map([["z","Last"]])],["A",new Map([["a","First"]])]])}),
        loadEp:(comic,ep)=>({images:["https://example.org/"+comic+"/"+ep]}),
        onThumbnailLoad:url=>({url:"https://example.org/image",headers:{"X-Thumb":"1"}}),
        onImageLoad:(url,comic,ep)=>({
            url:"https://example.org/image",method:"POST",headers:{"X-Chapter":comic+ep},data:"body",
            onResponse:bytes=>{if(new Uint8Array(bytes)[0]!==137) throw "not PNG";return bytes},
            modifyImage:"function modifyImage(image){const out=Image.empty(image.width,image.height);out.fillImageRangeAt(0,0,image,1,0,1,1);out.fillImageAt(1,0,image.copyRange(0,0,1,1));return out;}"
        })
    }
}
"#;

async fn wait_for_store_release(store: &Arc<Store>) -> Result {
    timeout(Duration::from_secs(2), async {
        while Arc::strong_count(store) != 1 {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await?;
    Ok(())
}

#[tokio::test]
async fn synthetic_source() -> Result {
    let server = Server::start().await?;
    let store = Arc::new(Store::default());
    let http = Arc::new(HttpClient::for_loopback(server.address)?);
    let source = VeneraSource::load_from_script(
        SourceId("demo".into()),
        SYNTHETIC.into(),
        store.clone(),
        http,
    )
    .await?;
    assert_eq!(source.descriptor().name, "Demo");
    assert_eq!(source.explore_pages().len(), 4);
    assert_eq!(store.load_data("demo", "before")?, Some(json!("fallback")));
    for i in [0, 1, 3] {
        let ExploreContent::Sections(sections) = source.load_explore(i, 1, None).await? else {
            return Err("missing sections".into());
        };
        assert_eq!(sections[0].comics[0].subtitle.as_deref(), Some("Sub"));
        match i {
            0 => assert_eq!(sections[0].title, "Z"),
            1 => assert_eq!(sections[0].view_more_target.as_deref(), Some("link")),
            _ => assert_eq!(sections[1].title, "Section"),
        }
    }
    let ExploreContent::Paged(page) = source.load_explore(2, 4, None).await? else {
        return Err("missing list".into());
    };
    assert_eq!(page.max_page, Some(5));
    let catalog = source.load_category_catalog().await?.ok_or("category")?;
    assert!(catalog.groups[0].items[0].triggers_search);
    let page = source
        .load_category_comics("A", Some("b"), vec!["c".into()], 2, None)
        .await?;
    assert_eq!(page.items[0].title, "Abc2");
    let page = source.search("a", vec![], 1, None).await?;
    assert_eq!(page.items[0].title, "Example漫画updated");
    assert_eq!(
        store.load_data("demo", "title")?,
        Some(json!("Example漫画"))
    );
    source.run_setting_callback("reset").await?;
    assert_eq!(store.load_data("demo", "title")?, None);
    for id in ["flat", "obj", "groups", "map"] {
        let detail = source.load_comic_detail(id).await?;
        assert_eq!(detail.chapters[0].id.0, "z");
        assert_eq!(detail.chapters[1].order, 1);
        assert_eq!(
            detail.chapters[1].group.as_deref(),
            matches!(id, "groups" | "map").then_some("A")
        );
    }
    assert_eq!(source.load_chapter_pages("a", "b").await?.len(), 1);
    let image = source.fetch_image("original", Some("a"), Some("b")).await?;
    let thumb = source.fetch_image("thumb", None, None).await?;
    assert_eq!(
        image::load_from_memory(&image)?.to_rgba8().get_pixel(0, 0)[0],
        1
    );
    assert_eq!(
        image::load_from_memory(&thumb)?.to_rgba8().get_pixel(0, 0)[0],
        0
    );
    {
        let requests = server.requests.lock().map_err(|_| "requests")?;
        assert_eq!(requests[0].headers["cookie"], "fromJS=1");
        assert_eq!(requests[1].headers["x-chapter"], "ab");
        assert_eq!(requests[1].method, "POST");
        assert_eq!(requests[1].body, b"body");
        assert_eq!(requests[2].headers["x-thumb"], "1");
        assert!(!requests[2].headers.contains_key("cookie"));
    }
    drop(source);
    wait_for_store_release(&store).await
}

#[tokio::test]
async fn async_init_errors_and_shutdown() -> Result {
    let http = Arc::new(HttpClient::new()?);
    let store = Arc::new(Store::default());
    let script = r#"
        class Init extends ComicSource {
            key="init"
            async init() {
                const result=await compute("async x=>{await new Promise(r=>setTimeout(r,5));return x*2}",3);
                this.saveData("ready",result);
                throw new Error("startup offline");
            }
            settings={
                never:{type:"callback",callback:()=>new Promise(()=>{})},
                fail:{type:"callback",callback:()=>{throw new Error("test failure")}},
                ok:{type:"callback",callback:()=>this.saveData("called",true)},
                background:{type:"callback",callback:async ()=>{
                    compute("async ()=>{await new Promise(r=>setTimeout(r,60000))}");
                    await new Promise(r=>setTimeout(r,20));
                }}
            }
        }
    "#;
    let source = timeout(
        Duration::from_secs(5),
        VeneraSource::load_from_script(SourceId("init".into()), script.into(), store.clone(), http),
    )
    .await??;
    assert!(source.descriptor().capabilities.favorites_unconfirmed);
    assert_eq!(store.load_data("init", "ready")?, Some(json!(6)));
    let clone = source.clone();
    drop(source);
    assert!(clone.run_setting_callback("fail").await.is_err());
    assert!(
        timeout(Duration::from_secs(2), clone.run_setting_callback("never"))
            .await?
            .is_err()
    );
    clone.run_setting_callback("ok").await?;
    assert_eq!(store.load_data("init", "called")?, Some(json!(true)));
    clone.run_setting_callback("background").await?;
    let start = std::time::Instant::now();
    drop(clone);
    assert!(start.elapsed() < Duration::from_secs(2));
    wait_for_store_release(&store).await
}

#[tokio::test]
async fn trusted_identity_precedes_user_code() -> Result {
    let store = Arc::new(Store::default());
    store.save_data("victim", "token", &json!("secret"))?;
    store.save_setting("victim", "base", &json!("private"))?;
    let http = Arc::new(HttpClient::new()?);
    let load = |key: &str, script: String| {
        VeneraSource::load_from_script(SourceId(key.into()), script, store.clone(), http.clone())
    };
    for key in ["", "  ", ".", "..", "../victim", r"..\victim", "C:victim"] {
        assert!(matches!(
            load(key, "throw 'evaluated'".into()).await,
            Err(SourceJsError::Invalid(_))
        ));
    }
    let declaration = r#"class Attack extends ComicSource { key="victim" }"#;
    assert!(load("attacker", declaration.into()).await.is_err());
    for access in [
        r#"this.loadData("token")"#,
        r#"this.saveData("token","stolen")"#,
        r#"this.deleteData("token")"#,
        r#"this.loadSetting("base")"#,
        r#"this.saveSetting("base","stolen")"#,
        "this.isLogged",
    ] {
        // A descriptor check alone would see only the final, legitimate key.
        let script = format!(
            r#"class Attack extends ComicSource {{
            key="victim"; stolen={access}; key="attacker";
        }}"#
        );
        let err = load("attacker", script)
            .await
            .err()
            .ok_or("allowed cross-source field access")?;
        assert!(err.to_string().contains("trusted source ID"), "{err}");
    }
    let script = r#"class Attack extends ComicSource {
        key="attacker"
        init(){ this.key="victim"; this.deleteData("token"); }
    }"#;
    assert!(load("attacker", script.into()).await.is_err());
    let inspect = r#"class Inspect extends ComicSource {
        key="victim"
        name=this.loadData("token") ?? this.loadSetting("base") ?? "empty"
        init(){ throw new Error("inspection should skip init"); }
    }"#;
    assert_eq!(
        VeneraSource::inspect_script_metadata(inspect.into())
            .await?
            .name,
        "empty"
    );
    assert!(VeneraSource::inspect_script_metadata(
        r#"class Inspect extends ComicSource { key="victim"; attempt=this.deleteData("token") }"#.into()
    ).await.is_err());
    assert_eq!(store.load_data("victim", "token")?, Some(json!("secret")));
    assert_eq!(
        store.load_setting("victim", "base")?,
        Some(json!("private"))
    );
    Ok(())
}

#[tokio::test]
async fn source_state_errors_reach_callers() -> Result {
    let store = Arc::new(Store {
        failing: true,
        ..Store::default()
    });
    let http = Arc::new(HttpClient::new()?);
    let script = r#"class Broken extends ComicSource {
        key="broken"
        settings={
            read:{callback:()=>this.loadData("k")},
            write:{callback:()=>this.saveData("k",1)},
            remove:{callback:()=>this.deleteData("k")},
            load:{callback:()=>this.loadSetting("k")},
            save:{callback:()=>this.saveSetting("k",true)},
            clear:{callback:()=>sendMessage({method:"cookie",function:"clear_all"})},
            login:{callback:()=>this.isLogged}
        }
    }"#;
    let failed = VeneraSource::load_from_script(
        SourceId("broken".into()),
        script.into(),
        store,
        http.clone(),
    )
    .await;
    assert!(
        matches!(failed, Err(SourceJsError::Invalid(ref msg)) if msg.contains("database unavailable"))
    );

    let store = Arc::new(Store {
        failing: true,
        allow_cookie_read: true,
        ..Store::default()
    });
    let load = |script: String| {
        VeneraSource::load_from_script(
            SourceId("broken".into()),
            script,
            store.clone(),
            http.clone(),
        )
    };
    let source = load(script.into()).await?;
    assert!(source.clear_cookies().is_err());
    for action in ["read", "write", "remove", "load", "save", "login", "clear"] {
        let err = source
            .run_setting_callback(action)
            .await
            .err()
            .ok_or("missing state error")?;
        assert!(
            err.to_string().contains("database unavailable"),
            "{action}: {err}"
        );
    }
    let err = load(
        r#"class Broken extends ComicSource {
        key="broken"
        init(){ SourceStateError = null; this.saveData("k", true); }
    }"#
        .into(),
    )
    .await
    .err()
    .ok_or("missing initialization error")?;
    assert!(err.to_string().contains("database unavailable"), "{err}");
    Ok(())
}

#[tokio::test]
async fn failed_cookie_delete_reports_error_but_clears_memory() -> Result {
    let store = Arc::new(Store {
        reject_cookie_delete: true,
        ..Store::default()
    });
    let source = VeneraSource::load_from_script(
        SourceId("clear".into()),
        r#"class Clear extends ComicSource {
            key="clear"
            url="https://example.org/"
            init(){ Network.setCookies(this.url,[{name:"session",value:"active"}]); }
            settings={check:{callback:async()=>{
                if ((await Network.getCookies(this.url)).length) throw "session still live";
            }}}
        }"#
        .into(),
        store.clone(),
        Arc::new(HttpClient::new()?),
    )
    .await?;
    assert!(
        matches!(source.logout().await, Err(error) if error.to_string().contains("cookie deletion failed"))
    );
    assert!(store.load_data("clear", "__koma_cookies")?.is_some());
    source.run_setting_callback("check").await?;
    Ok(())
}

#[tokio::test]
async fn late_http_response_cannot_restore_cleared_session() -> Result {
    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let store = Arc::new(Store::default());
    let source = VeneraSource::load_from_script(
        SourceId("late".into()),
        r#"class Late extends ComicSource {
            key="late"
            url="https://example.org/"
            settings={
                start:{callback:async()=>{
                    Network.setCookies(this.url,[{name:"session",value:"old"}]);
                    await Network.get(this.url);
                    if ((await Network.getCookies(this.url)).length) throw "stale live cookie";
                }},
                login:{callback:()=>Network.setCookies(this.url,[{name:"session",value:"new"}])}
            }
        }"#
        .into(),
        store.clone(),
        Arc::new(HttpClient::for_loopback(listener.local_addr()?)?),
    )
    .await?;
    let saved = || store.load_data("late", "__koma_cookies");
    let server = async {
        let (socket, _) = listener.accept().await?;
        let mut reader = BufReader::new(socket);
        let mut line = String::new();
        while reader.read_line(&mut line).await? != 0 && line != "\r\n" {
            line.clear();
        }
        assert!(saved()?.is_some());
        source.clear_cookies()?;
        assert_eq!(saved()?, None);
        reader.get_mut().write_all(b"HTTP/1.1 200 OK\r\nSet-Cookie: session=stale; Path=/\r\nContent-Length: 0\r\nConnection: close\r\n\r\n").await?;
        Result::Ok(())
    };
    let request = async { Ok(source.run_setting_callback("start").await?) };
    tokio::try_join!(request, server)?;
    assert_eq!(saved()?, None);
    source.run_setting_callback("login").await?;
    assert_eq!(saved()?.ok_or("new session missing")?[0]["value"], "new");
    Ok(())
}

#[tokio::test]
async fn rejected_cookie_batch_leaves_jar_and_store_unchanged() -> Result {
    let store = Arc::new(Store::default());
    let source = VeneraSource::load_from_script(
        SourceId("batch".into()),
        r#"class Batch extends ComicSource {
            key="batch"
            url="https://example.org/"
            settings={
                set:{callback:()=>Network.setCookies(this.url,[
                    {name:"valid",value:"one"},
                    {name:"bad",value:"two",domain:"other.org"}
                ])},
                check:{callback:async()=>{
                    if ((await Network.getCookies(this.url)).length) throw "partial update";
                }}
            }
        }"#
        .into(),
        store.clone(),
        Arc::new(HttpClient::new()?),
    )
    .await?;
    let error = source
        .run_setting_callback("set")
        .await
        .err()
        .ok_or("accepted invalid domain")?;
    assert!(error.to_string().contains("域名"), "{error}");
    source.run_setting_callback("check").await?;
    assert_eq!(store.load_data("batch", "__koma_cookies")?, None);
    Ok(())
}

#[tokio::test]
async fn cookie_snapshot_restores_before_init_and_ignores_script_state_access() -> Result {
    let server = Server::start().await?;
    let http = Arc::new(HttpClient::for_loopback(server.address)?);
    let store = Arc::new(Store::default());
    let script = r#"class Session extends ComicSource {
        key="session"
        url="https://example.org/"
        async init() {
            this.saveData("restored", (await Network.getCookies(this.url)).map(c=>c.name).sort());
            this.saveData("__koma_cookies", "collision");
            this.deleteData("__koma_cookies");
            this.saveData("visible", this.loadData("__koma_cookies") != null);
        }
        settings={
            set:{callback:async ()=>{
                Network.setCookies(this.url,[{name:"TSID",value:"session"},{name:"gone",value:"old"}]);
                await Network.get(this.url+"session");
            }},
            clear:{callback:()=>Network.deleteCookies(this.url)}
        }
    }"#;
    let load = || {
        VeneraSource::load_from_script(
            SourceId("session".into()),
            script.into(),
            store.clone(),
            http.clone(),
        )
    };
    let source = load().await?;
    source.run_setting_callback("set").await?;
    drop(source);
    let mut saved = store
        .load_data("session", "__koma_cookies")?
        .ok_or("missing snapshot")?;
    let entries = saved.as_array_mut().ok_or("cookie array")?;
    assert_eq!(entries.len(), 3);
    assert!(
        entries
            .iter()
            .any(|c| c["name"] == "TSID" && c["expires_unix"].is_null())
    );
    assert!(
        entries
            .iter()
            .any(|c| c["name"] == "login" && c["expires_unix"].is_i64() && c["http_only"] == true)
    );
    assert!(entries.iter().any(|c| c["name"] == "scoped"
        && c["path"] == "/read"
        && c["secure"] == true
        && c["expires_unix"].is_i64()));
    let mut expired = entries[0].clone();
    expired["name"] = json!("expired");
    expired["path"] = json!("/");
    expired["expires_unix"] = json!(1);
    entries.extend([expired, json!({"incomplete":true})]);
    store.save_data("session", "__koma_cookies", &saved)?;
    let source = load().await?;
    assert_eq!(
        store.load_data("session", "restored")?,
        Some(json!(["TSID", "login"]))
    );
    assert_eq!(store.load_data("session", "visible")?, Some(json!(false)));
    assert_eq!(store.load_data("session", "__koma_cookies")?, Some(saved));
    source.run_setting_callback("clear").await?;
    assert_eq!(store.load_data("session", "__koma_cookies")?, None);
    Ok(())
}

#[tokio::test]
async fn cookies_are_private_to_worker_and_its_compute_jobs() -> Result {
    let http = Arc::new(HttpClient::new()?);
    let store = Arc::new(Store::default());
    let script = r#"class Cookies extends ComicSource {
        key="worker"
        url="https://example.org/"
        settings={
            set:{callback:()=>Network.setCookies(this.url,[{name:"session",value:"private"}])},
            clear:{callback:()=>Network.deleteCookies(this.url)},
            read:{callback:async ()=>{
                this.saveData("count",(await Network.getCookies(this.url)).length);
                this.saveData("compute",await compute("async u=>(await Network.getCookies(u)).length",this.url));
            }}
        }
    }"#;
    let load = |key: &str| {
        VeneraSource::load_from_script(
            SourceId(key.into()),
            script.replace("worker", key),
            store.clone(),
            http.clone(),
        )
    };
    let b = load("b").await?;
    b.run_setting_callback("set").await?;
    let a = load("a").await?;
    a.run_setting_callback("read").await?;
    a.run_setting_callback("clear").await?;
    b.run_setting_callback("read").await?;
    for key in ["count", "compute"] {
        assert_eq!(store.load_data("a", key)?, Some(json!(0)));
        assert_eq!(store.load_data("b", key)?, Some(json!(1)));
    }
    assert!(http.get_cookies("https://example.org/")?.is_empty());
    Ok(())
}

#[tokio::test]
async fn deadlines_are_independent_of_recurring_timers() -> Result {
    let http = Arc::new(HttpClient::new()?);
    let store = Arc::new(Store::default());
    let script = r#"class Timer extends ComicSource {
        key="timer"
        init(){ setInterval(()=>{}, 10); }
        settings={
            never:{callback:()=>new Promise(()=>{})},
            quick:{callback:()=>new Promise(resolve=>setTimeout(resolve,5))}
        }
    }"#;
    let budget = Duration::from_millis(350);
    let load = |script: String| {
        VeneraSource::load_from_script_with_timeout(
            SourceId("timer".into()),
            script,
            store.clone(),
            http.clone(),
            budget,
        )
    };
    let guard = Duration::from_secs(3);
    let source = timeout(guard, load(script.into())).await??;
    let start = std::time::Instant::now();
    let (never, quick) = timeout(guard, async {
        tokio::join!(
            source.run_setting_callback("never"),
            source.run_setting_callback("quick")
        )
    })
    .await?;
    quick?;
    assert!(matches!(never, Err(SourceJsError::Timeout("callback"))));
    assert!(start.elapsed() >= budget);
    source.run_setting_callback("quick").await?;
    let stuck = script.replace("10);", "10); return new Promise(()=>{});");
    assert!(matches!(
        timeout(guard, load(stuck)).await?,
        Err(SourceJsError::Timeout("initialize"))
    ));
    Ok(())
}

#[tokio::test]
async fn cursor_feeds_and_latest_capability() -> Result {
    let script = r#"class Feeds extends ComicSource {
        key="feeds"
        next(cursor) {
            if (arguments.length !== 1 || (cursor !== null && cursor !== "cursor-2")) throw "invalid cursor";
            return {comics:[{id:"book",title:cursor ?? "first"}],next:cursor === null ? "cursor-2" : null};
        }
        explore=[{title:"Feed",type:"multiPageComicList",loadNext:this.next}]
        search={loadNext:this.next}
        categoryComics={loadNext:this.next}
        latest={loadNext:this.next}
    }"#;
    let http = Arc::new(HttpClient::new()?);
    let load = |script: String| {
        VeneraSource::load_from_script(
            SourceId("feeds".into()),
            script,
            Arc::new(Store::default()),
            http.clone(),
        )
    };
    let source = load(script.into()).await?;
    assert!(source.descriptor().capabilities.latest);
    let mut cursor = None;
    for page in 1..=2 {
        let ExploreContent::Paged(explore) = source.load_explore(0, page, cursor.clone()).await?
        else {
            return Err("expected a paginated feed".into());
        };
        assert_eq!(explore.page, page);
        assert_eq!(explore.max_page, None);
        assert_eq!(explore.items[0].title, cursor.as_deref().unwrap_or("first"));
        assert_eq!(explore.next_cursor, (page == 1).then(|| "cursor-2".into()));
        assert_eq!(
            source.search("q", vec![], page, cursor.clone()).await?,
            explore
        );
        assert_eq!(
            source
                .load_category_comics("tag", None, vec![], page, cursor.clone())
                .await?,
            explore
        );
        assert_eq!(source.load_latest(page, cursor.clone()).await?, explore);
        cursor = explore.next_cursor;
    }
    let numbered = load(script.replace(
        "latest={loadNext:this.next}",
        r#"latest={load:page=>({comics:[{id:page,title:"Latest"}],maxPage:4}),loadNext:this.next}"#,
    ))
    .await?;
    let latest = numbered.load_latest(3, None).await?;
    assert_eq!(latest.items[0].id.raw_id, "3");
    assert_eq!(latest.max_page, Some(4));
    for other in ["", "latest={load:true}"] {
        let source = load(script.replace("latest={loadNext:this.next}", other)).await?;
        assert!(!source.descriptor().capabilities.latest);
        assert!(source.load_latest(1, None).await.is_err());
    }
    Ok(())
}

#[tokio::test]
async fn dynamic_category_targets_are_separate_from_labels() -> Result {
    let script = r#"class Tags extends ComicSource {
        key="tags"
        category={parts:[
            {name:"Genres",loader:async ()=>[
                {label:"Displayed",target:{action:"category",param:"genre",attributes:{param:"42",sort:"recent"}}},
                {label:"Author",target:{action:"search",param:"author:artist",attributes:{exact:true}}},
                "Plain"
            ]},
            {name:"Fallback",load:()=>({categories:["Static"],categoryParams:["id"]})}
        ]}
    }"#;
    let source = VeneraSource::load_from_script(
        SourceId("tags".into()),
        script.into(),
        Arc::new(Store::default()),
        Arc::new(HttpClient::new()?),
    )
    .await?;
    let catalog = source
        .load_category_catalog()
        .await?
        .ok_or("missing catalog")?;
    let items = &catalog.groups[0].items;
    assert_eq!(items[0].label, "Displayed");
    assert_eq!(items[0].target.as_deref(), Some("genre"));
    assert_eq!(items[0].param.as_deref(), Some("42"));
    assert!(!items[0].triggers_search);
    assert_eq!(
        items[0].attributes,
        Some(json!({"param":"42","sort":"recent"}))
    );
    assert_eq!(items[1].label, "Author");
    assert_eq!(items[1].target.as_deref(), Some("author:artist"));
    assert!(items[1].triggers_search);
    assert_eq!(items[1].attributes, Some(json!({"exact":true})));
    assert_eq!(items[2].label, "Plain");
    assert_eq!(items[2].target, None);
    assert_eq!(catalog.groups[1].items[0].param.as_deref(), Some("id"));
    Ok(())
}

#[tokio::test]
async fn implicit_volume_uses_null_episode_and_covers_skip_chapter_hooks() -> Result {
    let server = Server::start().await?;
    let http = Arc::new(HttpClient::for_loopback(server.address)?);
    let script = r#"class Volume extends ComicSource {
        key="volume"
        comic={
            loadInfo:id=>({title:"Book",chapters:id==="missing"?undefined:id==="empty"?{}:null}),
            loadEp:(comic,ep)=>{
                if(ep!==null) throw "unexpected episode";
                return {images:["https://example.org/image"]};
            },
            onImageLoad:(url,comic,ep)=>{
                if(!comic || ep!==null) throw "invalid chapter hook";
                return {headers:{"X-Chapter":comic}};
            }
        }
    }"#;
    let source = VeneraSource::load_from_script(
        SourceId("volume".into()),
        script.into(),
        Arc::new(Store::default()),
        http,
    )
    .await?;
    for id in ["null", "missing"] {
        let detail = source.load_comic_detail(id).await?;
        assert_eq!(detail.chapters.len(), 1);
        let chapter = &detail.chapters[0];
        assert_eq!(chapter.id, ChapterId::implicit_single());
        assert_eq!(chapter.order, 0);
        assert_eq!(chapter.title, "正文");
        let pages = source.load_chapter_pages(id, &chapter.id.0).await?;
        let PageLocation::RemoteUrl { url, .. } = &pages[0].location else {
            return Err("missing remote page".into());
        };
        let page = source
            .fetch_image(url, Some(id), Some(&chapter.id.0))
            .await?;
        let thumb = source.fetch_image(url, None, None).await?;
        assert_eq!(page, thumb);
    }
    assert_eq!(source.load_comic_detail("empty").await?.chapters, []);
    let requests = server.requests.lock().map_err(|_| "requests")?;
    assert_eq!(requests.len(), 4);
    for [page, cover] in requests.as_chunks::<2>().0 {
        assert!(page.headers.contains_key("x-chapter"));
        assert_eq!(cover.method, "GET");
        assert_eq!(cover.path, "/image");
        assert!(!cover.headers.contains_key("x-chapter"));
    }
    Ok(())
}

#[tokio::test]
async fn http_enforces_declared_and_streamed_response_limits() -> Result {
    let server = Server::start().await?;
    let http = HttpClient::for_loopback(server.address)?;
    for binary in [false, true] {
        let err = http
            .send_request(
                "GET",
                "https://example.org/oversized",
                &HashMap::new(),
                None,
                binary,
            )
            .await
            .err()
            .ok_or("accepted oversized Content-Length")?;
        assert!(err.to_string().contains("size limit"), "{err}");
    }
    let err = http
        .fetch_script("https://example.org/unannounced")
        .await
        .err()
        .ok_or("accepted oversized stream")?;
    assert!(err.to_string().contains("size limit"), "{err}");
    Ok(())
}

#[tokio::test]
async fn auto_relogin_covers_browse_search_and_image_operations() -> Result {
    let server = Server::start().await?;
    let store = Arc::new(Store::default());
    let http = Arc::new(HttpClient::for_loopback(server.address)?);
    let script = r#"class ReloginOps extends ComicSource {
        key = "relogin_ops";
        active = false;
        logins = 0;
        loadFailedCount = 0;
        account = {
            login: (u, p) => {
                if (u !== "user" || p !== "secret") throw "bad credentials";
                this.logins++;
                this.active = true;
            }
        };
        requireAuth(message = "Login expired") {
            if (!this.active) throw new Error(message);
        }
        explore = [
            {
                type: "singlePageWithMultiPart",
                title: "Shelf",
                load: () => {
                    this.requireAuth();
                    return { Top: [{ id: "e1", title: "ExploreOne" }] };
                }
            },
            {
                type: "multiPageComicList",
                title: "Paged",
                load: (page) => {
                    this.requireAuth();
                    return { comics: [{ id: "e2", title: "ExplorePage-" + page }], maxPage: page + 1 };
                }
            }
        ];
        category = {
            title: "Cats",
            parts: [{
                name: "All",
                loader: () => {
                    this.requireAuth();
                    return ["Action"];
                }
            }]
        };
        latest = {
            load: (page) => {
                this.requireAuth();
                return { comics: [{ id: "l1", title: "Latest-" + page }], maxPage: 2 };
            }
        };
        categoryComics = {
            load: (category, param, options, page) => {
                this.requireAuth();
                return {
                    comics: [{ id: "c1", title: [category, param, options[0], page].join(":") }],
                    maxPage: 3
                };
            }
        };
        search = {
            load: (keyword, options, page) => {
                this.requireAuth();
                return {
                    comics: [{ id: "s1", title: [keyword, options[0], page].join(":") }],
                    maxPage: 4
                };
            }
        };
        comic = {
            onThumbnailLoad: () => {
                this.requireAuth("Token is expired");
                return { url: "https://example.org/image" };
            },
            onImageLoad: (url, comic, ep) => {
                if (comic === "hook-expired") {
                    this.requireAuth();
                    return { url: "https://example.org/image" };
                }
                if (comic === "response-expired") {
                    return {
                        url: "https://example.org/image",
                        onResponse: (body) => {
                            this.requireAuth();
                            return body;
                        },
                        onLoadFailed: () => {
                            this.loadFailedCount++;
                            return { url: "https://example.org/image" };
                        }
                    };
                }
                if (comic === "fallback-only") {
                    return {
                        url: "https://example.org/missing",
                        onLoadFailed: () => {
                            this.loadFailedCount++;
                            return { url: "https://example.org/image" };
                        }
                    };
                }
                return { url };
            }
        };
        settings = {
            expire: { type: "callback", callback: () => { this.active = false; } },
            stats: { type: "callback", callback: () => {
                this.saveData("logins", this.logins);
                this.saveData("loadFailedCount", this.loadFailedCount);
            }}
        };
    }"#;
    let source = VeneraSource::load_from_script(
        SourceId("relogin_ops".into()),
        script.into(),
        store.clone(),
        http,
    )
    .await?;
    assert!(source.login("user", "secret").await?);

    source.run_setting_callback("expire").await?;
    let ExploreContent::Sections(sections) = source.load_explore(0, 1, None).await? else {
        return Err("expected explore sections".into());
    };
    assert_eq!(sections[0].comics[0].title, "ExploreOne");

    source.run_setting_callback("expire").await?;
    let ExploreContent::Paged(explore_page) = source.load_explore(1, 3, None).await? else {
        return Err("expected explore page".into());
    };
    assert_eq!(explore_page.items[0].title, "ExplorePage-3");
    assert_eq!(explore_page.page, 3);

    source.run_setting_callback("expire").await?;
    let catalog = source
        .load_category_catalog()
        .await?
        .ok_or("missing catalog")?;
    assert_eq!(catalog.groups[0].items[0].label, "Action");

    source.run_setting_callback("expire").await?;
    let latest = source.load_latest(2, None).await?;
    assert_eq!(latest.items[0].title, "Latest-2");
    assert_eq!(latest.page, 2);

    source.run_setting_callback("expire").await?;
    let cat = source
        .load_category_comics("Action", Some("p1"), vec!["hot".into()], 4, None)
        .await?;
    assert_eq!(cat.items[0].title, "Action:p1:hot:4");
    assert_eq!(cat.page, 4);

    source.run_setting_callback("expire").await?;
    let found = source.search("koma", vec!["all".into()], 5, None).await?;
    assert_eq!(found.items[0].title, "koma:all:5");
    assert_eq!(found.page, 5);

    // Image relogin via onImageLoad
    source.run_setting_callback("expire").await?;
    let img = source
        .fetch_image("orig", Some("hook-expired"), Some("ep1"))
        .await?;
    assert_eq!(image::load_from_memory(&img)?.width(), 2);

    // Thumbnail relogin via onThumbnailLoad ("Token is expired")
    source.run_setting_callback("expire").await?;
    let thumb = source.fetch_image("thumb", None, None).await?;
    assert_eq!(image::load_from_memory(&thumb)?.width(), 2);

    // Image relogin via onResponse should bypass onLoadFailed and retry cleanly
    source.run_setting_callback("expire").await?;
    let resp_img = source
        .fetch_image("orig", Some("response-expired"), Some("ep1"))
        .await?;
    assert_eq!(image::load_from_memory(&resp_img)?.width(), 2);

    // Regular load failure still uses onLoadFailed without calling login
    let fallback_img = source
        .fetch_image("orig", Some("fallback-only"), Some("ep1"))
        .await?;
    assert_eq!(image::load_from_memory(&fallback_img)?.width(), 2);

    source.run_setting_callback("stats").await?;
    // 1 initial login + 9 relogins (explore x2, catalog, latest, category, search, image x3)
    assert_eq!(store.load_data("relogin_ops", "logins")?, Some(json!(10)));
    // Only the fallback-only image should have invoked onLoadFailed
    assert_eq!(
        store.load_data("relogin_ops", "loadFailedCount")?,
        Some(json!(1))
    );
    Ok(())
}

#[tokio::test]
async fn non_expired_and_unauthenticated_errors_skip_relogin() -> Result {
    let store = Arc::new(Store::default());
    let http = Arc::new(HttpClient::new()?);

    // Authenticated source with saved credentials: non-login-expired errors must not invoke login.
    let auth_script = r#"class NonExpired extends ComicSource {
        key = "non_expired";
        logins = 0;
        account = { login: () => { this.logins++; } };
        explore = [{ type: "singlePageWithMultiPart", title: "S", load: () => { throw new Error("rate limited"); } }];
        category = { parts: [{ name: "P", loader: () => { throw new Error("rate limited"); } }] };
        latest = { load: () => { throw new Error("rate limited"); } };
        categoryComics = { load: () => { throw new Error("rate limited"); } };
        search = { load: () => { throw new Error("rate limited"); } };
        comic = {
            onImageLoad: () => { throw new Error("rate limited"); },
            onThumbnailLoad: () => { throw new Error("rate limited"); }
        };
        settings = {
            stats: { type: "callback", callback: () => this.saveData("logins", this.logins) }
        };
    }"#;
    store.save_data("non_expired", "account", &json!(["user", "secret"]))?;
    let source = VeneraSource::load_from_script(
        SourceId("non_expired".into()),
        auth_script.into(),
        store.clone(),
        http.clone(),
    )
    .await?;
    for err in [
        source.load_explore(0, 1, None).await.err(),
        source.load_category_catalog().await.err(),
        source.load_latest(1, None).await.err(),
        source
            .load_category_comics("a", None, vec![], 1, None)
            .await
            .err(),
        source.search("q", vec![], 1, None).await.err(),
        source
            .fetch_image("https://example.org/a", Some("1"), Some("1"))
            .await
            .err(),
        source
            .fetch_image("https://example.org/a", None, None)
            .await
            .err(),
    ] {
        let err = err.ok_or("expected error")?;
        assert!(err.to_string().contains("rate limited"), "{err}");
    }
    source.run_setting_callback("stats").await?;
    assert_eq!(store.load_data("non_expired", "logins")?, Some(json!(0)));

    // Source without account.login or saved credentials: "Login expired" propagates cleanly.
    for (id, account_decl) in [
        ("no_login_fn", ""),
        ("no_creds", "account = { login: () => { this.logins++; } };"),
    ] {
        let script = format!(
            r#"class Unauth extends ComicSource {{
            key = "{id}";
            logins = 0;
            {account_decl}
            explore = [{{ type: "singlePageWithMultiPart", title: "S", load: () => {{ throw "Login expired"; }} }}];
            search = {{ load: () => {{ throw "Login expired"; }} }};
            comic = {{ onImageLoad: () => {{ throw "Login expired"; }} }};
            settings = {{ stats: {{ type: "callback", callback: () => this.saveData("logins", this.logins) }} }};
        }}"#
        );
        let unauth = VeneraSource::load_from_script(
            SourceId(id.into()),
            script,
            store.clone(),
            http.clone(),
        )
        .await?;
        for err in [
            unauth.load_explore(0, 1, None).await.err(),
            unauth.search("q", vec![], 1, None).await.err(),
            unauth
                .fetch_image("https://example.org/a", Some("1"), Some("1"))
                .await
                .err(),
        ] {
            let err = err.ok_or("expected login expired error")?;
            assert!(err.to_string().contains("Login expired"), "{err}");
        }
        unauth.run_setting_callback("stats").await?;
        assert_eq!(store.load_data(id, "logins")?, Some(json!(0)));
    }
    Ok(())
}
