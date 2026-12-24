use crate::{
    HttpClient,
    convert::{self, Output},
    html::Documents,
    http::HttpBody,
    image_ops::Images,
    jobs::Jobs,
};
use boa_engine::{
    Context, JsArgs, JsError, JsNativeError, JsResult, JsString, JsValue, NativeFunction, Source,
    builtins::promise::PromiseState,
    job::JobExecutor,
    js_string,
    object::builtins::{AlignedVec, JsArrayBuffer},
};
use koma_core::{SourceId, SourceStateStore};
use serde_json::{Value, json};
use std::{cell::RefCell, rc::Rc, sync::Arc, time::Duration};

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
}

impl Host {
    pub fn new(state: Option<InstalledState>, http: Arc<HttpClient>) -> Self {
        Self {
            state,
            http,
            docs: RefCell::default(),
            images: RefCell::default(),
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

    pub fn install(self, ctx: &mut Context) -> JsResult<()> {
        ctx.runtime_limits_mut()
            .set_loop_iteration_limit(10_000_000);
        ctx.insert_data(self);
        for (name, len, func) in [
            ("__sync", 1, NativeFunction::from_fn_ptr(sync)),
            ("__async", 2, NativeFunction::from_async_fn(asynchronous)),
            ("__convert", 7, NativeFunction::from_fn_ptr(convert_message)),
            ("__modify", 2, NativeFunction::from_fn_ptr(modify_image)),
        ] {
            ctx.register_global_builtin_callable(JsString::from(name), len, func)?;
        }
        ctx.eval(Source::from_bytes(include_str!("venera_runtime.js")))?;
        Ok(())
    }

    fn isolated(&self) -> Self {
        Self::new(self.state.clone(), self.http.clone())
    }
}

pub fn host(ctx: &Context) -> JsResult<&Host> {
    ctx.get_data::<Host>()
        .ok_or_else(|| error("missing source host"))
}

fn error(err: impl std::fmt::Display) -> JsError {
    JsNativeError::error().with_message(err.to_string()).into()
}

fn buffer(bytes: Vec<u8>, ctx: &mut Context) -> JsResult<JsValue> {
    Ok(JsArrayBuffer::from_byte_block(AlignedVec::from_iter(0, bytes), ctx)?.into())
}

pub fn bytes(value: &JsValue) -> JsResult<Vec<u8>> {
    if let Some(s) = value.as_string() {
        return Ok(s.to_std_string_lossy().into_bytes());
    }
    if value.is_null_or_undefined() {
        return Ok(Vec::new());
    }
    let obj = value
        .as_object()
        .ok_or_else(|| error("expected ArrayBuffer"))?;
    let buf = JsArrayBuffer::from_object(obj)?;
    Ok(buf
        .data()
        .ok_or_else(|| error("detached ArrayBuffer"))?
        .to_vec())
}

fn convert_message(_: &JsValue, args: &[JsValue], ctx: &mut Context) -> JsResult<JsValue> {
    let arg = |i| args.get_or_undefined(i);
    let string = |i| {
        arg(i)
            .as_string()
            .map_or_else(String::new, |s| s.to_std_string_lossy())
    };
    let output = convert::convert(
        &string(0),
        arg(1).to_boolean(),
        bytes(arg(2))?,
        &bytes(arg(3))?,
        &bytes(arg(4))?,
        &string(5),
        arg(6).to_boolean(),
    )
    .map_err(error)?;
    match output {
        Output::Bytes(data) => buffer(data, ctx),
        Output::Text(s) => Ok(JsString::from(s).into()),
    }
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

fn sync(_: &JsValue, args: &[JsValue], ctx: &mut Context) -> JsResult<JsValue> {
    let m = args
        .get_or_undefined(0)
        .to_json(ctx)?
        .ok_or_else(|| error("missing message"))?;
    let h = host(ctx)?;
    let value = match field(&m, "method")? {
        "html" => h.docs.borrow_mut().call(&m).map_err(error)?,
        "image" => h.images.borrow_mut().call(&m).map_err(error)?,
        "uuid" => json!(uuid::Uuid::now_v7().to_string()),
        "random" => random(&m)?,
        method @ ("load_data" | "save_data" | "delete_data" | "load_setting" | "save_setting"
        | "isLogged") => {
            let Some(value) = h.state_message(method, &m)? else {
                return Ok(JsValue::undefined());
            };
            value
        }
        "log" => {
            eprintln!("[{}] {}: {}", m["level"], m["title"], m["content"]);
            Value::Null
        }
        "cookie" => {
            let url = field(&m, "url")?;
            match field(&m, "function")? {
                "set" => h.http.set_cookies(
                    url,
                    &serde_json::from_value::<Vec<_>>(m["cookies"].clone()).map_err(error)?,
                ),
                "delete" => h.http.delete_cookies(url),
                _ => return Err(error("unknown cookie operation")),
            }
            .map_err(error)?;
            Value::Null
        }
        other => return Err(error(format!("unknown message {other}"))),
    };
    JsValue::from_json(&value, ctx)
}

async fn asynchronous(
    _: &JsValue,
    args: &[JsValue],
    cell: &RefCell<&mut Context>,
) -> JsResult<JsValue> {
    let m = args
        .get_or_undefined(0)
        .to_json(&mut cell.borrow_mut())?
        .ok_or_else(|| error("missing message"))?;
    let http = host(&cell.borrow())?.http.clone();
    match field(&m, "method")? {
        "delay" => {
            let ms = m["time"]
                .as_f64()
                .unwrap_or_default()
                .clamp(0.0, 2_147_483_647.0);
            tokio::time::sleep(Duration::from_millis(ms as u64)).await;
            Ok(JsValue::undefined())
        }
        "cookie" => {
            let cookies = http.get_cookies(field(&m, "url")?).map_err(error)?;
            JsValue::from_json(&json!(cookies), &mut cell.borrow_mut())
        }
        "http" => {
            let headers = serde_json::from_value(m["headers"].clone()).map_err(error)?;
            let data = args.get_or_undefined(1);
            let body = (!data.is_null_or_undefined())
                .then(|| bytes(data))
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
            let ctx = &mut cell.borrow_mut();
            let result = JsValue::from_json(
                &json!({"status":response.status,"headers":response.headers}),
                ctx,
            )?;
            let body = match response.body {
                HttpBody::Text(text) => JsString::from(text).into(),
                HttpBody::Bytes(b) => buffer(b, ctx)?,
            };
            result
                .as_object()
                .ok_or_else(|| error("invalid HTTP response"))?
                .set(js_string!("body"), body, true, ctx)?;
            Ok(result)
        }
        "compute" => {
            let state = host(&cell.borrow())?.state.clone();
            // Dropping the parent job must also wake an isolated compute that
            // is awaiting a timer or I/O when the source is closed.
            let (_cancel, closed) = tokio::sync::oneshot::channel::<()>();
            let value = tokio::task::spawn_blocking(move || {
                let host = Host::new(state, http);
                tokio::runtime::Handle::current().block_on(async {
                    tokio::select! {
                        _ = closed => Err("source closed".to_owned()),
                        result = compute(host, &m) => result.map_err(|e| e.to_string()),
                    }
                })
            })
            .await
            .map_err(error)?
            .map_err(error)?;
            JsValue::from_json(&value, &mut cell.borrow_mut())
        }
        _ => Err(error("unknown async message")),
    }
}

async fn compute(host: Host, m: &Value) -> JsResult<Value> {
    let jobs = Rc::new(Jobs::default());
    let mut ctx = jobs.context()?;
    host.install(&mut ctx)?;
    let script = format!("({})(...{})", field(m, "function")?, m["args"]);
    let result = ctx.eval(Source::from_bytes(&script))?;
    let value = if let Some(promise) = result.as_promise() {
        let cell = RefCell::new(&mut ctx);
        let mut running = Vec::new();
        loop {
            jobs.clone().run_jobs(&mut cell.borrow_mut())?;
            match promise.state() {
                PromiseState::Fulfilled(value) => break value,
                PromiseState::Rejected(reason) => return Err(JsError::from_opaque(reason)),
                PromiseState::Pending if running.is_empty() && jobs.is_idle() => {
                    return Err(error("compute never settled"));
                }
                PromiseState::Pending => jobs.next(&cell, &mut running, None).await?,
            }
        }
    } else {
        result
    };
    Ok(value.to_json(&mut ctx)?.unwrap_or_default())
}

fn modify_image(_: &JsValue, args: &[JsValue], ctx: &mut Context) -> JsResult<JsValue> {
    let data = bytes(args.get_or_undefined(0))?;
    let hook = args.get_or_undefined(1);
    let result = if let Some(script) = hook.as_string() {
        let mut isolated = Context::default();
        host(ctx)?.isolated().install(&mut isolated)?;
        let code = format!(
            "(()=>{{{}\n;return modifyImage;}})()",
            script.to_std_string_lossy()
        );
        let func = isolated.eval(Source::from_bytes(&code))?;
        transform(&data, &func, &mut isolated)?
    } else {
        transform(&data, hook, ctx)?
    };
    buffer(result, ctx)
}

fn transform(bytes: &[u8], hook: &JsValue, ctx: &mut Context) -> JsResult<Vec<u8>> {
    let func = hook
        .as_callable()
        .ok_or_else(|| error("invalid modifyImage callback"))?;
    let key = host(ctx)?
        .images
        .borrow_mut()
        .decode(bytes)
        .map_err(error)?;
    let result = (|| {
        let input = ctx.eval(Source::from_bytes(&format!("new Image({key})")))?;
        let output = func.call(&JsValue::undefined(), &[input], ctx)?;
        let id = output
            .as_object()
            .ok_or_else(|| error("modifyImage must return an Image"))?
            .get(js_string!("key"), ctx)?
            .to_u32(ctx)?;
        host(ctx)?.images.borrow().png(id as usize).map_err(error)
    })();
    host(ctx)?.images.replace(Images::default());
    result
}
