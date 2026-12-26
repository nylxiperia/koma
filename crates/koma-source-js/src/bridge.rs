use crate::{
    HttpClient, SourceJsError, SourceJsResult,
    convert::{self, Output},
    html::Documents,
    http::{COOKIE_STORE_KEY, HttpBody},
    image_ops::Images,
    jobs::{Budget, Jobs},
};
use koma_core::{SourceId, SourceStateStore};
use rquickjs::{
    ArrayBuffer, CatchResultExt, Ctx, Error as JsError, Exception, Function, IntoJs, Object,
    Promise, Result as JsResult, Value as JsValue,
    function::{Constructor, Opt, Rest},
};
use serde_json::{Value, json};
use std::{cell::RefCell, rc::Rc, sync::Arc, time::Duration};
use tokio::{sync::watch, time::Instant};

#[derive(Clone)]
pub struct InstalledState {
    pub id: SourceId,
    pub store: Arc<dyn SourceStateStore>,
}

pub struct Host {
    // None only during metadata inspection. No store is reachable in that mode.
    state: Option<InstalledState>,
    http: Arc<HttpClient>,
    docs: RefCell<Documents>,
    images: RefCell<Images>,
    depth: usize,
}

impl Host {
    pub fn new(state: Option<InstalledState>, http: Arc<HttpClient>) -> Self {
        Self {
            state,
            http,
            docs: RefCell::default(),
            images: RefCell::default(),
            depth: 0,
        }
    }

    pub fn verify_key(&self, key: &str) -> JsResult<()> {
        if self.state.as_ref().is_some_and(|state| state.id.0 != key) {
            return Err(error("source key differs from trusted source ID"));
        }
        Ok(())
    }

    fn state_message(&self, method: &str, m: &Value) -> JsResult<Option<Value>> {
        self.verify_key(field(m, "key")?)?;
        let Some(InstalledState { id, store }) = &self.state else {
            return match method {
                "load_data" => Ok(Some(Value::Null)),
                "load_setting" => Ok(None),
                "isLogged" => Ok(Some(Value::Bool(false))),
                _ => Err(error("source inspection is read-only")),
            };
        };
        if matches!(method, "load_data" | "save_data" | "delete_data")
            && m["data_key"] == COOKIE_STORE_KEY
        {
            return Ok(Some(Value::Null));
        }
        let key = &id.0;
        match method {
            "load_data" => {
                return Ok(Some(
                    store
                        .load_data(key, field(m, "data_key")?)
                        .map_err(error)?
                        .unwrap_or_default(),
                ));
            }
            "save_data" => store
                .save_data(key, field(m, "data_key")?, &m["data"])
                .map_err(error)?,
            "delete_data" => store
                .delete_data(key, field(m, "data_key")?)
                .map_err(error)?,
            "load_setting" => {
                return store
                    .load_setting(key, field(m, "setting_key")?)
                    .map_err(error);
            }
            "save_setting" => store
                .save_setting(key, field(m, "setting_key")?, &m["data"])
                .map_err(error)?,
            "isLogged" => {
                for name in ["account", "token"] {
                    if store
                        .load_data(key, name)
                        .map_err(error)?
                        .is_some_and(|v| !v.is_null() && v != "" && v != false)
                    {
                        return Ok(Some(Value::Bool(true)));
                    }
                }
                return Ok(Some(Value::Bool(false)));
            }
            _ => return Err(error("unknown source state operation")),
        }
        Ok(Some(Value::Null))
    }

    pub fn install<'js>(self, ctx: &Ctx<'js>, jobs: &Rc<Jobs<'js>>) -> JsResult<Rc<Self>> {
        let globals = ctx.globals();
        let host = Rc::new(self);
        let h = host.clone();
        globals.set(
            "__sync",
            Function::new(ctx.clone(), move |m: JsValue<'js>| sync(&h, &m))?,
        )?;
        // Only the worker owns the queue. Strong links from a JS function
        // back to futures holding JS values would keep the context alive.
        let queue = Rc::downgrade(jobs);
        let h = host.clone();
        globals.set(
            "__async",
            Function::new(
                ctx.clone(),
                move |m: JsValue<'js>, data: Opt<JsValue<'js>>| {
                    let jobs = queue.upgrade().ok_or_else(|| error("source closed"))?;
                    schedule(&jobs, h.clone(), m, data.0)
                },
            )?
            .with_length(2)?,
        )?;
        let convert_message = |kind: String,
                               encode: bool,
                               data: JsValue<'js>,
                               key: JsValue<'js>,
                               iv: JsValue<'js>,
                               hash: Option<String>,
                               string: bool| {
            let output = convert::convert(
                &kind,
                encode,
                bytes(&data)?,
                &bytes(&key)?,
                &bytes(&iv)?,
                hash.as_deref().unwrap_or_default(),
                string,
            )
            .map_err(error)?;
            match output {
                Output::Bytes(bytes) => buffer(data.ctx(), bytes),
                Output::Text(s) => s.into_js(data.ctx()),
            }
        };
        globals.set("__convert", Function::new(ctx.clone(), convert_message)?)?;
        let h = host.clone();
        let budget = jobs.budget.clone();
        globals.set(
            "__modify",
            Function::new(
                ctx.clone(),
                move |data: JsValue<'js>, hook: JsValue<'js>| {
                    modify_image(&h, &budget, &data, &hook)
                },
            )?,
        )?;
        ctx.eval::<(), _>(include_str!("venera_runtime.js"))?;
        Ok(host)
    }
}

fn error(err: impl std::fmt::Display) -> JsError {
    JsError::new_from_js_message("source", "host", err.to_string())
}

pub fn json(value: &JsValue<'_>) -> JsResult<Value> {
    let Some(text) = value.ctx().json_stringify(value.clone())? else {
        return Ok(Value::Null);
    };
    serde_json::from_str(&text.to_string()?).map_err(error)
}

fn buffer<'js>(ctx: &Ctx<'js>, bytes: Vec<u8>) -> JsResult<JsValue<'js>> {
    Ok(ArrayBuffer::new(ctx.clone(), bytes)?.into_value())
}

#[allow(unsafe_code)]
fn copy_array_buffer(buf: &ArrayBuffer<'_>) -> JsResult<Vec<u8>> {
    // SAFETY: `as_bytes()` is copied immediately into an owned `Vec<u8>` without
    // executing any JavaScript or mutating the QuickJS context, so the backing
    // store cannot be written to, detached, or reallocated while the slice lives.
    let slice = unsafe { buf.as_bytes() }.ok_or_else(|| error("detached ArrayBuffer"))?;
    Ok(slice.to_vec())
}

pub fn bytes(value: &JsValue<'_>) -> JsResult<Vec<u8>> {
    if let Some(s) = value.as_string() {
        return Ok(s.to_string()?.into_bytes());
    }
    if value.is_null() || value.is_undefined() {
        return Ok(Vec::new());
    }
    // Venera normally passes ArrayBuffers. Direct bridge calls may pass
    // views instead, so apply the same byteOffset/byteLength normalization.
    let buf = if let Some(buf) = ArrayBuffer::from_value(value.clone()) {
        buf
    } else {
        let ctx = value.ctx();
        // QuickJS's buffer type check leaves a pending TypeError for views.
        let _ = ctx.catch();
        let normalize: Function = ctx.globals().get("__buffer")?;
        normalize.call((value.clone(),))?
    };
    copy_array_buffer(&buf)
}

fn field<'a>(m: &'a Value, name: &str) -> JsResult<&'a str> {
    m[name]
        .as_str()
        .ok_or_else(|| error(format!("missing {name}")))
}

fn random(m: &Value) -> JsResult<Value> {
    let min = m["min"].as_f64().ok_or_else(|| error("invalid minimum"))?;
    let max = m["max"].as_f64().ok_or_else(|| error("invalid maximum"))?;
    if min > max || !(max - min).is_finite() {
        return Err(error("invalid random range"));
    }
    if m["type"] == "int" {
        Ok(json!(rand::random_range(min as i64..=max as i64)))
    } else {
        Ok(json!(rand::random_range(min..=max)))
    }
}

fn sync<'js>(h: &Host, message: &JsValue<'js>) -> JsResult<JsValue<'js>> {
    let ctx = message.ctx();
    let m = json(message)?;
    let value = match field(&m, "method")? {
        "html" => h.docs.borrow_mut().call(&m).map_err(error)?,
        "image" => h.images.borrow_mut().call(&m).map_err(error)?,
        "uuid" => json!(uuid::Uuid::now_v7().to_string()),
        "random" => random(&m)?,
        method @ ("load_data" | "save_data" | "delete_data" | "load_setting" | "save_setting"
        | "isLogged") => {
            let Some(value) = h.state_message(method, &m)? else {
                return Ok(JsValue::new_undefined(ctx.clone()));
            };
            value
        }
        "log" => {
            eprintln!("[{}] {}: {}", m["level"], m["title"], m["content"]);
            Value::Null
        }
        "cookie" => {
            match field(&m, "function")? {
                "clear_all" => h.http.clear_all_cookies().map_err(error)?,
                "set" => {
                    let url = field(&m, "url")?;
                    h.http
                        .set_js_cookies(
                            url,
                            &serde_json::from_value::<Vec<_>>(m["cookies"].clone())
                                .map_err(error)?,
                        )
                        .map_err(error)?;
                }
                "delete" => {
                    let url = field(&m, "url")?;
                    h.http.delete_cookies(url).map_err(error)?;
                }
                _ => return Err(error("unknown cookie operation")),
            }
            Value::Null
        }
        other => return Err(error(format!("unknown message {other}"))),
    };
    ctx.json_parse(value.to_string())
}

fn schedule<'js>(
    jobs: &Jobs<'js>,
    host: Rc<Host>,
    message: JsValue<'js>,
    data: Option<JsValue<'js>>,
) -> JsResult<Promise<'js>> {
    let (promise, resolve, reject) = message.ctx().promise()?;
    let deadline = jobs.budget.deadline();
    jobs.enqueue(async move {
        let ctx = message.ctx();
        match asynchronous(&host, &message, data.as_ref(), deadline).await {
            Ok(value) => resolve.call((value,)),
            Err(JsError::Exception) => reject.call((ctx.catch(),)),
            Err(err) => reject.call((Exception::from_message(ctx.clone(), &err.to_string())?,)),
        }
    });
    Ok(promise)
}

async fn asynchronous<'js>(
    host: &Host,
    message: &JsValue<'js>,
    data: Option<&JsValue<'js>>,
    deadline: Instant,
) -> JsResult<JsValue<'js>> {
    let ctx = message.ctx();
    let m = json(message)?;
    let http = &host.http;
    match field(&m, "method")? {
        "delay" => {
            let ms = m["time"]
                .as_f64()
                .unwrap_or_default()
                .clamp(0.0, 2_147_483_647.0);
            tokio::time::sleep(Duration::from_millis(ms as u64)).await;
            Ok(JsValue::new_undefined(ctx.clone()))
        }
        "cookie" => {
            let cookies = http.get_cookies(field(&m, "url")?).map_err(error)?;
            ctx.json_parse(json!(cookies).to_string())
        }
        "http" => {
            let headers = serde_json::from_value(m["headers"].clone()).map_err(error)?;
            let body = data
                .filter(|v| !v.is_null() && !v.is_undefined())
                .map(bytes)
                .transpose()?;
            let response = http
                .send_request(
                    field(&m, "http_method")?,
                    field(&m, "url")?,
                    &headers,
                    body,
                    m["bytes"] == true,
                )
                .await
                .map_err(error)?;
            let result = Object::new(ctx.clone())?;
            result.set("status", response.status)?;
            result.set(
                "headers",
                ctx.json_parse(json!(response.headers).to_string())?,
            )?;
            match response.body {
                HttpBody::Text(text) => result.set("body", text)?,
                HttpBody::Bytes(b) => result.set("body", buffer(ctx, b)?)?,
            }
            Ok(result.into_value())
        }
        "compute" => {
            let state = host.state.clone();
            let http = http.clone();
            // Dropping the native future wakes sleeping compute and also
            // interrupts synchronous JS in its separate blocking thread.
            let (_cancel, closed) = watch::channel(());
            let value = tokio::task::spawn_blocking(move || {
                compute(Host::new(state, http), &m, deadline, closed)
            })
            .await
            .map_err(error)?
            .map_err(error)?;
            ctx.json_parse(value.to_string())
        }
        _ => Err(error("unknown async message")),
    }
}

fn compute(
    host: Host,
    m: &Value,
    deadline: Instant,
    mut closed: watch::Receiver<()>,
) -> SourceJsResult<Value> {
    let budget = Budget::new(deadline, closed.clone());
    let context = budget.context()?;
    context.with(|ctx| {
        let jobs = Jobs::new(budget, deadline.saturating_duration_since(Instant::now()));
        jobs.begin(deadline);
        host.install(&ctx, &jobs).catch(&ctx)?;
        let code = format!("({}\n)", field(m, "function")?);
        let func: Function = ctx.eval(code).catch(&ctx)?;
        let args = ctx.json_parse(m["args"].to_string()).catch(&ctx)?;
        let args = args.into_array().ok_or_else(|| error("invalid compute arguments"))?;
        let args = args.iter::<JsValue>().collect::<JsResult<Vec<_>>>()?;
        let result: JsValue = func.call((Rest(args),)).catch(&ctx)?;
        let value = if let Some(promise) = result.as_promise() {
            tokio::runtime::Handle::current().block_on(async {
                tokio::select! {
                    _ = closed.changed() => Err(SourceJsError::Stopped),
                    () = tokio::time::sleep_until(deadline) => Err(SourceJsError::Timeout("compute")),
                    result = jobs.settle(&ctx, promise) => result,
                }
            })?
        } else {
            result
        };
        Ok(json(&value).catch(&ctx)?)
    })
}

fn modify_image<'js>(
    host: &Host,
    budget: &Budget,
    data: &JsValue<'js>,
    hook: &JsValue<'js>,
) -> JsResult<JsValue<'js>> {
    let data = bytes(data)?;
    let result = if let Some(script) = hook.as_string() {
        // A new runtime resets QuickJS's stack guard. Bound nested string
        // hooks independently so they can't exhaust the worker's Rust stack.
        if host.depth >= 2 {
            return Err(error("too many nested image hooks"));
        }
        let mut isolated = Host::new(host.state.clone(), host.http.clone());
        isolated.depth = host.depth + 1;
        let code = format!("(()=>{{{}\n;return modifyImage;}})()", script.to_string()?);
        budget.context()?.with(|ctx| {
            let jobs = Jobs::new(budget.clone(), Duration::ZERO);
            let isolated = isolated.install(&ctx, &jobs).catch(&ctx).map_err(error)?;
            let func = ctx.eval(code).catch(&ctx).map_err(error)?;
            transform(&isolated, &data, &func)
                .catch(&ctx)
                .map_err(error)
        })?
    } else {
        transform(host, &data, hook)?
    };
    buffer(hook.ctx(), result)
}

fn transform(host: &Host, bytes: &[u8], hook: &JsValue<'_>) -> JsResult<Vec<u8>> {
    let result = (|| {
        let func = hook
            .as_function()
            .ok_or_else(|| error("invalid modifyImage callback"))?;
        let key = host.images.borrow_mut().decode(bytes).map_err(error)?;
        let image: Constructor = hook.ctx().eval("Image")?;
        let input: Object = image.construct((key,))?;
        let output: Object = func.call((input,))?;
        let id: u32 = output.get("key")?;
        host.images.borrow().png(id as usize).map_err(error)
    })();
    host.images.replace(Images::default());
    result
}
