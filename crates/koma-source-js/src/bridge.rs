use crate::{
    HttpClient, SourceJsError, SourceJsResult,
    convert::{self, Output},
    html,
    http::{COOKIE_STORE_KEY, HttpBody},
    image_ops::Images,
    jobs::{Budget, Jobs},
};
use koma_core::{SourceId, SourceStateStore};
use rquickjs::{
    Array, ArrayBuffer, CatchResultExt, Ctx, Error as JsError, Exception, Function, IntoJs, Object,
    Promise, Result as JsResult, Value as JsValue,
    function::{Constructor, Opt, Rest},
    object::Property,
};
use serde_json::{Value, json};
use std::{cell::RefCell, rc::Rc, sync::Arc, time::Duration};
use tokio::{
    sync::{Semaphore, watch},
    time::Instant,
};

#[derive(Clone)]
pub struct InstalledState {
    pub id: SourceId,
    pub store: Arc<dyn SourceStateStore>,
}

pub struct Host {
    // None only during metadata inspection. No store is reachable in that mode.
    state: Option<InstalledState>,
    http: Arc<HttpClient>,
    images: RefCell<Option<Images>>,
    compute_slots: Arc<Semaphore>,
    depth: usize,
}

impl Host {
    pub fn new(state: Option<InstalledState>, http: Arc<HttpClient>) -> Self {
        Self {
            state,
            http,
            images: RefCell::default(),
            compute_slots: Arc::new(Semaphore::new(4)),
            depth: 0,
        }
    }

    fn child(&self) -> Self {
        Self {
            state: self.state.clone(),
            http: self.http.clone(),
            images: RefCell::default(),
            compute_slots: self.compute_slots.clone(),
            depth: self.depth + 1,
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
        let documents = html::documents();
        let h = host.clone();
        globals.set(
            "__sync",
            Function::new(ctx.clone(), move |m: JsValue<'js>| {
                sync(&h, &documents, &m).map_err(|err| throw_host_error(m.ctx(), err))
            })?,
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
                    let ctx = m.ctx().clone();
                    let jobs = queue
                        .upgrade()
                        .ok_or_else(|| throw_host_error(&ctx, error("source closed")))?;
                    schedule(&jobs, h.clone(), m, data.0).map_err(|err| throw_host_error(&ctx, err))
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
            let ctx = data.ctx().clone();
            let output = convert::convert(
                &kind,
                encode,
                required_bytes(&data).map_err(|err| throw_host_error(&ctx, err))?,
                &optional_bytes(&key).map_err(|err| throw_host_error(&ctx, err))?,
                &optional_bytes(&iv).map_err(|err| throw_host_error(&ctx, err))?,
                hash.as_deref().unwrap_or_default(),
                string,
            )
            .map_err(|err| throw_host_error(&ctx, error(err)))?;
            match output {
                Output::Bytes(bytes) => buffer(&ctx, bytes),
                Output::Text(s) => s.into_js(&ctx),
            }
        };
        globals.set("__convert", Function::new(ctx.clone(), convert_message)?)?;
        let h = host.clone();
        let budget = jobs.budget.clone();
        globals.set(
            "__modify_native",
            Function::new(
                ctx.clone(),
                move |image: Constructor<'js>, data: JsValue<'js>, hook: JsValue<'js>| {
                    let ctx = data.ctx().clone();
                    modify_image(&h, &budget, &image, &data, &hook)
                        .map_err(|err| throw_host_error(&ctx, err))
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

pub(crate) fn unwrap_host_error(err: &JsError) -> Option<&str> {
    match err {
        JsError::FromJs {
            from: "source",
            to: "host",
            message: Some(message),
        } => Some(message.as_str()),
        _ => None,
    }
}

fn throw_host_error(ctx: &Ctx<'_>, err: JsError) -> JsError {
    if let Some(message) = unwrap_host_error(&err)
        && let Ok(exception) = Exception::from_message(ctx.clone(), message)
    {
        return ctx.throw(exception.into_value());
    }
    err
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

fn optional_bytes(value: &JsValue<'_>) -> JsResult<Vec<u8>> {
    if value.is_null() || value.is_undefined() {
        return Ok(Vec::new());
    }
    required_bytes(value)
}

#[allow(unsafe_code)]
fn copy_raw_bytes(region: Option<std::ptr::NonNull<[u8]>>) -> JsResult<Vec<u8>> {
    let raw = region.ok_or_else(|| error("detached ArrayBuffer"))?;
    // SAFETY: `raw` points to a live QuickJS ArrayBuffer/TypedArray slice and is
    // copied immediately into an owned `Vec<u8>` without executing JS or mutating
    // the context, so the backing store cannot be detached, aliased, or freed.
    Ok(unsafe { raw.as_ref() }.to_vec())
}

pub fn required_bytes(value: &JsValue<'_>) -> JsResult<Vec<u8>> {
    if let Some(s) = value.as_string() {
        return Ok(s.to_string()?.into_bytes());
    }
    let object = value
        .as_object()
        .ok_or_else(|| error("expected binary data"))?;
    macro_rules! typed_views {
        ($($ty:ty),*) => {$(
            if let Some(view) = object.as_typed_array::<$ty>() {
                return copy_raw_bytes(view.as_raw());
            }
        )*};
    }
    typed_views!(
        u8,
        i8,
        rquickjs::U8Clamped,
        i16,
        u16,
        i32,
        u32,
        i64,
        u64,
        f32,
        f64
    );
    let buffer = ArrayBuffer::from_object(object.clone())
        .ok_or_else(|| error("expected ArrayBuffer or TypedArray"))?;
    copy_raw_bytes(buffer.as_raw())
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

// DOM and image requests are flat records. Read their own enumerable fields
// before borrowing host state, since property getters can re-enter the bridge.
fn sync_message(message: &JsValue<'_>) -> JsResult<Value> {
    let Some(object) = message.as_object() else {
        return json(message);
    };
    if message.is_array() || object.contains_key("toJSON")? {
        return json(message);
    }
    let method: JsValue = object.get("method")?;
    let Some(method) = method.as_string() else {
        return json(message);
    };
    let method = method.to_string()?;
    if !matches!(method.as_str(), "html" | "image") {
        return json(message);
    }
    let mut method = Some(method);
    let mut fields = serde_json::Map::new();
    for key in object.keys::<String>() {
        let key = key?;
        if key == "method"
            && let Some(method) = method.take()
        {
            fields.insert(key, Value::String(method));
            continue;
        }
        let value: JsValue = object.get(key.as_str())?;
        let field = if value.is_undefined() || value.is_symbol() || value.is_function() {
            continue;
        } else if let Some(text) = value.as_string() {
            Value::String(text.to_string()?)
        } else if let Some(n) = value.as_int() {
            Value::from(n)
        } else if let Some(n) = value.as_number() {
            if n.fract() == 0.0 && (0.0..=9_007_199_254_740_991.0).contains(&n) {
                Value::from(n as u64)
            } else {
                // Preserve JSON number formatting and non-finite -> null.
                json(&value)?
            }
        } else if let Some(b) = value.as_bool() {
            Value::Bool(b)
        } else if value.is_null() {
            Value::Null
        } else {
            // Nested input or BigInt: convert this field directly so earlier getters
            // on the outer message are never evaluated twice.
            json(&value)?
        };
        fields.insert(key, field);
    }
    Ok(Value::Object(fields))
}

// Define ordinary own data properties, including names such as __proto__.
fn data_property<T>(value: T) -> Property<T> {
    Property::from(value).writable().enumerable().configurable()
}

fn host_value<'js>(ctx: &Ctx<'js>, value: Value) -> JsResult<JsValue<'js>> {
    match value {
        Value::Null => Ok(JsValue::new_null(ctx.clone())),
        Value::Bool(b) => b.into_js(ctx),
        Value::String(s) => s.into_js(ctx),
        Value::Number(n) => n
            .as_f64()
            .ok_or_else(|| error("invalid host number"))?
            .into_js(ctx),
        Value::Array(items) => {
            let array = Array::new(ctx.clone())?;
            for (i, item) in items.into_iter().enumerate() {
                array
                    .as_object()
                    .prop(i as u32, data_property(host_value(ctx, item)?))?;
            }
            Ok(array.into_value())
        }
        Value::Object(fields) => {
            let object = Object::new(ctx.clone())?;
            for (key, field) in fields {
                object.prop(key, data_property(host_value(ctx, field)?))?;
            }
            Ok(object.into_value())
        }
    }
}

fn sync<'js>(
    h: &Host,
    documents: &impl Fn(&Value) -> Result<Value, &'static str>,
    message: &JsValue<'js>,
) -> JsResult<JsValue<'js>> {
    let ctx = message.ctx();
    let m = sync_message(message)?;
    let value = match field(&m, "method")? {
        "html" => return host_value(ctx, documents(&m).map_err(error)?),
        "image" => {
            let result = h
                .images
                .borrow_mut()
                .as_mut()
                .ok_or_else(|| error("image operation outside modifyImage"))?
                .call(&m)
                .map_err(error)?;
            return host_value(ctx, result);
        }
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
    let ctx = message.ctx().clone();
    let deadline = jobs.current_deadline();
    jobs.enqueue(&ctx, async move {
        asynchronous(&host, &message, data.as_ref(), deadline).await
    })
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
            let headers = if m["headers"].is_null() {
                std::collections::HashMap::new()
            } else {
                serde_json::from_value(m["headers"].clone()).map_err(error)?
            };
            let body = data
                .filter(|v| !v.is_null() && !v.is_undefined())
                .map(required_bytes)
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
            let headers = Object::new(ctx.clone())?;
            for (name, value) in response.headers {
                headers.prop(name, data_property(value))?;
            }
            result.set("headers", headers)?;
            match response.body {
                HttpBody::Text(text) => result.set("body", text)?,
                HttpBody::Bytes(b) => result.set("body", buffer(ctx, b)?)?,
            }
            Ok(result.into_value())
        }
        "compute" => {
            if host.depth != 0 {
                return Err(error("nested compute is not allowed"));
            }
            let permit = host
                .compute_slots
                .clone()
                .try_acquire_owned()
                .map_err(|_| error("compute concurrency limit reached"))?;
            let child = host.child();
            // Dropping the native future wakes sleeping compute and also
            // interrupts synchronous JS in its separate blocking thread.
            let (_cancel, closed) = watch::channel(());
            let value = tokio::task::spawn_blocking(move || {
                let _permit = permit;
                compute(child, &m, deadline, closed)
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
    let context = budget.context(64 * 1024 * 1024)?;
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
    image: &Constructor<'js>,
    data: &JsValue<'js>,
    hook: &JsValue<'js>,
) -> JsResult<JsValue<'js>> {
    let data = required_bytes(data)?;
    let result = if let Some(script) = hook.as_string() {
        // A new runtime resets QuickJS's stack guard. Bound nested string
        // hooks independently so they can't exhaust the worker's Rust stack.
        if host.depth >= 2 {
            return Err(error("too many nested image hooks"));
        }
        let isolated = host.child();
        let code = format!("(()=>{{{}\n;return modifyImage;}})()", script.to_string()?);
        budget.context(64 * 1024 * 1024)?.with(|ctx| {
            let jobs = Jobs::new(budget.clone(), Duration::ZERO);
            let isolated = isolated.install(&ctx, &jobs).catch(&ctx).map_err(error)?;
            let image = ctx.eval("Image").catch(&ctx).map_err(error)?;
            let func = ctx.eval(code).catch(&ctx).map_err(error)?;
            transform(&isolated, &image, &data, &func)
                .catch(&ctx)
                .map_err(error)
        })?
    } else {
        transform(host, image, &data, hook)?
    };
    buffer(hook.ctx(), result)
}

fn transform<'js>(
    host: &Host,
    image: &Constructor<'js>,
    bytes: &[u8],
    hook: &JsValue<'js>,
) -> JsResult<Vec<u8>> {
    let func = hook
        .as_function()
        .ok_or_else(|| error("invalid modifyImage callback"))?;
    let mut frame = host.images.borrow().as_ref().map_or_default(Images::nested);
    let key = frame.decode(bytes).map_err(error)?;
    let outer = host.images.replace(Some(frame));
    let result = (|| {
        let input: Object = image.construct((key,))?;
        let output: Object = func.call((input,))?;
        let id: u32 = output.get("key")?;
        host.images
            .borrow()
            .as_ref()
            .ok_or_else(|| error("missing image frame"))?
            .png(id as usize)
            .map_err(error)
    })();
    host.images.replace(outer);
    result
}
