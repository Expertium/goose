use boa_engine::{
    builtins::promise::PromiseState,
    job::{Job, JobExecutor},
    js_string,
    module::IdleModuleLoader,
    object::{builtins::JsPromise, ObjectInitializer},
    property::{Attribute, PropertyKey},
    Context, JsArgs, JsError, JsNativeError, JsResult, JsValue, NativeFunction, Script, Source,
};
use futures::{stream::FuturesUnordered, FutureExt, StreamExt};
use serde_json::Value;
use std::{
    cell::RefCell,
    collections::{HashSet, VecDeque},
    future::Future,
    io::{self, Write},
    pin::Pin,
    rc::Rc,
    sync::Arc,
    time::Duration,
};
use tokio_util::sync::CancellationToken;

pub(super) type ToolFuture = Pin<Box<dyn Future<Output = Result<Value, String>> + Send>>;
pub(super) type ToolCallback = Arc<dyn Fn(String, Value) -> ToolFuture + Send + Sync>;

const INSTRUCTION_LIMIT: usize = 2_000_000;
static WORKER_SLOTS: tokio::sync::Semaphore = tokio::sync::Semaphore::const_new(4);
pub(super) const DRAIN_TIMEOUT: Duration = Duration::from_millis(500);
const SHUTDOWN_TIMEOUT: Duration = Duration::from_secs(1);
const OUTPUT_LIMIT: usize = 1_000_000;
const OUTPUT_LIMIT_ERROR: &str =
    "Output limit exceeded; return or log only information needed for the next step";
const ERROR_TRUNCATED: &str = "\n[Error truncated: output limit exceeded]";
const RUN_ENTRYPOINT_HELP: &str =
    "Define async function run() { ... } and await tool calls inside it. Goose calls run() automatically. Do not call run() yourself.";

pub(super) fn limit_error(mut error: String) -> String {
    if error.len() > OUTPUT_LIMIT {
        let mut end = OUTPUT_LIMIT - ERROR_TRUNCATED.len();
        while !error.is_char_boundary(end) {
            end -= 1;
        }
        error.truncate(end);
        error.push_str(ERROR_TRUNCATED);
    }
    error
}

#[derive(Default)]
struct Output(Vec<u8>);

impl Write for Output {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        if bytes.len() > OUTPUT_LIMIT - self.0.len() {
            return Err(io::Error::other(OUTPUT_LIMIT_ERROR));
        }
        self.0.extend_from_slice(bytes);
        Ok(bytes.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

struct HostState {
    callback: ToolCallback,
    output: Output,
}

#[derive(Default)]
struct Jobs(RefCell<VecDeque<Job>>);

impl JobExecutor for Jobs {
    fn enqueue_job(self: Rc<Self>, job: Job, _: &mut Context) {
        self.0.borrow_mut().push_back(job);
    }

    fn run_jobs(self: Rc<Self>, _: &mut Context) -> JsResult<()> {
        Err(JsNativeError::error()
            .with_message("Jobs must run on the JavaScript worker")
            .into())
    }
}

fn json_value(value: &JsValue, context: &mut Context) -> JsResult<Option<Value>> {
    fn convert(
        value: &JsValue,
        context: &mut Context,
        seen: &mut HashSet<boa_engine::JsObject>,
        remaining: &mut usize,
        depth: usize,
    ) -> JsResult<Option<Value>> {
        if depth > 64 || *remaining == 0 {
            return Err(JsNativeError::range()
                .with_message("JSON value exceeds the depth or item limit")
                .into());
        }
        *remaining -= 1;
        if value.is_callable() {
            return Err(JsNativeError::typ()
                .with_message("Functions are not JSON values")
                .into());
        }
        let Some(object) = value.as_object() else {
            return value.to_json(context);
        };
        if !seen.insert(object.clone()) {
            return Err(JsNativeError::typ()
                .with_message("cyclic object value")
                .into());
        }
        let result = if object.is_array() {
            let length = object.get(js_string!("length"), context)?.to_u32(context)? as usize;
            if length > *remaining {
                return Err(JsNativeError::range()
                    .with_message("JSON array exceeds the item limit")
                    .into());
            }
            let mut array = Vec::with_capacity(length);
            for index in 0..length {
                let item = object.get(index as u32, context)?;
                array.push(
                    convert(&item, context, seen, remaining, depth + 1)?.unwrap_or(Value::Null),
                );
            }
            Value::Array(array)
        } else {
            let mut map = serde_json::Map::new();
            for key in object.own_property_keys(context)? {
                let name = match &key {
                    PropertyKey::String(name) => name.to_std_string_escaped(),
                    PropertyKey::Index(index) => index.get().to_string(),
                    PropertyKey::Symbol(_) => {
                        return Err(JsNativeError::typ()
                            .with_message("Symbols are not JSON values")
                            .into())
                    }
                };
                let item = object.get(key, context)?;
                if let Some(item) = convert(&item, context, seen, remaining, depth + 1)? {
                    map.insert(name, item);
                }
            }
            Value::Object(map)
        };
        seen.remove(&object);
        Ok(Some(result))
    }
    convert(value, context, &mut HashSet::new(), &mut 10_000, 0)
}

async fn call_tool(
    _: &JsValue,
    args: &[JsValue],
    context: &RefCell<&mut Context>,
) -> JsResult<JsValue> {
    let (name, arguments, callback) = {
        let context = &mut context.borrow_mut();
        let name = args.get_or_undefined(0).as_string().ok_or_else(|| {
            JsNativeError::typ().with_message("tools.call requires an exact tool name string; use list_functions to discover names")
        })?.to_std_string_escaped();
        let arguments = json_value(args.get_or_undefined(1), context)
            .map_err(|e| {
                JsNativeError::typ().with_message(format!("{name}: arguments must be JSON: {e}"))
            })?
            .ok_or_else(|| {
                JsNativeError::typ().with_message(format!(
                    "{name}: pass a JSON argument object, using {{}} for no arguments"
                ))
            })?;
        if !arguments.is_object() {
            return Err(JsNativeError::typ()
                .with_message(format!("{name}: arguments must be a JSON object"))
                .into());
        }
        let callback = context
            .get_data::<HostState>()
            .expect("worker host state")
            .callback
            .clone();
        (name, arguments, callback)
    };
    let result = callback(name.clone(), arguments)
        .await
        .map_err(|e| JsNativeError::error().with_message(format!("Tool {name} failed: {e}")))?;
    JsValue::from_json(&result, &mut context.borrow_mut())
}

fn console(_: &JsValue, args: &[JsValue], context: &mut Context) -> JsResult<JsValue> {
    let line = args
        .iter()
        .map(|value| {
            if let Some(string) = value.as_string() {
                Ok(string.to_std_string_escaped())
            } else {
                json_value(value, context)
                    .map(|v| v.map_or_else(|| "undefined".into(), |v| v.to_string()))
            }
        })
        .collect::<JsResult<Vec<_>>>()?
        .join(" ");
    let mut state = context
        .remove_data::<HostState>()
        .expect("worker host state");
    let result = state
        .output
        .write_all(line.as_bytes())
        .and_then(|()| state.output.write_all(b"\n"));
    context.insert_data(*state);
    result.map_err(|_| JsNativeError::range().with_message(OUTPUT_LIMIT_ERROR))?;
    Ok(JsValue::undefined())
}

async fn evaluate(
    code: &str,
    callback: ToolCallback,
    dispatch: CancellationToken,
) -> Result<String, String> {
    let jobs = Rc::new(Jobs::default());
    // Boa exposes its context-wide instruction counter through the fuzz feature.
    // Unlike per-loop limits, it also bounds synchronous promise continuations.
    let mut context = Context::builder()
        .job_executor(jobs.clone())
        .module_loader(Rc::new(IdleModuleLoader))
        .can_block(false)
        .instructions_remaining(INSTRUCTION_LIMIT)
        .build()
        .map_err(|e| e.to_string())?;
    context
        .runtime_limits_mut()
        .set_loop_iteration_limit(100_000);
    context.runtime_limits_mut().set_recursion_limit(128);
    context.insert_data(HostState {
        callback,
        output: Output::default(),
    });
    let tools = ObjectInitializer::new(&mut context)
        .function(
            NativeFunction::from_async_fn(call_tool),
            js_string!("call"),
            2,
        )
        .build();
    context
        .register_global_property(js_string!("tools"), tools, Attribute::READONLY)
        .map_err(|e| e.to_string())?;
    let mut console_object = ObjectInitializer::new(&mut context);
    for method in ["log", "info", "warn", "error", "debug"] {
        console_object.function(NativeFunction::from_fn_ptr(console), js_string!(method), 0);
    }
    let console_object = console_object.build();
    context
        .register_global_property(js_string!("console"), console_object, Attribute::READONLY)
        .map_err(|e| e.to_string())?;

    let source = format!("{code}\n;run();");
    let script = Script::parse(
        Source::from_bytes(&source).with_path(std::path::Path::new("code_mode.js")),
        None,
        &mut context,
    )
    .map_err(|e| format!("JavaScript syntax error: {e}. {RUN_ENTRYPOINT_HELP}"))?;
    let value = script
        .evaluate_async_with_budget(&mut context, 1024)
        .await
        .map_err(|e| e.to_string())?;
    let promise = value
        .as_object()
        .and_then(|obj| JsPromise::from_object(obj).ok())
        .ok_or(RUN_ENTRYPOINT_HELP)?;
    let context = RefCell::new(&mut context);
    let mut pending = FuturesUnordered::new();
    let result = async {
        loop {
            let job = jobs.0.borrow_mut().pop_front();
            if let Some(job) = job {
                let result = match job {
                    Job::AsyncJob(job) => {
                        pending.push(job.call(&context));
                        Ok(JsValue::undefined())
                    }
                    Job::PromiseJob(job) => job.call(&mut context.borrow_mut()),
                    Job::GenericJob(job) => job.call(&mut context.borrow_mut()),
                    Job::FinalizationRegistryCleanupJob(_) => Ok(JsValue::undefined()),
                    _ => return Err("Timers are not available in code mode".into()),
                };
                result.map_err(|e| e.to_string())?;
            }
            if let Some(Some(result)) = pending.next().now_or_never() {
                result.map_err(|e| e.to_string())?;
            }
            {
                match promise.state() {
                    PromiseState::Pending => {
                        if jobs.0.borrow().is_empty() && pending.is_empty() {
                            std::future::pending::<()>().await;
                        }
                    }
                    PromiseState::Rejected(value) => {
                        return Err(JsError::from_opaque(value).to_string())
                    }
                    PromiseState::Fulfilled(value) => {
                        let context = &mut context.borrow_mut();
                        let result = json_value(&value, context).map_err(|e| {
                            format!(
                            "Unsupported JavaScript return value; return JSON or undefined: {e}"
                        )
                        })?;
                        let mut state = context
                            .remove_data::<HostState>()
                            .expect("worker host state");
                        let mut output = std::mem::take(&mut state.output);
                        context.insert_data(*state);
                        if let Some(result) = result {
                            output
                                .write_all(b"Result: ")
                                .map_err(|_| OUTPUT_LIMIT_ERROR)?;
                            serde_json::to_writer(&mut output, &result)
                                .map_err(|_| OUTPUT_LIMIT_ERROR)?;
                        }
                        return String::from_utf8(output.0).map_err(|e| e.to_string());
                    }
                }
            }
            if jobs.0.borrow().is_empty() && !pending.is_empty() {
                if let Some(result) = pending.next().await {
                    result.map_err(|e| e.to_string())?;
                }
            } else {
                tokio::task::yield_now().await;
            }
        }
    }
    .await;
    dispatch.cancel();
    let _ = tokio::time::timeout(DRAIN_TIMEOUT, async {
        while pending.next().await.is_some() {}
    })
    .await;
    result
}

pub(super) async fn execute(
    code: String,
    callback: ToolCallback,
    timeout: Duration,
    cancellation: CancellationToken,
    dispatch: CancellationToken,
) -> Result<String, String> {
    execute_with_slots(
        code,
        callback,
        timeout,
        cancellation,
        dispatch,
        &WORKER_SLOTS,
    )
    .await
}

async fn execute_with_slots(
    code: String,
    callback: ToolCallback,
    timeout: Duration,
    cancellation: CancellationToken,
    dispatch: CancellationToken,
    slots: &'static tokio::sync::Semaphore,
) -> Result<String, String> {
    let cancel_on_drop = dispatch.clone().drop_guard();
    let deadline = tokio::time::Instant::now() + timeout;
    let permit = tokio::select! {
        biased;
        _ = cancellation.cancelled() => return Err("Execution cancelled".into()),
        _ = tokio::time::sleep_until(deadline) => {
            return Err(format!("Execution timed out after {} seconds while waiting for a JavaScript worker", timeout.as_secs_f64()));
        }
        permit = slots.acquire() => permit.map_err(|e| format!("JavaScript workers unavailable: {e}"))?,
    };
    let worker_cancellation = cancellation.child_token();
    let stop_worker = worker_cancellation.clone();
    let _stop_on_drop = stop_worker.clone().drop_guard();
    let worker_dispatch = dispatch.clone();
    let (sender, receiver) = tokio::sync::oneshot::channel();
    std::thread::Builder::new().name("goose-javascript".into()).spawn(move || {
        // The worker retains its slot even if the caller stops waiting for it.
        let _permit = permit;
        let result = tokio::runtime::Builder::new_current_thread().enable_all().build()
            .map_err(|e| e.to_string()).and_then(|runtime| runtime.block_on(async {
                let execution = evaluate(&code, callback, worker_dispatch.clone());
                tokio::pin!(execution);
                let result = tokio::select! {
                    biased;
                    _ = worker_cancellation.cancelled() => Err("Execution cancelled".into()),
                    _ = tokio::time::sleep_until(deadline) => Err(format!("Execution timed out after {} seconds", timeout.as_secs_f64())),
                    result = &mut execution => {
                        worker_dispatch.cancel();
                        return result;
                    },
                };
                worker_dispatch.cancel();
                // Let dispatched tools observe cancellation and perform cleanup before
                // dropping their futures (which aborts any remaining dispatch tasks).
                let _ = tokio::time::timeout(DRAIN_TIMEOUT, &mut execution).await;
                result
            }));
        let _ = sender.send(result);
    }).map_err(|e| format!("Could not start JavaScript worker: {e}"))?;
    tokio::pin!(receiver);
    let result = tokio::select! {
        biased;
        _ = cancellation.cancelled() => {
            dispatch.cancel();
            stop_worker.cancel();
            // Synchronous Boa work may not yield; do not wait indefinitely for it.
            let _ = tokio::time::timeout(SHUTDOWN_TIMEOUT, receiver).await;
            Err("Execution cancelled".into())
        }
        _ = tokio::time::sleep_until(deadline) => {
            dispatch.cancel();
            stop_worker.cancel();
            let _ = tokio::time::timeout(SHUTDOWN_TIMEOUT, receiver).await;
            Err(format!("Execution timed out after {} seconds", timeout.as_secs_f64()))
        }
        result = &mut receiver => result.map_err(|e| format!("JavaScript worker failed: {e}"))?,
    };
    drop(cancel_on_drop);
    result.map_err(limit_error)
}
