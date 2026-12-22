use boa_engine::{
    ast::{
        declaration::{Binding, Declaration, Variable},
        expression::{
            access::{PropertyAccess, PropertyAccessField},
            literal::Literal,
            Call, Expression, Identifier,
        },
        function::{
            ArrowFunction, AsyncArrowFunction, AsyncFunctionDeclaration, AsyncFunctionExpression,
            FunctionBody, FunctionDeclaration, FunctionExpression,
        },
        scope::Scope,
        statement::Statement,
        visitor::{VisitWith, Visitor},
        Position, Span, Spanned, StatementListItem,
    },
    builtins::promise::PromiseState,
    interner::{Interner, Sym},
    job::{Job, JobExecutor},
    js_string,
    module::IdleModuleLoader,
    object::{builtins::JsPromise, ObjectInitializer},
    parser::Parser,
    property::{Attribute, PropertyKey},
    Context, JsArgs, JsError, JsNativeError, JsResult, JsValue, NativeFunction, Script, Source,
};
use futures::{stream::FuturesUnordered, FutureExt, StreamExt};
use serde_json::Value;
use std::{
    cell::RefCell,
    collections::{HashMap, HashSet, VecDeque},
    future::Future,
    io::{self, Write},
    ops::ControlFlow,
    pin::Pin,
    rc::Rc,
    sync::Arc,
    time::Duration,
};
use tokio_util::sync::CancellationToken;

pub(super) type ToolFuture = Pin<Box<dyn Future<Output = Result<Value, String>> + Send>>;
pub(super) type ToolCallback = Arc<dyn Fn(String, Value) -> ToolFuture + Send + Sync>;

const INSTRUCTION_LIMIT: usize = 2_000_000;
const CODE_LIMIT: usize = 1_000_000;
static WORKER_SLOTS: tokio::sync::Semaphore = tokio::sync::Semaphore::const_new(4);
pub(super) const DRAIN_TIMEOUT: Duration = Duration::from_millis(500);
const SHUTDOWN_TIMEOUT: Duration = Duration::from_secs(1);
const OUTPUT_LIMIT: usize = 1_000_000;
const OUTPUT_LIMIT_ERROR: &str =
    "Output limit exceeded; return or log only information needed for the next step";
const ERROR_TRUNCATED: &str = "\n[Error truncated: output limit exceeded]";
const RUN_ENTRYPOINT_HELP: &str =
    "Define async function run() { ... } and await tool calls inside it. Goose calls run() automatically. Do not call run() yourself.";
const INSTRUMENTED_LIMIT: usize = CODE_LIMIT * 2;
const SETUP_SCRIPT: &str = r#"(() => {
  const calls = new Map(), apply = Reflect.apply, get = calls.get.bind(calls), set = calls.set.bind(calls);
  let explicitTop, explicitBody, storedEntry, fallbackValue, fallbackActive = false, explicitRunObserved = false, callDepth = 0, scheduledCandidates = 0, nextCandidate = 0;
  const activeCandidates = new Set();
  const topRun = () => { const probe = globalThis.__gooseTopRun; return typeof probe === "function" ? probe() : undefined; };
  const releaseCandidate = () => { const first = activeCandidates.values().next().value; if (first !== undefined) activeCandidates.delete(first); };
  const wrap = (f, self, meta) => {
    if (typeof f !== "function") return f;
    const topSite = meta & 1, recursive = meta & 2;
    return (...args) => {
      const isEntry = f === topRun(), nested = callDepth > 0;
      if (isEntry && fallbackActive && !recursive) return fallbackValue;
      if (isEntry) explicitRunObserved = true;
      let threw = false, error, value;
      callDepth++;
      try { value = apply(f, self, args); } catch (caught) { threw = true; error = caught; } finally { callDepth--; }
      let slot = get(f);
      if (!slot) { slot = {}; set(f, slot); }
      const record = { threw, error, value };
      if (topSite) { slot.top = record; if (isEntry) explicitTop = record; }
      else if (!nested && !recursive) { slot.body = record; if (isEntry) explicitBody = record; }
      if (isEntry) {
        if (value && typeof value.then === "function") { try { value.then(releaseCandidate, () => {}); } catch {} }
        else if (!threw) releaseCandidate();
      }
      if (threw) throw error;
      return value;
    };
  };
  const candidates = new WeakSet();
  const active = fn => {
    if (typeof fn !== "function") return fn;
    const proxy = new Proxy(fn, { apply(target, self, args) {
      const id = ++nextCandidate;
      activeCandidates.add(id);
      let result;
      try { result = apply(target, self, args); } catch (error) { activeCandidates.delete(id); throw error; }
      if (!result || typeof result.then !== "function") { activeCandidates.delete(id); return result; }
      let done = false;
      const doneOnce = () => { if (!done) { done = true; activeCandidates.delete(id); } };
      try { result.then(doneOnce, doneOnce); } catch { doneOnce(); }
      return result;
    } });
    candidates.add(proxy);
    return proxy;
  };
  const originalThen = Promise.prototype.then;
  Promise.prototype.then = function (onFulfilled, onRejected) {
    const candidateF = typeof onFulfilled === "function" && candidates.has(onFulfilled), candidateR = typeof onRejected === "function" && candidates.has(onRejected);
    if (!candidateF && !candidateR) return apply(originalThen, this, arguments);
    scheduledCandidates++;
    let released = false;
    const release = () => { if (!released) { released = true; scheduledCandidates--; } };
    const wrapCallback = (cb, reject) => function (...args) {
      release();
      if (typeof cb === "function") return apply(cb, this, args);
      if (reject) throw args[0];
      return args[0];
    };
    return apply(originalThen, this, [wrapCallback(onFulfilled, false), wrapCallback(onRejected, true)]);
  };
  const define = (name, value) => Object.defineProperty(globalThis, name, { value });
  define("__gooseCall", (f, meta) => wrap(f, undefined, meta));
  define("__gooseGlobal", (o, meta) => ({ get run() { return wrap(o.run, o, meta); } }));
  define("__gooseSetEntry", entry => { storedEntry = entry; });
  define("__goosePending", () => activeCandidates.size > 0 || (scheduledCandidates > 0 && explicitRunObserved));
  define("__gooseActive", active);
  define("__gooseFinish", () => {
    const entry = storedEntry;
    if (entry && entry.found && typeof entry.value === "function") {
      const slot = get(entry.value);
      if (slot && slot.top && !slot.top.threw) return slot.top.value;
      if (slot && slot.body && !slot.body.threw) return slot.body.value;
      fallbackActive = true; fallbackValue = entry.value(); return fallbackValue;
    }
    if (explicitTop && !explicitTop.threw) return explicitTop.value;
    if (explicitBody && !explicitBody.threw) return explicitBody.value;
    throw new TypeError("run is not a function");
  });
})();"#;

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

fn unique_tag(interner: &Interner) -> String {
    const SUFFIXES: &str = "Call Global SetEntry Finish TopRun Active Pending";
    (0usize..)
        .map(|suffix| format!("__goose{suffix}"))
        .find(|base| {
            interner.get(base.as_str()).is_none()
                && SUFFIXES
                    .split(' ')
                    .all(|suffix| interner.get(format!("{base}{suffix}").as_str()).is_none())
        })
        .expect("an unused identifier always exists")
}

#[derive(Default)]
struct Liveness {
    refs: HashMap<Sym, usize>,
    self_syms: Vec<Sym>,
    candidates: Vec<(Sym, Span)>,
}

impl Liveness {
    fn reference(&mut self, sym: &Sym) {
        if !self.self_syms.contains(sym) {
            *self.refs.entry(*sym).or_default() += 1;
        }
    }
}

fn is_function_expression(expression: &Expression) -> bool {
    matches!(
        expression.flatten(),
        Expression::FunctionExpression(_)
            | Expression::ArrowFunction(_)
            | Expression::AsyncArrowFunction(_)
            | Expression::AsyncFunctionExpression(_)
            | Expression::GeneratorExpression(_)
            | Expression::AsyncGeneratorExpression(_)
    )
}

impl Liveness {
    fn mark_declaration<F: FnOnce(&mut Self) -> ControlFlow<()>>(
        &mut self,
        name: Identifier,
        body: &FunctionBody,
        visit: F,
    ) -> ControlFlow<()> {
        self.candidates
            .push((name.sym(), declaration_span(name, body)));
        self.self_syms.push(name.sym());
        let result = visit(self);
        self.self_syms.pop();
        result
    }
}

#[rustfmt::skip]
impl<'ast> Visitor<'ast> for Liveness {
    type BreakTy = ();

    fn visit_sym(&mut self, sym: &'ast Sym) -> ControlFlow<()> { self.reference(sym); ControlFlow::Continue(()) }
    fn visit_literal(&mut self, literal: &'ast Literal) -> ControlFlow<()> {
        if let Some(sym) = literal.as_string() { self.reference(&sym); }
        literal.visit_with(self)
    }
    fn visit_variable(&mut self, variable: &'ast Variable) -> ControlFlow<()> {
        if let Binding::Identifier(identifier) = variable.binding() {
            if let Some(init) = variable.init().filter(|init| is_function_expression(init)) {
                self.candidates.push((identifier.sym(), init.span()));
                self.self_syms.push(identifier.sym());
                let result = init.visit_with(self);
                self.self_syms.pop();
                return result;
            }
        }
        variable.visit_with(self)
    }
    fn visit_function_declaration(&mut self, d: &'ast FunctionDeclaration) -> ControlFlow<()> { self.mark_declaration(d.name(), d.body(), |this| d.visit_with(this)) }
    fn visit_async_function_declaration(&mut self, d: &'ast AsyncFunctionDeclaration) -> ControlFlow<()> { self.mark_declaration(d.name(), d.body(), |this| d.visit_with(this)) }
}

type PosKey = (u32, u32);

fn expression_names(
    internal: Option<Identifier>,
    binding: Option<Sym>,
) -> (Option<Sym>, Option<Sym>) {
    let internal = internal.map(|identifier| identifier.sym());
    match binding {
        Some(binding) => (Some(binding), internal.filter(|name| *name != binding)),
        None => (internal, None),
    }
}

fn declaration_span(name: Identifier, body: &FunctionBody) -> Span {
    Span::new(name.span().start(), body.span().end())
}

fn position_key(position: Position) -> PosKey {
    (position.line_number(), position.column_number())
}

fn span_range(span: Span) -> (PosKey, PosKey) {
    (position_key(span.start()), position_key(span.end()))
}

fn merge_ranges(mut ranges: Vec<(PosKey, PosKey)>) -> Vec<(PosKey, PosKey)> {
    ranges.sort_unstable();
    let mut merged: Vec<(PosKey, PosKey)> = Vec::with_capacity(ranges.len());
    for (start, end) in ranges {
        if let Some(last) = merged.last_mut() {
            if start <= last.1 {
                last.1 = last.1.max(end);
                continue;
            }
        }
        merged.push((start, end));
    }
    merged
}

fn in_ranges(ranges: &[(PosKey, PosKey)], span: Span) -> bool {
    let (start, end) = span_range(span);
    let index = ranges.partition_point(|(_, range_end)| *range_end < start);
    index < ranges.len() && ranges[index].0 <= start && end <= ranges[index].1
}

struct CallSite {
    span: Span,
    is_global: bool,
    top: bool,
    deferred: bool,
    unit: Option<usize>,
    recursive: bool,
}

struct FunctionUnit {
    span: Span,
    declaration: bool,
    name: Option<Sym>,
    alias: Option<Sym>,
    calls: Vec<Sym>,
    direct: bool,
    candidate: bool,
}

struct CallCollector<'a> {
    run_sym: Sym,
    global_syms: &'a [Sym],
    dead: &'a [(PosKey, PosKey)],
    frames: Vec<(usize, bool)>,
    var_names: Vec<Sym>,
    units: Vec<FunctionUnit>,
    sites: Vec<CallSite>,
}

impl CallCollector<'_> {
    fn visit_unit<F>(
        &mut self,
        span: Span,
        declaration: bool,
        (name, alias): (Option<Sym>, Option<Sym>),
        visit: F,
    ) -> ControlFlow<()>
    where
        F: FnOnce(&mut Self) -> ControlFlow<()>,
    {
        let dead = self.frames.last().is_some_and(|frame| frame.1) || in_ranges(self.dead, span);
        let index = self.units.len();
        self.units.push(FunctionUnit {
            span,
            declaration,
            name,
            alias,
            calls: Vec::new(),
            direct: false,
            candidate: false,
        });
        self.frames.push((index, dead));
        let names = std::mem::take(&mut self.var_names);
        let result = visit(self);
        self.var_names = names;
        self.frames.pop();
        result
    }

    fn visit_decl<F>(&mut self, name: Identifier, body: &FunctionBody, visit: F) -> ControlFlow<()>
    where
        F: FnOnce(&mut Self) -> ControlFlow<()>,
    {
        self.visit_unit(
            declaration_span(name, body),
            true,
            (Some(name.sym()), None),
            visit,
        )
    }

    fn visit_expr<F>(
        &mut self,
        span: Span,
        names: (Option<Sym>, Option<Sym>),
        visit: F,
    ) -> ControlFlow<()>
    where
        F: FnOnce(&mut Self) -> ControlFlow<()>,
    {
        self.visit_unit(span, false, names, visit)
    }
}

impl<'ast> Visitor<'ast> for CallCollector<'_> {
    type BreakTy = ();

    fn visit_function_declaration(
        &mut self,
        declaration: &'ast FunctionDeclaration,
    ) -> ControlFlow<()> {
        self.visit_decl(declaration.name(), declaration.body(), |v| {
            declaration.visit_with(v)
        })
    }

    fn visit_async_function_declaration(
        &mut self,
        declaration: &'ast AsyncFunctionDeclaration,
    ) -> ControlFlow<()> {
        self.visit_decl(declaration.name(), declaration.body(), |v| {
            declaration.visit_with(v)
        })
    }

    fn visit_function_expression(
        &mut self,
        expression: &'ast FunctionExpression,
    ) -> ControlFlow<()> {
        let names = expression_names(expression.name(), self.var_names.last().copied());
        self.visit_expr(expression.span(), names, |v| expression.visit_with(v))
    }

    fn visit_async_function_expression(
        &mut self,
        expression: &'ast AsyncFunctionExpression,
    ) -> ControlFlow<()> {
        let names = expression_names(expression.name(), self.var_names.last().copied());
        self.visit_expr(expression.span(), names, |v| expression.visit_with(v))
    }

    fn visit_arrow_function(&mut self, function: &'ast ArrowFunction) -> ControlFlow<()> {
        let name = self.var_names.last().copied();
        self.visit_expr(function.span(), (name, None), |v| function.visit_with(v))
    }

    fn visit_async_arrow_function(
        &mut self,
        function: &'ast AsyncArrowFunction,
    ) -> ControlFlow<()> {
        let name = self.var_names.last().copied();
        self.visit_expr(function.span(), (name, None), |v| function.visit_with(v))
    }

    fn visit_variable(&mut self, variable: &'ast Variable) -> ControlFlow<()> {
        let pushed = match variable.binding() {
            Binding::Identifier(identifier) => {
                self.var_names.push(identifier.sym());
                true
            }
            _ => false,
        };
        let result = variable.visit_with(self);
        if pushed {
            self.var_names.pop();
        }
        result
    }

    fn visit_call(&mut self, call: &'ast Call) -> ControlFlow<()> {
        let frame = self.frames.last().copied();
        let unit = frame.map(|(index, _)| index);
        let in_function = frame.is_some();
        let dead = frame.is_some_and(|(_, dead)| dead);
        let top = !in_function;
        let deferred = in_function && !dead;
        let callee = call.function().flatten();
        let callee_name = match callee {
            Expression::Identifier(identifier) => Some(identifier.sym()),
            Expression::PropertyAccess(PropertyAccess::Simple(access)) => match access.field() {
                PropertyAccessField::Const(field) => Some(field.sym()),
                PropertyAccessField::Expr(field) => match field.flatten() {
                    Expression::Literal(literal) => literal.as_string(),
                    _ => None,
                },
            },
            _ => None,
        };
        if let (Some((index, false)), Some(name)) = (frame, callee_name) {
            self.units[index].calls.push(name);
        }
        match callee {
            Expression::Identifier(identifier) if identifier.sym() == self.run_sym => {
                if let Some((index, false)) = frame {
                    self.units[index].direct = true;
                }
                self.sites.push(CallSite {
                    span: identifier.span(),
                    is_global: false,
                    top,
                    deferred,
                    unit,
                    recursive: false,
                });
            }
            Expression::PropertyAccess(PropertyAccess::Simple(access)) => {
                if let Expression::Identifier(target) = access.target() {
                    let field_is_run = match access.field() {
                        PropertyAccessField::Const(field) => field.sym() == self.run_sym,
                        PropertyAccessField::Expr(field) => matches!(
                            field.flatten(),
                            Expression::Literal(literal)
                                if literal.as_string() == Some(self.run_sym)
                        ),
                    };
                    if field_is_run && self.global_syms.contains(&target.sym()) {
                        if let Some((index, false)) = frame {
                            self.units[index].direct = true;
                        }
                        self.sites.push(CallSite {
                            span: target.span(),
                            is_global: true,
                            top,
                            deferred,
                            unit,
                            recursive: false,
                        });
                    }
                }
            }
            _ => {}
        }
        call.visit_with(self)
    }
}

fn instrument_call_sites(code: &str) -> Result<(String, String, bool), String> {
    let mut interner = Interner::default();
    let script = Parser::new(Source::from_bytes(code))
        .parse_script(&Scope::default(), &mut interner)
        .map_err(|e| format!("JavaScript syntax error: {e}. {RUN_ENTRYPOINT_HELP}"))?;
    let tag = unique_tag(&interner);
    let Some(run_sym) = interner.get("run") else {
        return Ok((tag, code.to_string(), false));
    };
    let global_syms: Vec<Sym> = ["globalThis", "window", "self"]
        .into_iter()
        .filter_map(|name| interner.get(name))
        .collect();
    let mut liveness = Liveness::default();
    let _ = script.statements().visit_with(&mut liveness);
    let dead = merge_ranges(
        liveness
            .candidates
            .iter()
            .filter(|(name, _)| liveness.refs.get(name).copied().unwrap_or(0) == 0)
            .map(|(_, span)| span_range(*span))
            .collect(),
    );
    let mut collector = CallCollector {
        run_sym,
        global_syms: &global_syms,
        dead: &dead,
        frames: Vec::new(),
        var_names: Vec::new(),
        units: Vec::new(),
        sites: Vec::new(),
    };
    let _ = script.statements().visit_with(&mut collector);
    if collector.sites.is_empty() {
        return Ok((tag, code.to_string(), false));
    }
    let mut by_name: HashMap<Sym, Vec<usize>> = HashMap::new();
    let mut callers: HashMap<Sym, Vec<usize>> = HashMap::new();
    for (index, unit) in collector.units.iter().enumerate() {
        for name in [unit.name, unit.alias].into_iter().flatten() {
            by_name.entry(name).or_default().push(index);
        }
        for &name in &unit.calls {
            callers.entry(name).or_default().push(index);
        }
    }
    let mut queue = VecDeque::new();
    for (index, unit) in collector.units.iter_mut().enumerate() {
        if unit.direct {
            unit.candidate = true;
            queue.push_back(index);
        }
    }
    while let Some(index) = queue.pop_front() {
        let names = [collector.units[index].name, collector.units[index].alias];
        for name in names.into_iter().flatten() {
            if let Some(callers) = callers.get(&name) {
                for &caller in callers {
                    if !collector.units[caller].candidate {
                        collector.units[caller].candidate = true;
                        queue.push_back(caller);
                    }
                }
            }
        }
    }
    for (index, unit) in collector.units.iter().enumerate() {
        if [unit.name, unit.alias]
            .into_iter()
            .flatten()
            .any(|name| name == run_sym)
        {
            queue.push_back(index);
        }
    }
    let mut reachable = HashSet::new();
    while let Some(index) = queue.pop_front() {
        if !reachable.insert(index) {
            continue;
        }
        for name in &collector.units[index].calls {
            if let Some(targets) = by_name.get(name) {
                queue.extend(
                    targets
                        .iter()
                        .copied()
                        .filter(|target| !reachable.contains(target)),
                );
            }
        }
    }
    for site in &mut collector.sites {
        site.recursive = site.unit.is_some_and(|index| reachable.contains(&index));
    }
    let candidate_count = collector.units.iter().filter(|unit| unit.candidate).count();
    let has_deferred_calls = collector.sites.iter().any(|site| site.deferred);
    let estimated = code
        .len()
        .saturating_add(collector.sites.len().saturating_mul(tag.len() + 24))
        .saturating_add(candidate_count.saturating_mul(tag.len() + 40));
    if estimated > INSTRUMENTED_LIMIT {
        return Err(
            "JavaScript code is too large after call-site instrumentation; reduce run() calls"
                .into(),
        );
    }
    // One linear pass over source newlines. Cached per-line char offsets keep total work linear
    // even when many edits land on the same line.
    let mut line_ranges = Vec::new();
    let mut line_start = 0;
    let mut characters = code.char_indices().peekable();
    while let Some((index, character)) = characters.next() {
        let next_line = match character {
            '\r' if matches!(characters.peek(), Some(&(_, '\n'))) => {
                characters.next();
                characters.peek().map_or(code.len(), |&(next, _)| next)
            }
            '\r' | '\n' | '\u{2028}' | '\u{2029}' => index + character.len_utf8(),
            _ => continue,
        };
        line_ranges.push((line_start, index));
        line_start = next_line;
    }
    line_ranges.push((line_start, code.len()));
    let line_offsets =
        |position: Position, cache: &mut HashMap<usize, Vec<usize>>| -> Option<usize> {
            let line_index = position.line_number() as usize - 1;
            let (line_start, line_end) = *line_ranges.get(line_index)?;
            let line = code.get(line_start..line_end)?;
            let offsets = cache.entry(line_index).or_insert_with(|| {
                line.char_indices()
                    .map(|(index, _)| index)
                    .chain(std::iter::once(line.len()))
                    .collect()
            });
            let column = position.column_number() as usize;
            Some(
                line_start
                    + offsets
                        .get(column - 1)
                        .copied()
                        .unwrap_or(line_end - line_start),
            )
        };
    let mut offsets_cache = HashMap::new();
    let mut edits = Vec::with_capacity(collector.sites.len());
    for site in collector.sites {
        let start =
            line_offsets(site.span.start(), &mut offsets_cache).ok_or("Invalid call-site start")?;
        let end =
            line_offsets(site.span.end(), &mut offsets_cache).ok_or("Invalid call-site end")?;
        let top = if site.top { 1 } else { 0 };
        let meta = top | if site.recursive { 2 } else { 0 };
        let replacement = if site.is_global {
            format!(
                "{tag}Global({}, {meta})",
                code.get(start..end).ok_or("Invalid call-site text")?
            )
        } else {
            format!("{tag}Call(run, {meta})")
        };
        edits.push((start, end, replacement));
    }
    let top_decls: HashSet<Sym> = script
        .statements()
        .iter()
        .filter_map(|item| match item {
            StatementListItem::Declaration(declaration) => match declaration.as_ref() {
                Declaration::FunctionDeclaration(function) => Some(function.name().sym()),
                Declaration::AsyncFunctionDeclaration(function) => Some(function.name().sym()),
                _ => None,
            },
            _ => None,
        })
        .collect();
    let mut hoisted = Vec::new();
    for unit in &collector.units {
        if !unit.candidate {
            continue;
        }
        if unit.declaration {
            if let Some(name) = unit.name {
                if top_decls.contains(&name) {
                    hoisted.push(name);
                    continue;
                }
                let name = interner.resolve_expect(name).utf8().unwrap_or_default();
                let end = line_offsets(unit.span.end(), &mut offsets_cache)
                    .ok_or("Invalid function end")?;
                edits.push((end, end, format!(";{name}={tag}Active({name});")));
            }
        } else {
            let start = line_offsets(unit.span.start(), &mut offsets_cache)
                .ok_or("Invalid function start")?;
            let end =
                line_offsets(unit.span.end(), &mut offsets_cache).ok_or("Invalid function end")?;
            edits.push((start, start, format!("{tag}Active(")));
            edits.push((end, end, ")".into()));
        }
    }
    if !hoisted.is_empty() {
        let mut offset = 0usize;
        for item in script.statements().iter() {
            let StatementListItem::Statement(statement) = item else {
                break;
            };
            let Statement::Expression(expression) = statement.as_ref() else {
                break;
            };
            if !matches!(expression.flatten(), Expression::Literal(literal) if literal.as_string().is_some())
            {
                break;
            }
            offset = line_offsets(expression.span().end(), &mut offsets_cache)
                .ok_or("Invalid directive")?;
        }
        if offset > 0 {
            while offset < code.len()
                && (code.as_bytes()[offset].is_ascii_whitespace()
                    || code.as_bytes()[offset] == b';')
            {
                offset += 1;
            }
        }
        let mut prelude = String::from(";");
        for name in hoisted {
            let name = interner.resolve_expect(name).utf8().unwrap_or_default();
            prelude.push_str(&format!("{name}={tag}Active({name});"));
        }
        edits.push((offset, offset, prelude));
    }
    edits.sort_by_key(|edit| (edit.0, edit.1));
    let mut instrumented = String::with_capacity(code.len() + edits.len() * 20);
    let mut cursor = 0;
    for (start, end, replacement) in edits {
        if start < cursor || end > code.len() {
            return Err("Overlapping call sites".into());
        }
        instrumented.push_str(code.get(cursor..start).ok_or("Invalid edit range")?);
        instrumented.push_str(&replacement);
        cursor = end;
    }
    instrumented.push_str(code.get(cursor..).ok_or("Invalid edit end")?);
    instrumented.push_str(&format!(
        "\n;function {tag}TopRun() {{ try {{ return run; }} catch {{ return undefined; }} }}\n"
    ));
    Ok((tag, instrumented, has_deferred_calls))
}

fn evaluate_boolean(context: &mut Context, source: &str) -> Result<bool, String> {
    Ok(Script::parse(Source::from_bytes(source), None, context)
        .map_err(|e| e.to_string())?
        .evaluate(context)
        .map_err(|e| e.to_string())?
        .to_boolean())
}

fn entry_snapshot(tag: &str) -> String {
    format!(
        "{tag}SetEntry((() => {{ try {{ return {{ found: true, value: run }}; }} catch (error) {{ if (error instanceof ReferenceError) return {{ found: false, value: undefined }}; throw error; }} }})())"
    )
}

fn pending_work(context: &RefCell<&mut Context>, tag: &str) -> Result<bool, String> {
    evaluate_boolean(&mut context.borrow_mut(), &format!("{tag}Pending()"))
}

fn refresh_entry(context: &mut Context, tag: &str) -> Result<(), String> {
    evaluate_boolean(context, &entry_snapshot(tag)).map(|_| ())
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

    let (tag, instrumented, has_deferred_calls) = instrument_call_sites(code)?;
    let setup = SETUP_SCRIPT.replace("__goose", &tag);
    Script::parse(Source::from_bytes(&setup), None, &mut context)
        .map_err(|e| e.to_string())?
        .evaluate(&mut context)
        .map_err(|e| e.to_string())?;
    let user = Script::parse(
        Source::from_bytes(&instrumented).with_path(std::path::Path::new("code_mode.js")),
        None,
        &mut context,
    )
    .map_err(|e| format!("JavaScript syntax error: {e}. {RUN_ENTRYPOINT_HELP}"))?;
    user.evaluate_async_with_budget(&mut context, 1024)
        .await
        .map_err(|e| e.to_string())?;
    let context = RefCell::new(&mut context);
    let mut pending = FuturesUnordered::new();
    let result = async {
        if has_deferred_calls {
            loop {
                if !pending_work(&context, &tag)? {
                    break;
                }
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
                    continue;
                }
                if let Some(ready) = pending.next().now_or_never() {
                    let Some(result) = ready else {
                        break;
                    };
                    result.map_err(|e| e.to_string())?;
                    continue;
                }
                if pending.is_empty() {
                    break;
                }
                if let Some(result) = pending.next().await {
                    result.map_err(|e| e.to_string())?;
                }
            }
        }
        refresh_entry(&mut context.borrow_mut(), &tag)?;
        let value = {
            let mut context = context.borrow_mut();
            let finish = Script::parse(
                Source::from_bytes(&format!("{tag}Finish()")),
                None,
                &mut context,
            )
            .map_err(|e| e.to_string())?;
            finish.evaluate(&mut context).map_err(|e| e.to_string())?
        };
        let promise = value
            .as_object()
            .and_then(|obj| JsPromise::from_object(obj).ok())
            .ok_or(RUN_ENTRYPOINT_HELP)?;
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
    if code.len() > CODE_LIMIT {
        return Err(format!(
            "JavaScript code is too long ({} bytes; limit {CODE_LIMIT} bytes)",
            code.len()
        ));
    }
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
#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

    async fn execute(
        code: String,
        callback: ToolCallback,
        timeout: Duration,
        cancellation: CancellationToken,
        dispatch: CancellationToken,
    ) -> Result<String, String> {
        // Keep timeout-focused tests independent of pool saturation, tested separately below.
        static SLOTS: tokio::sync::Semaphore = tokio::sync::Semaphore::const_new(32);
        execute_with_slots(code, callback, timeout, cancellation, dispatch, &SLOTS).await
    }

    #[tokio::test]
    async fn worker_capacity_bounds_concurrency_and_waiting_is_cancellable() {
        static SLOTS: tokio::sync::Semaphore = tokio::sync::Semaphore::const_new(2);
        let active = Arc::new(AtomicUsize::new(0));
        let peak = Arc::new(AtomicUsize::new(0));
        let started = Arc::new(tokio::sync::Notify::new());
        let release = CancellationToken::new();
        let callback: ToolCallback = Arc::new({
            let active = active.clone();
            let peak = peak.clone();
            let started = started.clone();
            let release = release.clone();
            move |_, _| {
                let active = active.clone();
                let peak = peak.clone();
                let started = started.clone();
                let release = release.clone();
                Box::pin(async move {
                    struct Active(Arc<AtomicUsize>);
                    impl Drop for Active {
                        fn drop(&mut self) {
                            self.0.fetch_sub(1, Ordering::SeqCst);
                        }
                    }
                    let count = active.fetch_add(1, Ordering::SeqCst) + 1;
                    let _active = Active(active);
                    peak.fetch_max(count, Ordering::SeqCst);
                    started.notify_one();
                    release.cancelled().await;
                    Ok(json!(true))
                })
            }
        });
        let spawn = || {
            tokio::spawn(execute_with_slots(
                "async function run() { return await tools.call('wait', {}); }".into(),
                callback.clone(),
                Duration::from_secs(10),
                CancellationToken::new(),
                CancellationToken::new(),
                &SLOTS,
            ))
        };
        let first = spawn();
        let second = spawn();
        tokio::time::timeout(Duration::from_secs(2), async {
            while active.load(Ordering::SeqCst) < 2 {
                started.notified().await;
            }
        })
        .await
        .unwrap();
        assert_eq!(SLOTS.available_permits(), 0);
        let dispatch = CancellationToken::new();
        let error = execute_with_slots(
            "async function run() { return 42; }".into(),
            echo(),
            Duration::from_millis(50),
            CancellationToken::new(),
            dispatch.clone(),
            &SLOTS,
        )
        .await
        .unwrap_err();
        assert!(error.contains("waiting for a JavaScript worker"), "{error}");
        assert!(dispatch.is_cancelled());
        let token = CancellationToken::new();
        let dispatch = CancellationToken::new();
        let queued = execute_with_slots(
            "async function run() { return 42; }".into(),
            echo(),
            Duration::from_secs(10),
            token.clone(),
            dispatch.clone(),
            &SLOTS,
        );
        tokio::pin!(queued);
        assert!(queued.as_mut().now_or_never().is_none());
        token.cancel();
        assert_eq!(queued.await.unwrap_err(), "Execution cancelled");
        assert!(dispatch.is_cancelled());
        release.cancel();
        assert_eq!(first.await.unwrap().unwrap(), "Result: true");
        assert_eq!(second.await.unwrap().unwrap(), "Result: true");
        assert_eq!(peak.load(Ordering::SeqCst), 2);
        assert_eq!(
            execute_with_slots(
                "async function run() { return 42; }".into(),
                echo(),
                Duration::from_secs(2),
                CancellationToken::new(),
                CancellationToken::new(),
                &SLOTS,
            )
            .await
            .unwrap(),
            "Result: 42"
        );
    }

    #[tokio::test]
    async fn abandoned_worker_retains_capacity_until_it_finishes() {
        static SLOTS: tokio::sync::Semaphore = tokio::sync::Semaphore::const_new(1);
        let started = Arc::new(tokio::sync::Notify::new());
        let (release, blocked) = std::sync::mpsc::channel();
        let blocked = std::sync::Mutex::new(blocked);
        let callback: ToolCallback = Arc::new({
            let started = started.clone();
            move |_, _| {
                started.notify_one();
                let _ = blocked.lock().unwrap().recv_timeout(Duration::from_secs(5));
                Box::pin(async { Ok(Value::Null) })
            }
        });
        let token = CancellationToken::new();
        let execution = tokio::spawn(execute_with_slots(
            "async function run() { await tools.call('block', {}); }".into(),
            callback,
            Duration::from_secs(10),
            token.clone(),
            CancellationToken::new(),
            &SLOTS,
        ));
        tokio::time::timeout(Duration::from_secs(2), started.notified())
            .await
            .unwrap();
        token.cancel();
        let result = tokio::time::timeout(Duration::from_secs(2), execution).await;
        let held = SLOTS.available_permits() == 0;
        let queued = execute_with_slots(
            "async function run() { return 7; }".into(),
            echo(),
            Duration::from_millis(50),
            CancellationToken::new(),
            CancellationToken::new(),
            &SLOTS,
        )
        .await;
        let _ = release.send(());
        assert_eq!(result.unwrap().unwrap().unwrap_err(), "Execution cancelled");
        assert!(held);
        assert!(queued
            .unwrap_err()
            .contains("waiting for a JavaScript worker"));
        assert_eq!(
            execute_with_slots(
                "async function run() { return 9; }".into(),
                echo(),
                Duration::from_secs(2),
                CancellationToken::new(),
                CancellationToken::new(),
                &SLOTS,
            )
            .await
            .unwrap(),
            "Result: 9"
        );
    }

    fn echo() -> ToolCallback {
        Arc::new(|name, args| {
            Box::pin(async move {
                match name.as_str() {
                    "echo" => Ok(args),
                    "fail" => Err("permission denied".into()),
                    _ => Err("Unknown tool; use list_functions and get_function_details".into()),
                }
            })
        })
    }

    async fn run(code: &str) -> Result<String, String> {
        execute(
            code.into(),
            echo(),
            Duration::from_millis(300),
            CancellationToken::new(),
            CancellationToken::new(),
        )
        .await
    }

    #[rustfmt::skip]
    async fn assert_once(code: &str) {
        let calls = Arc::new(AtomicUsize::new(0));
        let callback: ToolCallback = Arc::new({ let calls = calls.clone(); move |_, _| { let calls = calls.clone(); Box::pin(async move { calls.fetch_add(1, Ordering::SeqCst); Ok(json!(true)) }) } });
        let result = execute(code.into(), callback, Duration::from_secs(2), CancellationToken::new(), CancellationToken::new()).await.unwrap_or_else(|e| panic!("{code}: {e}"));
        assert_eq!(calls.load(Ordering::SeqCst), 1, "{code}: {result}");
        assert_eq!(result, "Result: true", "{code}");
    }

    #[tokio::test]
    #[rustfmt::skip]
    async fn entrypoint_runs_explicit_run_once_across_shapes() {
        for code in [
            "async function run() { return await tools.call('once', {}); }\nrun();",
            "async function run(n = 0) { await Promise.resolve(); if (n < 2) return await run(n + 1); return await tools.call('once', {}); }\nrun();",
            "async function run(n = 0) { await Promise.resolve(); if (n < 1) return await globalThis.run(1); return await tools.call('once', {}); }\nrun();",
            "async function run(n = 0) { await Promise.resolve(); if (n < 1) return await globalThis[\"run\"](1); return await tools.call('once', {}); }\nrun();",
            "function helper2(n) { return run(n + 1); }\nfunction helper1(n) { return helper2(n); }\nasync function run(n = 0) { await Promise.resolve(); if (n < 2) return await helper1(n); return await tools.call('once', {}); }\nrun();",
            "async function run(n = 0, self = run) { await Promise.resolve(); if (n < 1) return await self(1); return await tools.call('once', {}); }\nrun();",
            "let { run, x = run() } = { run: async () => tools.call('once', {}) };",
            "let run;\n({ run, x = run() } = { run: async () => tools.call('once', {}) });",
            "for (var { run } = { run: async () => tools.call('once', {}) }; true; ) { run(); break; }",
            "for (var { run } of [{ run: async () => tools.call('once', {}) }]) { run(); }",
            "for (var { run } of [{ run: async () => tools.call('once', {}) }]) { const r = /}/; run(); /* ; */ }",
            "for (var { run } of [{ run: async () => tools.call('once', {}) }]) run()\nfunction unused() {}",
            "globalThis.run = async () => tools.call('once', {});",
            "async function run() { return await tools.call('once', {}); }\n(async () => { await Promise.resolve(); await run(); })();",
            "async function run() { return await tools.call('once', {}); }\nfunction unused() { run(); }",
            "let calls = 0;\nfunction f(run) { return run(); }\nasync function run() { return await tools.call('once', {}); }\nf(async () => { calls++; });",
            "let run = async () => tools.call('once', {});\nrun();\nrun = null;",
            "let run = async () => 'old';\n(async () => { await Promise.resolve(); run = async () => tools.call('once', {}); await run(); })();",
            "function helper() { return run(); }\nPromise.resolve().then(helper);\nasync function run() { return await tools.call('once', {}); }",
            "function helper() { return run(); }\nPromise.resolve().then(globalThis.helper);\nasync function run() { return await tools.call('once', {}); }",
            "function helper() { return run(); }\nPromise.resolve().then(globalThis[\"helper\"]);\nasync function run() { return await tools.call('once', {}); }",
        ] { assert_once(code).await; }
    }

    #[tokio::test]
    #[rustfmt::skip]
    async fn entrypoint_preserves_semantics_and_documented_limits() {
        for (code, expected) in [
            ("const run = async () => 42;", "Result: 42"), ("let run = async () => 43;", "Result: 43"), ("globalThis.run = async () => 44;", "Result: 44"),
            ("async function run(n = 0) { await Promise.resolve(); if (n < 2) return await run(n + 1); return n; }", "Result: 2"),
            ("async function run() { return helper() === run; }\nfunction helper() { return run; }", "Result: true"),
            ("async function run() { run = null; return run; }", "Result: null"),
            ("async function run() { run += 1; return 1; }", "Result: 1"),
            ("let calls = 0;\nlet run = async () => { calls++; };\nrun();\nrun = async () => { calls++; return calls; };", "Result: 2"), ("let calls = 0;\nlet run = async () => { calls++; };\nrun();\nrun();\nrun = async () => calls;", "Result: 2"),
            ("let run;\nconst rhs = { run: async () => 1 };\nconst x = ({ run } = rhs);\nrun = async () => x === rhs;", "Result: true"),
            ("let calls = 0;\nlet run = async () => { calls++; };\nconst old = run;\nrun = async () => { calls++; return calls; };\nold();", "Result: 2"),
            ("const run = true ? async (n = 0) => { await Promise.resolve(); if (n < 2) return await run(n + 1); return n; } : null;\nrun();", "Result: 2"),
            ("let n = 0;\nasync function run() { return ++n; }\nrun();\nrun();", "Result: 2"),
            ("let n = 0;\nasync function run() {\n  if (n++ === 0) throw new Error('first');\n  return 42;\n}\nrun().catch(() => {});\nrun();", "Result: 42"),
            ("async function run(n = 0) { if (n < 2) return (await run(n + 1)) + 1; return 0; }\nrun();", "Result: 2"),
            ("async function run() {\n  const local = () => { throw new Error('boom'); };\n  const run = local;\n  try { run(); } catch (e) { return e.message; }\n}", "Result: \"boom\""),
        ] { assert_eq!(run(code).await.unwrap(), expected, "{code}"); }
        let calls = Arc::new(AtomicUsize::new(0));
        let callback: ToolCallback = Arc::new({ let calls = calls.clone(); move |_, _| { let calls = calls.clone(); Box::pin(async move { calls.fetch_add(1, Ordering::SeqCst); Ok(json!(true)) }) } });
        let result = execute("let run = async () => tools.call('once', {});\nconst x = run;\nx();".into(), callback, Duration::from_secs(2), CancellationToken::new(), CancellationToken::new()).await.unwrap();
        assert_eq!(calls.load(Ordering::SeqCst), 2);
        assert_eq!(result, "Result: true");
        let error = run("async function run() {\n  run = null;\n  return helper();\n}\nfunction helper() { return run(); }").await.unwrap_err();
        assert!(error.contains("callable function") || error.contains("not a function"), "{error}");
        let error = run("let run = 5;\nfunction f(run) { run(); }\nf(async () => 42);").await.unwrap_err();
        assert!(error.contains("run is not a function"), "{error}");
    }

    #[tokio::test]
    #[rustfmt::skip]
    async fn pending_unrelated_work_does_not_delay_run_or_outlive_its_call() {
        for code in ["function helper() { return run(); }\n(async () => { await tools.call('slow', {}); })();\nasync function run() { return await tools.call('once', {}); }", "const unused = () => run();\n(async () => { await tools.call('slow', {}); })();\nasync function run() { return await tools.call('once', {}); }", "(async () => { await Promise.resolve(); await run(); })();\n(async () => { await tools.call('slow', {}); })();\nasync function run() { return await tools.call('once', {}); }"] {
            let slow_done = Arc::new(AtomicBool::new(false));
            let callback: ToolCallback = Arc::new({ let slow_done = slow_done.clone(); move |name, _| { let slow_done = slow_done.clone(); Box::pin(async move { match name.as_str() { "slow" => { tokio::time::sleep(Duration::from_millis(1500)).await; slow_done.store(true, Ordering::SeqCst); Ok(json!(true)) } "once" => Ok(json!(!slow_done.load(Ordering::SeqCst))), _ => Err("unexpected tool".into()) } }) } });
            let result = execute(code.into(), callback, Duration::from_secs(4), CancellationToken::new(), CancellationToken::new()).await.unwrap();
            assert_eq!(result, "Result: true", "{code}");
        }
    }

    #[tokio::test]
    #[rustfmt::skip]
    async fn dead_and_executed_call_sites_preserve_microtask_order() {
        for code in [
            "let x = 0;\nPromise.resolve().then(() => { x = 1; });\nasync function run() { return x; }\nfunction unused() { run(); }",
            "let x = 0;\nPromise.resolve().then(() => { x = 1; });\nconst unused = () => run();\nasync function run() { return x; }",
            "let x = 0;\nPromise.resolve().then(() => { x = 1; });\nasync function run() { return x; }\nfunction helper() { run(); } // helper",
            "let x = 0;\nPromise.resolve().then(() => { x = 1; });\nlet run = async () => 1;\nrun();\nrun = async () => x;",
        ] { assert_eq!(run(code).await.unwrap(), "Result: 0", "{code}"); }
    }

    #[tokio::test]
    #[rustfmt::skip]
    async fn awaited_tool_then_explicit_run_executes_once() {
        let calls = Arc::new(AtomicUsize::new(0));
        let c = calls.clone();
        let callback: ToolCallback = Arc::new(move |name, _| { let c = c.clone(); Box::pin(async move { match name.as_str() { "slow" => { tokio::time::sleep(Duration::from_millis(20)).await; Ok(json!(true)) } "once" => { c.fetch_add(1, Ordering::SeqCst); Ok(json!(true)) } _ => Err("unexpected tool".into()) } }) });
        let code = "async function run() { return await tools.call('once', {}); }\n(async () => { await tools.call('slow', {}); await run(); })();";
        let result = execute(code.into(), callback, Duration::from_secs(2), CancellationToken::new(), CancellationToken::new()).await.unwrap();
        assert_eq!((calls.load(Ordering::SeqCst), result.as_str()), (1, "Result: true"));
    }

    #[tokio::test]
    #[rustfmt::skip]
    async fn deferred_and_entrypoint_edge_cases_preserve_results() {
        assert_eq!(run("async function run(n = 0) { await Promise.resolve(); if (n < 2) return (await run(n + 1)) + 1; return 0; }\nrun();").await.unwrap(), "Result: 2");
        let error = run("let run;\nglobalThis.run = async () => 42;").await.unwrap_err();
        assert!(error.contains("run is not a function"), "{error}");
        assert_once("async function helper(x = run()) {}\n(async () => { await Promise.resolve(); helper(); })();\nasync function run() { return await tools.call('once', {}); }").await;
        let code = "let n = 0;\nasync function run() { if (n++ === 0) throw new Error('first'); return 42; }\n(async () => { try { await run(); } catch {} await run(); })();";
        assert_eq!(run(code).await.unwrap(), "Result: 42");
        assert_eq!(run("let x = 0;\nPromise.resolve().then(() => { x = 1; });\nfunction helper() { run(); }\nglobalThis.helper = helper;\nasync function run() { return x; }").await.unwrap(), "Result: 0");
    }

    #[tokio::test]
    #[rustfmt::skip]
    async fn tag_avoids_user_defined_generated_helper_names() {
        let mut code = String::new();
        for suffix in "Call Global SetEntry EntryCalled Finish TopRun Active Pending".split(' ') { code.push_str(&format!("function __goose0{suffix}() {{ return 'hijack'; }}\n")); }
        code.push_str("async function run() { return await tools.call('once', {}); }\nrun();");
        assert_once(&code).await;
    }

    #[test]
    #[rustfmt::skip]
    fn instrumented_tag_and_output_size_are_bounded() {
        let name = format!("__goose{}", "_".repeat(2000));
        let code = format!("async function run() {{ return {name}; }}\n{name} = 1;\nrun();");
        let (tag, instrumented, _) = instrument_call_sites(&code).unwrap();
        assert!(tag.len() <= 16, "{tag}");
        assert!(instrumented.len() < code.len() + 256, "{} -> {}", code.len(), instrumented.len());
    }

    #[test]
    #[rustfmt::skip]
    fn instrumentation_is_linear_for_large_scripts() {
        let mut code = String::from("async function run() { return 1; }\n");
        for i in 0..3000 { code.push_str(&format!("function f{i}() {{ return run(); }}\n")); }
        let start = std::time::Instant::now();
        let (_, instrumented, has_deferred_calls) = instrument_call_sites(&code).unwrap();
        assert!(!has_deferred_calls); assert!(instrumented.len() > code.len()); assert!(start.elapsed() < Duration::from_secs(5));
        let mut chain = String::from("async function run() { return await tools.call('once', {}); }\n");
        for i in 0..3000 { chain.push_str(&format!("async function f{i}() {{ await f{}(); }}\n", i + 1)); }
        chain.push_str("async function f3000() { await run(); }\nf0();");
        let start = std::time::Instant::now();
        instrument_call_sites(&chain).unwrap();
        assert!(start.elapsed() < Duration::from_secs(5));
    }
    #[tokio::test]
    #[rustfmt::skip]
    async fn candidate_aliases_and_caught_throw_are_preserved() {
        assert_once("helper();\nasync function run() { return await tools.call('once', {}); }\nasync function helper() { await Promise.resolve(); await run(); }").await;
        assert_once("async function caller() { await Promise.resolve(); await f(); }\nconst f = function g() { return run(); };\ncaller();\nasync function run() { return await tools.call('once', {}); }").await;
        assert_eq!(run("let n = 0;\nfunction run() { if (n++ === 0) throw new Error('first'); return Promise.resolve(42); }\ntry { run(); } catch {}").await.unwrap(), "Result: 42");
    }

    #[tokio::test]
    #[rustfmt::skip]
    async fn rejected_scheduled_callback_releases_pending_flag() {
        let callback: ToolCallback = Arc::new(|name, _| Box::pin(async move { match name.as_str() { "slow" => { tokio::time::sleep(Duration::from_secs(2)).await; Ok(json!(true)) } "once" => Ok(json!(true)), _ => Err("unexpected tool".into()) } }));
        let code = "const pending = tools.call('slow', {});\nconst p = Promise.reject(new Error('x'));\np.then(() => run()).catch(() => {});\nasync function run() { return await tools.call('once', {}); }";
        let result = execute(code.into(), callback, Duration::from_secs(1), CancellationToken::new(), CancellationToken::new()).await.unwrap();
        assert_eq!(result, "Result: true");
    }

    #[tokio::test]
    #[rustfmt::skip]
    async fn pending_started_tool_survives_drain_before_finish() {
        let slow_done = Arc::new(AtomicBool::new(false));
        let callback: ToolCallback = Arc::new({ let slow_done = slow_done.clone(); move |name, _| { let slow_done = slow_done.clone(); Box::pin(async move { match name.as_str() { "slow" => { tokio::time::sleep(Duration::from_millis(100)).await; slow_done.store(true, Ordering::SeqCst); Ok(json!(true)) } "once" => Ok(json!(true)), _ => Err("unexpected tool".into()) } }) } });
        let result = execute("const pendingTool = tools.call('slow', {});\nPromise.resolve().then(() => { if (false) run(); });\nasync function run() { return await tools.call('once', {}); }".into(), callback, Duration::from_secs(2), CancellationToken::new(), CancellationToken::new()).await.unwrap();
        assert_eq!(result, "Result: true");
        assert!(slow_done.load(Ordering::SeqCst));
    }

    #[tokio::test]
    #[rustfmt::skip]
    async fn oversized_code_is_rejected_before_instrumentation() {
        let code = format!("async function run() {{ return 1; }}\n//{}", "x".repeat(CODE_LIMIT));
        let error = execute(code, echo(), Duration::from_secs(1), CancellationToken::new(), CancellationToken::new()).await.unwrap_err();
        assert!(error.contains("too long"), "{error}");
    }

    #[tokio::test]
    async fn sequential_parallel_and_caught_errors() {
        let result = run(r#"async function run() {
            const a = await tools.call("echo", {value: 1});
            const both = await Promise.all([tools.call("echo", {value: a.value + 1}), tools.call("echo", {value: 3})]);
            try { await tools.call("fail", {}); } catch (e) { console.log(e.message); }
            console.info("done", both);
            return both;
        }"#).await.unwrap();
        assert!(
            result.contains("Tool fail failed: permission denied"),
            "{result}"
        );
        assert!(
            result.contains(r#"Result: [{"value":2},{"value":3}]"#),
            "{result}"
        );
    }

    #[tokio::test]
    async fn calls_are_actually_parallel() {
        let started = Arc::new(AtomicUsize::new(0));
        let callback: ToolCallback = Arc::new(move |_, _| {
            let started = started.clone();
            Box::pin(async move {
                started.fetch_add(1, Ordering::SeqCst);
                while started.load(Ordering::SeqCst) < 2 {
                    tokio::task::yield_now().await;
                }
                Ok(json!(true))
            })
        });
        let result = execute("async function run() { return await Promise.all([tools.call('one', {}), tools.call('two', {})]); }".into(), callback, Duration::from_secs(2), CancellationToken::new(), CancellationToken::new()).await.unwrap();
        assert!(result.contains("[true,true]"));
    }

    #[tokio::test]
    async fn mistakes_are_actionable() {
        for (code, expected) in [
            ("async function run() { const = 1; }", "syntax error"),
            (
                "async function run() { throw new Error('failure'); }",
                "failure",
            ),
            ("async function run() { return 1n; }", "bigint"),
            (
                "async function run() { const x = {}; x.x = x; return x; }",
                "cyclic",
            ),
            (
                "async function run() { await tools.call('echo', 1); }",
                "JSON object",
            ),
            (
                "async function run() { await tools.call('missing', {}); }",
                "list_functions",
            ),
        ] {
            let error = run(code).await.unwrap_err();
            assert!(error.contains(expected), "{error}");
        }
    }

    #[tokio::test]
    async fn runaway_scripts_stop_and_next_context_is_fresh() {
        for code in [
            "async function run() { while (true) {} }",
            "async function run() { function recurse() { recurse(); } recurse(); }",
            "async function run() { await new Promise(() => {}); }",
            "async function run() { await Promise.resolve(); while (true) {} }",
            "async function run() { await Promise.resolve().then(() => { while (true) {} }); }",
            "async function run() { while (true) { await Promise.resolve(); } }",
            "async function run() { while (true) { for (let i=0; i<90000; i++) {} } }",
        ] {
            assert!(run(code).await.is_err(), "{code}");
            assert_eq!(
                run("async function run() { return 42; }").await.unwrap(),
                "Result: 42"
            );
        }
        run("async function run() { globalThis.secret = 42; }")
            .await
            .unwrap();
        assert_eq!(
            run("async function run() { return typeof secret; }")
                .await
                .unwrap(),
            "Result: \"undefined\""
        );
    }

    #[tokio::test]
    async fn cancellation_releases_callbacks_and_other_sessions_run() {
        let token = CancellationToken::new();
        let dispatch = token.child_token();
        let observed = Arc::new(AtomicBool::new(false));
        let callback: ToolCallback = Arc::new({
            let dispatch = dispatch.clone();
            let observed = observed.clone();
            move |_, _| {
                let dispatch = dispatch.clone();
                let observed = observed.clone();
                Box::pin(async move {
                    dispatch.cancelled().await;
                    observed.store(true, Ordering::SeqCst);
                    Ok(Value::Null)
                })
            }
        });
        let execution = execute(
            "async function run() { await tools.call('wait', {}); await new Promise(() => {}); }"
                .into(),
            callback,
            Duration::from_secs(2),
            token.clone(),
            dispatch,
        );
        let cancel = async {
            tokio::time::sleep(Duration::from_millis(30)).await;
            token.cancel();
        };
        let (result, _, normal) =
            tokio::join!(execution, cancel, run("async function run() { return 7; }"));
        assert_eq!(result.unwrap_err(), "Execution cancelled");
        assert!(observed.load(Ordering::SeqCst));
        assert_eq!(normal.unwrap(), "Result: 7");
        assert_eq!(
            run("async function run() { return 8; }").await.unwrap(),
            "Result: 8"
        );
    }

    #[tokio::test]
    async fn host_capabilities_are_absent() {
        let output = run("async function run() { return [typeof fetch, typeof process, typeof Deno, typeof require, typeof setTimeout]; }").await.unwrap();
        assert_eq!(
            output,
            "Result: [\"undefined\",\"undefined\",\"undefined\",\"undefined\",\"undefined\"]"
        );
        assert!(
            run("async function run() { return await import('file:///etc/passwd'); }")
                .await
                .is_err()
        );
    }

    #[tokio::test]
    async fn output_limit_includes_serialized_results_and_console_output() {
        for body in [
            "return 'xxxxxxxxxxxxxxxx'.repeat(62500);",
            "console.log('xxxxxxxxxxxxxxxx'.repeat(62500));",
            "console.log('xxxxxxxxxxxxxxxx'.repeat(37500)); return 'yyyyyyyyyyyyyyyy'.repeat(37500);",
            "return ['xxxxxxxxxxxxxxxx'.repeat(37500), 'yyyyyyyyyyyyyyyy'.repeat(37500)];",
            "return '\\u0000\\u0000\\u0000\\u0000'.repeat(50000);",
            "return '\\u20ac\\u20ac\\u20ac\\u20ac\\u20ac'.repeat(70000);",
        ] {
            let error = execute(
                format!("async function run() {{ {body} }}"),
                echo(),
                Duration::from_secs(5),
                CancellationToken::new(),
                CancellationToken::new(),
            )
            .await
            .unwrap_err();
            assert!(error.contains(OUTPUT_LIMIT_ERROR), "{body}: {error}");
        }
        let length = OUTPUT_LIMIT - "ok\nResult: \"\"".len();
        let result = execute(
            format!(
                "async function run() {{ console.log('ok'); return 'xxxxxxxxxxxxxxxx'.repeat({}) + 'x'.repeat({}); }}",
                length / 16,
                length % 16,
            ),
            echo(),
            Duration::from_secs(5),
            CancellationToken::new(),
            CancellationToken::new(),
        )
        .await
        .unwrap();
        assert_eq!(result.len(), OUTPUT_LIMIT);
        assert!(result.starts_with("ok\nResult: \""));
        assert_eq!(
            run("async function run() { return 42; }").await.unwrap(),
            "Result: 42"
        );
    }

    #[tokio::test]
    async fn rejected_values_and_callback_errors_are_bounded() {
        for body in [
            "throw new Error('xxxxxxxxxxxxxxxx'.repeat(62500));",
            "throw 'xxxxxxxxxxxxxxxx'.repeat(62500);",
            "await Promise.reject(new Error('\u{20ac}\u{20ac}\u{20ac}\u{20ac}\u{20ac}'.repeat(70000)));",
        ] {
            let error = execute(
                format!("async function run() {{ {body} }}"),
                echo(),
                Duration::from_secs(5),
                CancellationToken::new(),
                CancellationToken::new(),
            ).await.unwrap_err();
            assert!(error.len() <= OUTPUT_LIMIT);
            assert!(error.ends_with(ERROR_TRUNCATED));
        }
        let callback: ToolCallback =
            Arc::new(|_, _| Box::pin(async { Err("server error ".repeat(100_000)) }));
        let error = execute(
            "async function run() { await tools.call('example__fail', {}); }".into(),
            callback,
            Duration::from_secs(5),
            CancellationToken::new(),
            CancellationToken::new(),
        )
        .await
        .unwrap_err();
        assert!(error.len() <= OUTPUT_LIMIT);
        assert!(error.contains("example__fail"));
        assert!(error.ends_with(ERROR_TRUNCATED));
        assert_eq!(
            run("async function run() { return 7; }").await.unwrap(),
            "Result: 7"
        );
    }

    #[tokio::test]
    async fn synchronous_worker_work_does_not_block_cancellation_or_timeout() {
        for cancel in [true, false] {
            let started = Arc::new(tokio::sync::Notify::new());
            let (release, blocked) = std::sync::mpsc::channel();
            let blocked = Arc::new(std::sync::Mutex::new(blocked));
            let callback: ToolCallback = Arc::new({
                let started = started.clone();
                move |_, _| {
                    started.notify_one();
                    // Simulate synchronous native work that cannot poll cancellation.
                    let _ = blocked.lock().unwrap().recv_timeout(Duration::from_secs(5));
                    Box::pin(async { Ok(Value::Null) })
                }
            });
            let token = CancellationToken::new();
            let dispatch = CancellationToken::new();
            let execution = execute(
                "async function run() { return await tools.call('block', {}); }".into(),
                callback,
                if cancel {
                    Duration::from_secs(10)
                } else {
                    Duration::from_millis(100)
                },
                token.clone(),
                dispatch.clone(),
            );
            let control = async {
                started.notified().await;
                if cancel {
                    token.cancel();
                }
            };
            let (result, _) = tokio::join!(
                tokio::time::timeout(Duration::from_secs(2), execution),
                control,
            );
            let _ = release.send(());
            let error = result
                .expect("cancellation must not wait for synchronous work")
                .unwrap_err();
            assert!(
                error.contains(if cancel { "cancelled" } else { "timed out" }),
                "{error}"
            );
            assert!(dispatch.is_cancelled());
            assert_eq!(
                run("async function run() { return 7; }").await.unwrap(),
                "Result: 7"
            );
        }
    }
    #[tokio::test]
    async fn cancellation_in_promise_continuations_drains_in_flight_calls() {
        for continuation in [
            "await Promise.resolve(); while (true) { for (let i=0; i<90000; i++) {} }",
            "await Promise.resolve().then(() => { while (true) { for (let i=0; i<90000; i++) {} } });",
            "while (true) { await Promise.resolve(); }",
        ] {
            let token = CancellationToken::new();
            let dispatch = token.child_token();
            let started = Arc::new(tokio::sync::Notify::new());
            let observed = Arc::new(AtomicBool::new(false));
            let callback: ToolCallback = Arc::new({
                let dispatch = dispatch.clone();
                let started = started.clone();
                let observed = observed.clone();
                move |_, _| {
                    let dispatch = dispatch.clone();
                    let started = started.clone();
                    let observed = observed.clone();
                    Box::pin(async move {
                        started.notify_one();
                        dispatch.cancelled().await;
                        observed.store(true, Ordering::SeqCst);
                        Ok(Value::Null)
                    })
                }
            });
            let code = format!("async function run() {{ const waiting = tools.call('wait', {{}}); {continuation} }}");
            let execution = execute(code, callback, Duration::from_secs(2), token.clone(), dispatch);
            let cancel = async { started.notified().await; token.cancel(); };
            let (result, _) = tokio::join!(execution, cancel);
            assert_eq!(result.unwrap_err(), "Execution cancelled");
            assert!(observed.load(Ordering::SeqCst));
            assert_eq!(run("async function run() { return 9; }").await.unwrap(), "Result: 9");
        }
    }

    #[tokio::test]
    async fn timeout_drops_uncooperative_callbacks() {
        struct Released(Arc<AtomicBool>);
        impl Drop for Released {
            fn drop(&mut self) {
                self.0.store(true, Ordering::SeqCst);
            }
        }
        let released = Arc::new(AtomicBool::new(false));
        let callback: ToolCallback = Arc::new({
            let released = released.clone();
            move |_, _| {
                let guard = Released(released.clone());
                Box::pin(async move {
                    let _guard = guard;
                    std::future::pending().await
                })
            }
        });
        let result = execute(
            "async function run() { await tools.call('wait', {}); }".into(),
            callback,
            Duration::from_millis(30),
            CancellationToken::new(),
            CancellationToken::new(),
        )
        .await;
        assert!(result.unwrap_err().contains("timed out"));
        assert!(released.load(Ordering::SeqCst));
        assert_eq!(
            run("async function run() { return 10; }").await.unwrap(),
            "Result: 10"
        );
    }
    #[tokio::test]
    async fn errors_include_source_locations_and_stacks() {
        let syntax = run("async function run() {\n const = 1;\n }")
            .await
            .unwrap_err();
        assert!(
            syntax.contains("line 2") && syntax.contains("col"),
            "{syntax}"
        );
        assert!(
            syntax.contains("Goose calls run() automatically"),
            "{syntax}"
        );
        let runtime = run(
            "async function run() { function broken() { throw new Error('boom'); } broken(); }",
        )
        .await
        .unwrap_err();
        assert!(
            runtime.contains("broken") && runtime.contains("code_mode.js"),
            "{runtime}"
        );
        assert!(run("async function run() { return () => 1; }")
            .await
            .unwrap_err()
            .contains("Functions are not JSON"));
    }
    #[tokio::test]
    async fn failed_execution_cancels_and_drains_sibling_callbacks() {
        let dispatch = CancellationToken::new();
        let observed = Arc::new(AtomicBool::new(false));
        let callback: ToolCallback = Arc::new({
            let dispatch = dispatch.clone();
            let observed = observed.clone();
            move |name, _| {
                let dispatch = dispatch.clone();
                let observed = observed.clone();
                Box::pin(async move {
                    if name == "fail" {
                        return Err("denied".into());
                    }
                    dispatch.cancelled().await;
                    observed.store(true, Ordering::SeqCst);
                    Ok(Value::Null)
                })
            }
        });
        let result = execute("async function run() { return await Promise.all([tools.call('fail', {}), tools.call('wait', {})]); }".into(), callback, Duration::from_secs(2), CancellationToken::new(), dispatch).await;
        assert!(result.unwrap_err().contains("Tool fail failed: denied"));
        assert!(observed.load(Ordering::SeqCst));
        assert_eq!(
            run("async function run() { return 11; }").await.unwrap(),
            "Result: 11"
        );
    }

    #[tokio::test]
    #[rustfmt::skip]
    async fn candidate_slow_work_after_run_does_not_block_result() {
        let callback: ToolCallback = Arc::new(|name, _| Box::pin(async move { if name == "slow" { tokio::time::sleep(Duration::from_secs(3)).await; } Ok(json!(true)) }));
        assert_eq!(execute("async function run() { return await tools.call('once', {}); }\n(async () => { await run(); await tools.call('slow', {}); })();".into(), callback, Duration::from_millis(1500), CancellationToken::new(), CancellationToken::new()).await.unwrap(), "Result: true");
    }

    #[tokio::test]
    #[rustfmt::skip]
    async fn scheduled_helper_without_run_preserves_auto_run_order() {
        assert_eq!(run("let x = 0;\nPromise.resolve().then(helper);\nasync function run() { return x; }\nfunction helper() { if (false) run(); x = 1; }").await.unwrap(), "Result: 0");
    }

    #[tokio::test]
    #[rustfmt::skip]
    async fn pre_finish_job_error_still_cancels_and_drains_pending_calls() {
        let dispatch = CancellationToken::new(); let observed = Arc::new(AtomicBool::new(false));
        let callback: ToolCallback = Arc::new({ let dispatch = dispatch.clone(); let observed = observed.clone(); move |name, _| { let dispatch = dispatch.clone(); let observed = observed.clone(); Box::pin(async move { if name == "fail" { return Err("denied".into()); } else if name == "wait" { dispatch.cancelled().await; observed.store(true, Ordering::SeqCst); } Ok(Value::Null) }) } });
        let code = "async function run() { return await tools.call('fail', {}); }\n(async () => { await run(); })();\n(async () => { await tools.call('wait', {}); })();";
        let error = execute(code.into(), callback, Duration::from_secs(2), CancellationToken::new(), dispatch).await.unwrap_err();
        assert!(error.contains("denied"), "{error}"); assert!(observed.load(Ordering::SeqCst));
    }
}
