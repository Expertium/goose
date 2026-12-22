use boa_engine::{
    ast::{
        declaration::{Binding, Declaration, VarDeclaration, Variable},
        expression::{
            access::{PropertyAccess, PropertyAccessField, SimplePropertyAccess},
            literal::PropertyDefinition,
            operator::{
                assign::{Assign, AssignOp, AssignTarget},
                update::{Update, UpdateTarget},
            },
            Call, Expression, Identifier,
        },
        function::*,
        operations::{bound_names, lexically_scoped_declarations, var_scoped_declarations},
        pattern::{ArrayPatternElement, ObjectPatternElement, Pattern},
        property::PropertyName,
        scope::Scope,
        statement::{
            iteration::{
                ForInLoop, ForLoop, ForLoopInitializer, ForOfLoop, IterableLoopInitializer,
            },
            Catch, Statement,
        },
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
    collections::{HashSet, VecDeque},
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

const RUN_WRAPPER: &str = "\nfunction run() {\n\"use strict\";\n\
 return globalThis.__gooseInvokeRun(__gooseRunEntryImpl, this, arguments);\n}\n";

fn internal_prefix(code: &str) -> String {
    let mut prefix = "__goose".to_string();
    while code.contains(&prefix) {
        prefix.push('_');
    }
    prefix
}

#[derive(Clone, Copy)]
struct InitializerSite {
    anchor: Span,
    end: Span,
    function_like: bool,
}

#[derive(Clone, Copy)]
struct FunctionAliasSite {
    body: Span,
    directive_end: Option<Position>,
}

struct DestructuredSite {
    end: Span,
    declarator_end: Span,
    hits: Vec<(Span, bool)>,
    defaults: Vec<(Span, bool)>,
    keyword: &'static str,
    mode: u8,
}

struct DestructuredAssignment {
    span: Span,
    hits: Vec<(Span, bool)>,
    defaults: Vec<(Span, bool)>,
}

#[rustfmt::skip]
#[allow(clippy::too_many_arguments)]
fn record_function(name: Identifier, parameters: &FormalParameterList, body: &FunctionBody, run_sym: Sym, global_syms: &[Sym], names: &mut Vec<Span>, internal_names: &mut Vec<Sym>, parameter_rewrites: &mut Vec<(Span, bool)>, aliases: &mut Vec<FunctionAliasSite>, pending_aliases: &mut Vec<(Sym, FunctionAliasSite, Vec<Sym>)>) {
    if name.sym() == run_sym {
        names.push(name.span()); collect_reference_syms(parameters, internal_names); collect_reference_syms(body, internal_names);
        if !parameters_bind_run(parameters, run_sym) { for parameter in parameters.as_ref() { if let Some(init) = parameter.init() { parameter_rewrites.extend(collect_run_references(init, run_sym, global_syms)); } } }
        if function_binds_run(parameters, body, run_sym, global_syms) { if !parameters_bind_run(parameters, run_sym) && !declares_run(body.statement_list(), run_sym, true) { parameter_rewrites.extend(collect_read_references(body, run_sym, global_syms)); } }
        else { aliases.push(FunctionAliasSite { body: body.span(), directive_end: directive_prologue_end(body) }); }
    } else if !function_binds_run(parameters, body, run_sym, global_syms) {
        let mut refs = Vec::new(); collect_reference_syms(parameters, &mut refs); collect_reference_syms(body, &mut refs);
        pending_aliases.push((name.sym(), FunctionAliasSite { body: body.span(), directive_end: directive_prologue_end(body) }, refs));
    }
}

#[rustfmt::skip]
fn directive_prologue_end(body: &FunctionBody) -> Option<Position> {
    let mut end = None;
    for item in body.statements().iter() {
        let StatementListItem::Statement(statement) = item else { break; };
        let Statement::Expression(expression) = statement.as_ref() else { break; };
        if matches!(expression, Expression::Literal(literal) if literal.as_string().is_some()) { end = Some(expression.span().end()); } else { break; }
    }
    end
}

#[rustfmt::skip]
fn is_function_like_expression(expression: &Expression) -> bool {
    matches!(expression.flatten(), Expression::FunctionExpression(_) | Expression::ArrowFunction(_) | Expression::AsyncArrowFunction(_) | Expression::GeneratorExpression(_) | Expression::AsyncFunctionExpression(_) | Expression::AsyncGeneratorExpression(_))
}

#[rustfmt::skip]
fn variable_end(variable: &Variable) -> Span {
    let binding = match variable.binding() { Binding::Identifier(identifier) => identifier.span(), Binding::Pattern(pattern) => pattern.span() };
    variable.init().map_or(binding, |init| init.span())
}

#[rustfmt::skip]
fn run_variable_init(variable: &Variable, run_sym: Sym) -> Option<InitializerSite> {
    let Binding::Identifier(identifier) = variable.binding() else { return None; };
    if identifier.sym() != run_sym { return None; }
    variable.init().map(|init| InitializerSite { anchor: identifier.span(), end: init.span(), function_like: is_function_like_expression(init) })
}

#[rustfmt::skip]
fn collect_pattern_hits(pattern: &Pattern, run_sym: Sym, hits: &mut Vec<(Span, bool)>) {
    match pattern {
        Pattern::Object(object) => for element in object.bindings() {
            match element {
                ObjectPatternElement::SingleName { name, ident, .. } => if ident.sym() == run_sym { hits.push((ident.span(), matches!(name, PropertyName::Literal(key) if key.span() == ident.span()))); },
                ObjectPatternElement::RestProperty { ident } => if ident.sym() == run_sym { hits.push((ident.span(), false)); },
                ObjectPatternElement::Pattern { pattern, .. } => collect_pattern_hits(pattern, run_sym, hits),
                _ => {}
            }
        },
        Pattern::Array(array) => for element in array.bindings() {
            match element {
                ArrayPatternElement::SingleName { ident, .. } | ArrayPatternElement::SingleNameRest { ident } => if ident.sym() == run_sym { hits.push((ident.span(), false)); },
                ArrayPatternElement::Pattern { pattern, .. } => collect_pattern_hits(pattern, run_sym, hits),
                _ => {}
            }
        },
    }
}

#[rustfmt::skip]
fn collect_pattern_default_refs(pattern: &Pattern, run_sym: Sym, global_syms: &[Sym], out: &mut Vec<(Span, bool)>) {
    match pattern {
        Pattern::Object(object) => for element in object.bindings() {
            match element {
                ObjectPatternElement::SingleName { default_init: Some(init), .. } => out.extend(collect_run_references(init, run_sym, global_syms)),
                ObjectPatternElement::Pattern { pattern, default_init, .. } => {
                    if let Some(init) = default_init { out.extend(collect_run_references(init, run_sym, global_syms)); }
                    collect_pattern_default_refs(pattern, run_sym, global_syms, out);
                }
                _ => {}
            }
        },
        Pattern::Array(array) => for element in array.bindings() {
            match element {
                ArrayPatternElement::SingleName { default_init: Some(init), .. } => out.extend(collect_run_references(init, run_sym, global_syms)),
                ArrayPatternElement::Pattern { pattern, default_init } => {
                    if let Some(init) = default_init { out.extend(collect_run_references(init, run_sym, global_syms)); }
                    collect_pattern_default_refs(pattern, run_sym, global_syms, out);
                }
                _ => {}
            }
        },
    }
}

#[rustfmt::skip]
fn collect_binding_hits(binding: &Binding, run_sym: Sym, hits: &mut Vec<(Span, bool)>) { if let Binding::Pattern(pattern) = binding { collect_pattern_hits(pattern, run_sym, hits); } }

#[rustfmt::skip]
fn parameters_bind_run(p: &FormalParameterList, sym: Sym) -> bool { p.as_ref().iter().any(|p| bound_names(p).contains(&sym)) }

#[rustfmt::skip]
fn function_binds_run(parameters: &FormalParameterList, body: &FunctionBody, run_sym: Sym, global_syms: &[Sym]) -> bool {
    parameters_bind_run(parameters, run_sym) || declares_run(body.statement_list(), run_sym, true) || function_writes_run(body, run_sym, global_syms)
}

struct ReferenceCollector {
    symbols: Vec<Sym>,
}
impl<'ast> Visitor<'ast> for ReferenceCollector {
    type BreakTy = ();
    fn visit_identifier(&mut self, identifier: &'ast Identifier) -> ControlFlow<()> {
        self.symbols.push(identifier.sym());
        identifier.visit_with(self)
    }
}
#[rustfmt::skip]
fn collect_reference_syms<T: VisitWith>(node: &T, out: &mut Vec<Sym>) { let mut collector = ReferenceCollector { symbols: Vec::new() }; let _ = node.visit_with(&mut collector); out.extend(collector.symbols); }

#[rustfmt::skip]
fn collect_run_references(node: &Expression, run_sym: Sym, global_syms: &[Sym]) -> Vec<(Span, bool)> {
    let mut finder = RunAssignmentFinder::new(run_sym, global_syms);
    finder.collect_references = true;
    let _ = node.visit_with(&mut finder);
    if finder.writes_run { Vec::new() } else { finder.references }
}

#[rustfmt::skip]
fn collect_read_references(node: &FunctionBody, run_sym: Sym, global_syms: &[Sym]) -> Vec<(Span, bool)> { let mut finder = RunAssignmentFinder::new(run_sym, global_syms); finder.collect_references = true; finder.calls_only = true; let _ = node.visit_with(&mut finder); finder.references }

#[rustfmt::skip]
fn function_writes_run(body: &FunctionBody, run_sym: Sym, global_syms: &[Sym]) -> bool {
    let mut finder = RunAssignmentFinder::new(run_sym, global_syms);
    let _ = body.visit_with(&mut finder); finder.writes_run
}

#[rustfmt::skip]
fn iterable_loop_writes_run(init: &IterableLoopInitializer, run_sym: Sym) -> bool {
    match init {
        IterableLoopInitializer::Identifier(identifier) => identifier.sym() == run_sym,
        IterableLoopInitializer::Pattern(pattern) => { let mut hits = Vec::new(); collect_pattern_hits(pattern, run_sym, &mut hits); !hits.is_empty() }
        _ => false,
    }
}

#[rustfmt::skip]
fn iterable_loop_binds_run(init: &IterableLoopInitializer, run_sym: Sym) -> bool {
    matches!(init, IterableLoopInitializer::Let(binding) | IterableLoopInitializer::Const(binding) if bound_names(binding).contains(&run_sym))
}

#[rustfmt::skip]
fn for_loop_binds_run(init: &ForLoopInitializer, run_sym: Sym) -> bool {
    let ForLoopInitializer::Lexical(lexical) = init else { return false; };
    lexical.declaration().variable_list().as_ref().iter().any(|variable| bound_names(variable.binding()).contains(&run_sym))
}

#[rustfmt::skip]
fn declares_run(list: &boa_engine::ast::StatementList, run_sym: Sym, include_var: bool) -> bool {
    let lexical = lexically_scoped_declarations(list).iter().any(|declaration| declaration.bound_names().contains(&run_sym));
    lexical || (include_var && var_scoped_declarations(list).iter().any(|declaration| declaration.bound_names().contains(&run_sym)))
}

fn skip_js_trivia(code: &str, mut index: usize, end: usize) -> Option<usize> {
    loop {
        let rest = code.get(index..end)?;
        let trimmed = rest.trim_start();
        index += rest.len() - trimmed.len();
        let rest = code.get(index..end)?;
        if rest.starts_with("//") {
            let body = rest.get(2..)?;
            let skipped = body
                .char_indices()
                .find(|(_, character)| matches!(character, '\n' | '\r' | '\u{2028}' | '\u{2029}'))
                .map_or(body.len(), |(offset, _)| offset);
            index += 2 + skipped;
            continue;
        }
        if rest.starts_with("/*") {
            let body = rest.get(2..)?;
            let close = body.find("*/")?;
            index += 2 + close + 2;
            continue;
        }
        return Some(index);
    }
}

#[rustfmt::skip]
fn for_of_body_end(code: &str, start: usize) -> Option<usize> {
    let bytes = code.as_bytes(); let block = bytes.get(start) == Some(&b'{'); let (mut index, mut depth) = (start, 0usize);
    let is_regex = |index: usize| { let mut j = index; while j > 0 && bytes[j - 1].is_ascii_whitespace() { j -= 1; } j == 0 || !matches!(bytes[j - 1], b')' | b']' | b'}' | b'0'..=b'9' | b'A'..=b'Z' | b'a'..=b'z' | b'_' | b'"' | b'\'' | b'`') };
    while index < bytes.len() {
        match bytes[index] {
            b'"' | b'\'' | b'`' => { let quote = bytes[index]; index += 1; while index < bytes.len() && bytes[index] != quote { if bytes[index] == b'\\' { index += 1; } index += 1; } }
            b'/' if bytes.get(index + 1) == Some(&b'/') => { while index < bytes.len() && bytes[index] != b'\n' { index += 1; } continue; }
            b'/' if bytes.get(index + 1) == Some(&b'*') => { index += 2; while index + 1 < bytes.len() && !(bytes[index] == b'*' && bytes[index + 1] == b'/') { index += 1; } index += 1; }
            b'/' if is_regex(index) => { index += 1; let mut class = false; while index < bytes.len() { match bytes[index] { b'\\' => index += 1, b'[' => class = true, b']' => class = false, b'/' if !class => break, b'\n' => break, _ => {} } index += 1; } }
            b'{' if block => depth += 1,
            b'}' if block => { depth = depth.checked_sub(1)?; if depth == 0 { return Some(index + 1); } }
            b'(' | b'[' | b'{' if !block => depth += 1,
            b')' | b']' | b'}' if !block => { if depth == 0 { return Some(index); } depth -= 1; }
            b';' if !block && depth == 0 => return Some(index + 1),
            _ => {}
        }
        index += 1;
    }
    if block { None } else { Some(bytes.len()) }
}

struct RunAssignmentFinder {
    run_sym: Sym,
    global_syms: Vec<Sym>,
    spans: Vec<InitializerSite>,
    var_initializers: Vec<InitializerSite>,
    destructured: Vec<DestructuredSite>,
    global_references: Vec<Span>,
    for_of_sites: Vec<(Span, Span)>,
    referenced_syms: Vec<Sym>,
    shadowed: Vec<bool>,
    pending_params: Vec<bool>,
    writes_run: bool,
    collect_references: bool,
    calls_only: bool,
    references: Vec<(Span, bool)>,
    initializer_references: Vec<(Span, bool)>,
    destructured_assignments: Vec<DestructuredAssignment>,
    in_for_init: bool,
    function_depth: usize,
    in_assign_target: bool,
}

#[rustfmt::skip]
impl RunAssignmentFinder {
    fn new(run_sym: Sym, global_syms: &[Sym]) -> Self {
        Self { run_sym, global_syms: global_syms.to_vec(), spans: Vec::new(), var_initializers: Vec::new(), destructured: Vec::new(), global_references: Vec::new(), for_of_sites: Vec::new(), referenced_syms: Vec::new(), shadowed: vec![false], pending_params: Vec::new(), writes_run: false, collect_references: false, calls_only: false, references: Vec::new(), initializer_references: Vec::new(), destructured_assignments: Vec::new(), in_for_init: false, function_depth: 0, in_assign_target: false }
    }
    fn is_shadowed(&self) -> bool { self.shadowed.last().copied().unwrap_or(false) }
    fn scoped<T: VisitWith>(&mut self, node: &T, shadow: bool) -> ControlFlow<()> { self.shadowed.push(shadow); let flow = node.visit_with(self); self.shadowed.pop(); flow }
    fn assignment_anchor(&self, target: &AssignTarget) -> Option<Span> {
        match target {
            AssignTarget::Identifier(identifier) if identifier.sym() == self.run_sym => Some(identifier.span()),
            AssignTarget::Access(PropertyAccess::Simple(access)) => {
                let Expression::Identifier(object) = access.target() else { return None; };
                if !self.global_syms.contains(&object.sym()) { return None; }
                match access.field() {
                    PropertyAccessField::Const(field) if field.sym() == self.run_sym => Some(field.span()),
                    PropertyAccessField::Expr(field) => match field.flatten() { Expression::Literal(literal) => (literal.as_string() == Some(self.run_sym)).then(|| field.span()), _ => None },
                    _ => None,
                }
            }
            _ => None,
        }
    }
    fn is_global_run_access(&self, access: &SimplePropertyAccess) -> bool {
        let Expression::Identifier(object) = access.target() else { return false; };
        if !self.global_syms.contains(&object.sym()) { return false; }
        match access.field() {
            PropertyAccessField::Const(field) => field.sym() == self.run_sym,
            PropertyAccessField::Expr(field) => matches!(field.flatten(), Expression::Literal(literal) if literal.as_string() == Some(self.run_sym)),
        }
    }
}

#[rustfmt::skip]
macro_rules! visit_arrow_parts {
    ($name:ident, $ty:ty) => {
        fn $name(&mut self, function: &'ast $ty) -> ControlFlow<()> { self.visit_formal_parameter_list(function.parameters())?; self.visit_function_body(function.body()) }
    };
}

#[rustfmt::skip]
macro_rules! visit_named_parts {
    ($name:ident, $ty:ty) => {
        fn $name(&mut self, function: &'ast $ty) -> ControlFlow<()> {
            let shadow = self.is_shadowed() || function.name().is_some_and(|name| name.sym() == self.run_sym);
            self.shadowed.push(shadow);
            let flow = (|| { self.visit_formal_parameter_list(function.parameters())?; self.visit_function_body(function.body()) })();
            self.shadowed.pop(); flow
        }
    };
}

#[rustfmt::skip]
impl<'ast> Visitor<'ast> for RunAssignmentFinder {
    type BreakTy = ();
    visit_arrow_parts!(visit_arrow_function, ArrowFunction);
    visit_arrow_parts!(visit_async_arrow_function, AsyncArrowFunction);
    visit_named_parts!(visit_function_expression, FunctionExpression);
    visit_named_parts!(visit_generator_expression, GeneratorExpression);
    visit_named_parts!(visit_async_function_expression, AsyncFunctionExpression);
    visit_named_parts!(visit_async_generator_expression, AsyncGeneratorExpression);

    fn visit_identifier(&mut self, identifier: &'ast Identifier) -> ControlFlow<()> {
        if self.collect_references && !self.calls_only && identifier.sym() == self.run_sym && !self.is_shadowed() && !self.in_assign_target { self.references.push((identifier.span(), false)); }
        identifier.visit_with(self)
    }
    fn visit_call(&mut self, call: &'ast Call) -> ControlFlow<()> {
        if self.collect_references && self.calls_only { if let Expression::Identifier(identifier) = call.function().flatten() { if identifier.sym() == self.run_sym && !self.is_shadowed() && !self.in_assign_target { self.references.push((identifier.span(), false)); } } }
        if self.function_depth > 0 { if let Expression::PropertyAccess(PropertyAccess::Simple(access)) = call.function().flatten() { if !self.in_assign_target && self.is_global_run_access(access) { self.global_references.push(access.span()); } } }
        call.visit_with(self)
    }
    fn visit_property_definition(&mut self, definition: &'ast PropertyDefinition) -> ControlFlow<()> {
        let PropertyDefinition::IdentifierReference(identifier) = definition else { return definition.visit_with(self); };
        if self.collect_references && !self.calls_only && identifier.sym() == self.run_sym && !self.is_shadowed() { self.references.push((identifier.span(), true)); }
        ControlFlow::Continue(())
    }
    // Root script statements are visited directly, so top-level lexical run does not shadow the root.
    fn visit_statement_list(&mut self, list: &'ast boa_engine::ast::StatementList) -> ControlFlow<()> { self.scoped(list, self.is_shadowed() || declares_run(list, self.run_sym, false)) }
    fn visit_formal_parameter_list(&mut self, list: &'ast FormalParameterList) -> ControlFlow<()> {
        let shadow = self.is_shadowed() || parameters_bind_run(list, self.run_sym);
        self.pending_params.push(shadow);
        self.scoped(list, shadow)
    }
    fn visit_function_body(&mut self, body: &'ast FunctionBody) -> ControlFlow<()> {
        let param_shadow = self.pending_params.pop().unwrap_or(false);
        let shadow = param_shadow || declares_run(body.statement_list(), self.run_sym, true);
        self.function_depth += 1;
        let flow = self.scoped(body, shadow);
        self.function_depth -= 1;
        flow
    }
    fn visit_catch(&mut self, catch: &'ast Catch) -> ControlFlow<()> {
        let shadow = self.is_shadowed() || catch.parameter().is_some_and(|binding| bound_names(binding).contains(&self.run_sym));
        self.scoped(catch, shadow)
    }
    fn visit_var_declaration(&mut self, declaration: &'ast VarDeclaration) -> ControlFlow<()> {
        if !self.is_shadowed() {
            let (mut hits, mut defaults, mut end, mut declarator_end) = (Vec::new(), Vec::new(), None, None);
            for variable in declaration.0.as_ref() {
                let before = hits.len();
                collect_binding_hits(variable.binding(), self.run_sym, &mut hits);
                if hits.len() > before {
                    if let Binding::Pattern(pattern) = variable.binding() { collect_pattern_default_refs(pattern, self.run_sym, &self.global_syms, &mut defaults); }
                    declarator_end = Some(variable_end(variable));
                }
                end = Some(variable_end(variable));
                let site = run_variable_init(variable, self.run_sym);
                if let Some(init) = variable.init() {
                    collect_reference_syms(init, &mut self.referenced_syms);
                    if site.is_some_and(|site| site.function_like) { self.initializer_references.extend(collect_run_references(init, self.run_sym, &self.global_syms)); }
                }
                self.var_initializers.extend(site);
            }
            if !hits.is_empty() {
                self.destructured.push(DestructuredSite { end: end.unwrap(), declarator_end: declarator_end.unwrap(), hits, defaults, keyword: "var", mode: self.in_for_init as u8 });
            }
        }
        declaration.visit_with(self)
    }
    fn visit_for_loop_initializer(&mut self, init: &'ast ForLoopInitializer) -> ControlFlow<()> {
        let previous = self.in_for_init; self.in_for_init = true; let flow = init.visit_with(self); self.in_for_init = previous; flow
    }
    fn visit_for_loop(&mut self, loop_: &'ast ForLoop) -> ControlFlow<()> { self.scoped(loop_, self.is_shadowed() || loop_.init().is_some_and(|init| for_loop_binds_run(init, self.run_sym))) }
    fn visit_for_in_loop(&mut self, loop_: &'ast ForInLoop) -> ControlFlow<()> {
        let shadow = self.is_shadowed() || iterable_loop_binds_run(loop_.initializer(), self.run_sym);
        if !shadow && iterable_loop_writes_run(loop_.initializer(), self.run_sym) { self.writes_run = true; }
        self.scoped(loop_, shadow)
    }
    fn visit_for_of_loop(&mut self, loop_: &'ast ForOfLoop) -> ControlFlow<()> {
        let shadow = self.is_shadowed() || iterable_loop_binds_run(loop_.initializer(), self.run_sym);
        if !shadow {
            match loop_.initializer() {
                IterableLoopInitializer::Var(variable) => match variable.binding() {
                    Binding::Identifier(identifier) => {
                        if identifier.sym() == self.run_sym { self.for_of_sites.push((identifier.span(), loop_.iterable().span())); }
                    }
                    Binding::Pattern(pattern) => {
                        let mut hits = Vec::new();
                        collect_pattern_hits(pattern, self.run_sym, &mut hits);
                        if !hits.is_empty() {
                            let mut defaults = Vec::new();
                            collect_pattern_default_refs(pattern, self.run_sym, &self.global_syms, &mut defaults);
                            self.writes_run = true;
                            self.destructured.push(DestructuredSite { end: loop_.iterable().span(), declarator_end: pattern.span(), hits, defaults, keyword: "var", mode: 2 });
                        }
                    }
                },
                IterableLoopInitializer::Identifier(identifier) if identifier.sym() == self.run_sym => {
                    self.writes_run = true;
                    self.for_of_sites.push((identifier.span(), loop_.iterable().span()));
                }
                other if iterable_loop_writes_run(other, self.run_sym) => self.writes_run = true,
                _ => {}
            }
        }
        self.scoped(loop_, shadow)
    }
    fn visit_assign(&mut self, assign: &'ast Assign) -> ControlFlow<()> {
        let supported = matches!(assign.op(), AssignOp::Assign | AssignOp::BoolAnd | AssignOp::BoolOr | AssignOp::Coalesce);
        if !self.is_shadowed() {
            if let Some(anchor) = self.assignment_anchor(assign.lhs()) {
                self.writes_run = true;
                if supported {
                    let function_like = is_function_like_expression(assign.rhs());
                    if function_like { self.initializer_references.extend(collect_run_references(assign.rhs(), self.run_sym, &self.global_syms)); }
                    self.spans.push(InitializerSite { anchor, end: assign.rhs().span(), function_like });
                    collect_reference_syms(assign.rhs(), &mut self.referenced_syms);
                }
            } else if supported {
                if let AssignTarget::Pattern(pattern) = assign.lhs() {
                    let mut hits = Vec::new();
                    collect_pattern_hits(pattern, self.run_sym, &mut hits);
                    if !hits.is_empty() {
                        let mut defaults = Vec::new();
                        collect_pattern_default_refs(pattern, self.run_sym, &self.global_syms, &mut defaults);
                        self.writes_run = true;
                        self.destructured_assignments.push(DestructuredAssignment { span: assign.span(), hits, defaults });
                    }
                }
            }
        }
        let previous = self.in_assign_target; self.in_assign_target = true; let flow = assign.lhs().visit_with(self); self.in_assign_target = previous; flow?; assign.rhs().visit_with(self)
    }
    fn visit_update(&mut self, update: &'ast Update) -> ControlFlow<()> {
        if !self.is_shadowed() { if let UpdateTarget::Identifier(identifier) = update.target() { self.writes_run |= identifier.sym() == self.run_sym; } }
        let previous = self.in_assign_target; self.in_assign_target = true; let flow = update.visit_with(self); self.in_assign_target = previous; flow
    }
}

fn instrument_entry_calls(code: &str) -> Result<String, String> {
    let mut interner = Interner::default();
    let script = Parser::new(Source::from_bytes(code))
        .parse_script(&Scope::default(), &mut interner)
        .map_err(|e| format!("JavaScript syntax error: {e}. {RUN_ENTRYPOINT_HELP}"))?;
    let Some(run_sym) = interner.get("run") else {
        return Ok(code.to_string());
    };
    let tag = internal_prefix(code);
    let entry_name = format!("{tag}RunEntryImpl");
    let wrap_run = format!("globalThis.{tag}WrapRun");
    let internal = format!("globalThis.{tag}RunInternal");
    let global_syms: Vec<Sym> = ["globalThis", "window", "self"]
        .into_iter()
        .filter_map(|name| interner.get(name))
        .collect();
    let mut names = Vec::new();
    let mut internal_names = Vec::new();
    let mut function_aliases = Vec::new();
    let mut pending_aliases = Vec::new();
    let mut initializers = Vec::new();
    let mut pending_initializers = Vec::new();
    let mut destructured = Vec::new();
    let mut parameter_rewrites = Vec::new();
    let mut reference_rewrites = Vec::new();
    #[rustfmt::skip]
    macro_rules! record {
        ($function:expr) => { record_function($function.name(), $function.parameters(), $function.body(), run_sym, &global_syms, &mut names, &mut internal_names, &mut parameter_rewrites, &mut function_aliases, &mut pending_aliases); };
    }
    for item in script.statements().iter() {
        let (variables, keyword) = match item {
            StatementListItem::Declaration(declaration) => match declaration.as_ref() {
                Declaration::FunctionDeclaration(function) => {
                    record!(function);
                    continue;
                }
                Declaration::AsyncFunctionDeclaration(function) => {
                    record!(function);
                    continue;
                }
                Declaration::Lexical(lexical) => (
                    lexical.variable_list().as_ref(),
                    if lexical.is_const() { "const" } else { "let" },
                ),
                _ => continue,
            },
            StatementListItem::Statement(statement) => match statement.as_ref() {
                Statement::Var(var) => (var.0.as_ref(), "var"),
                _ => continue,
            },
        };
        let mut declaration_end = None;
        let mut declarator_end = None;
        let mut declaration_hits = Vec::new();
        let mut declaration_defaults = Vec::new();
        for variable in variables {
            declaration_end = Some(variable_end(variable));
            if let Binding::Identifier(identifier) = variable.binding() {
                if let Some(init) = variable.init() {
                    if identifier.sym() == run_sym {
                        collect_reference_syms(init, &mut internal_names);
                        if let Some(site) = run_variable_init(variable, run_sym) {
                            if site.function_like {
                                reference_rewrites.extend(collect_run_references(
                                    init,
                                    run_sym,
                                    &global_syms,
                                ));
                            }
                            initializers.push(site);
                        }
                    } else if is_function_like_expression(init)
                        || matches!(
                            init.flatten(),
                            Expression::ObjectLiteral(_) | Expression::ClassExpression(_)
                        )
                    {
                        let mut refs = Vec::new();
                        collect_reference_syms(init, &mut refs);
                        pending_initializers.push((
                            identifier.sym(),
                            collect_run_references(init, run_sym, &global_syms),
                            refs,
                        ));
                    }
                }
            } else {
                let before = declaration_hits.len();
                collect_binding_hits(variable.binding(), run_sym, &mut declaration_hits);
                if declaration_hits.len() > before {
                    if let Binding::Pattern(pattern) = variable.binding() {
                        collect_pattern_default_refs(
                            pattern,
                            run_sym,
                            &global_syms,
                            &mut declaration_defaults,
                        );
                    }
                    declarator_end = Some(variable_end(variable));
                }
            }
        }
        if keyword != "var" && !declaration_hits.is_empty() {
            if let Some(declaration_end) = declaration_end {
                destructured.push(DestructuredSite {
                    end: declaration_end,
                    declarator_end: declarator_end.unwrap(),
                    hits: declaration_hits,
                    defaults: declaration_defaults,
                    keyword,
                    mode: 0,
                });
            }
        }
    }
    let mut finder = RunAssignmentFinder::new(run_sym, &global_syms);
    let _ = script.statements().visit_with(&mut finder);
    internal_names.extend(finder.referenced_syms);
    let mut changed = true;
    while changed {
        changed = false;
        for (sym, site, refs) in std::mem::take(&mut pending_aliases) {
            if internal_names.contains(&sym) {
                function_aliases.push(site);
                internal_names.extend(refs);
                changed = true;
            } else {
                pending_aliases.push((sym, site, refs));
            }
        }
        for (sym, references, refs) in std::mem::take(&mut pending_initializers) {
            if internal_names.contains(&sym) {
                reference_rewrites.extend(references);
                internal_names.extend(refs);
                changed = true;
            } else {
                pending_initializers.push((sym, references, refs));
            }
        }
    }
    reference_rewrites.extend(finder.initializer_references);
    reference_rewrites.extend(
        finder
            .global_references
            .into_iter()
            .map(|span| (span, false)),
    );
    reference_rewrites.sort_unstable_by_key(|(span, _)| (span.start(), span.end()));
    reference_rewrites.dedup_by_key(|(span, _)| (span.start(), span.end()));
    initializers.extend(finder.spans);
    initializers.extend(finder.var_initializers);
    destructured.extend(finder.destructured);
    let destructured_assignments = finder.destructured_assignments;
    let for_of_sites = finder.for_of_sites;
    if names.is_empty()
        && initializers.is_empty()
        && destructured.is_empty()
        && destructured_assignments.is_empty()
        && for_of_sites.is_empty()
    {
        return Ok(code.to_string());
    }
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
    let offset = |position: Position| -> Option<usize> {
        let (line_start, line_end) = *line_ranges.get(position.line_number() as usize - 1)?;
        let line = code.get(line_start..line_end)?;
        let byte_in_line = line
            .char_indices()
            .nth(position.column_number() as usize - 1)
            .map_or(line.len(), |(index, _)| index);
        Some(line_start + byte_in_line)
    };
    let span_bounds = |site: InitializerSite| -> Option<(usize, usize)> {
        let anchor_end = offset(site.anchor.end())?;
        let end = offset(site.end.end())?;
        let operator = skip_js_trivia(code, anchor_end, end)?;
        let equals = code.get(operator..end)?.find('=')?;
        let start = skip_js_trivia(code, operator + equals + 1, end)?;
        Some((start, end))
    };
    let function_alias_offset = |site: FunctionAliasSite| -> Option<usize> {
        match site.directive_end {
            Some(position) => offset(position),
            None => {
                let body_start = offset(site.body.start())?;
                Some(code.get(body_start..)?.find('{')? + body_start + 1)
            }
        }
    };
    let mut edits = Vec::new();
    if !names.is_empty() {
        edits.push((code.len(), code.len(), RUN_WRAPPER.replace("__goose", &tag)));
    }
    for span in names {
        let start = offset(span.start()).ok_or("Invalid function name start")?;
        let end = offset(span.end()).ok_or("Invalid function name end")?;
        edits.push((start, end, entry_name.clone()));
    }
    for (spans, kind) in [
        (parameter_rewrites, "parameter default"),
        (reference_rewrites, "initializer reference"),
    ] {
        for (span, shorthand) in spans {
            let start = offset(span.start()).ok_or_else(|| format!("Invalid {kind} start"))?;
            let mut end = offset(span.end()).ok_or_else(|| format!("Invalid {kind} end"))?;
            if code
                .get(start..end)
                .is_some_and(|slice| slice.contains('['))
            {
                let close = skip_js_trivia(code, end, code.len())
                    .ok_or_else(|| format!("Invalid {kind} end"))?;
                if code.as_bytes().get(close) == Some(&b']') {
                    end = close + 1;
                }
            }
            let text = if shorthand {
                format!("run: {internal}")
            } else {
                internal.clone()
            };
            edits.push((start, end, text));
        }
    }
    for (anchor, end_span) in for_of_sites {
        let anchor_end = offset(anchor.end()).ok_or("Invalid for-of binding end")?;
        let end = offset(end_span.end()).ok_or("Invalid for-of iterable end")?;
        let keyword = skip_js_trivia(code, anchor_end, end).ok_or("Invalid for-of syntax")?;
        if !code.get(keyword..end).unwrap_or_default().starts_with("of") {
            continue;
        }
        let start = skip_js_trivia(code, keyword + 2, end).ok_or("Invalid for-of iterable")?;
        edits.push((start, start, format!("globalThis.{tag}WrapIterable(")));
        edits.push((end, end, ")".to_string()));
    }
    for site in function_aliases {
        let insert = function_alias_offset(site).ok_or("Invalid function body start")?;
        edits.push((insert, insert, format!(";const run = {internal};")));
    }
    for site in initializers {
        let (start, end) = span_bounds(site).ok_or("Invalid initializer span")?;
        edits.push((start, start, format!("{wrap_run}(")));
        edits.push((end, end, ")".to_string()));
    }
    for (index, site) in destructured.into_iter().enumerate() {
        let alias = format!("{tag}RunDestructured{index}");
        for (span, shorthand) in site.hits {
            let start = offset(span.start()).ok_or("Invalid destructured binding start")?;
            let end = offset(span.end()).ok_or("Invalid destructured binding end")?;
            edits.push((
                start,
                end,
                if shorthand {
                    format!("run: {alias}")
                } else {
                    alias.clone()
                },
            ));
        }
        let wrapped = format!("{wrap_run}({alias})");
        for (span, shorthand) in site.defaults {
            let start = offset(span.start()).ok_or("Invalid destructured default start")?;
            let end = offset(span.end()).ok_or("Invalid destructured default end")?;
            let text = if shorthand {
                format!("run: {wrapped}")
            } else {
                wrapped.clone()
            };
            edits.push((start, end, text));
        }
        if site.mode == 2 {
            let iter_end = offset(site.end.end()).ok_or("Invalid for-of iterable end")?;
            let close =
                skip_js_trivia(code, iter_end, code.len()).ok_or("Invalid for-of header")?;
            if code.as_bytes().get(close) != Some(&b')') {
                return Err("Invalid for-of header".into());
            }
            let start =
                skip_js_trivia(code, close + 1, code.len()).ok_or("Invalid for-of body start")?;
            let end = for_of_body_end(code, start).ok_or("Invalid for-of body end")?;
            edits.push((start, start, format!("{{var run = {wrapped};")));
            edits.push((end, end, "}".to_string()));
        } else if site.mode == 1 {
            let insert = offset(site.end.end()).ok_or("Invalid for-init declaration end")?;
            edits.push((insert, insert, format!(", run = {wrapped}")));
        } else {
            let declarator_end =
                offset(site.declarator_end.end()).ok_or("Invalid destructured declarator end")?;
            let limit = offset(site.end.end()).ok_or("Invalid destructured declaration end")?;
            let comma = skip_js_trivia(code, declarator_end, limit)
                .filter(|&i| i < limit && code.as_bytes().get(i) == Some(&b','));
            if let Some(comma) = comma {
                edits.push((
                    comma,
                    comma + 1,
                    format!(
                        ";{} run = {wrap_run}({alias}); {}",
                        site.keyword, site.keyword
                    ),
                ));
            } else {
                let mut insert = limit;
                for character in code.get(insert..).unwrap_or_default().chars() {
                    match character {
                        ' ' | '\t' => insert += character.len_utf8(),
                        ';' => {
                            insert += 1;
                            break;
                        }
                        _ => break,
                    }
                }
                edits.push((
                    insert,
                    insert,
                    format!(";{} run = {wrap_run}({alias});", site.keyword),
                ));
            }
        }
    }
    for (index, site) in destructured_assignments.into_iter().enumerate() {
        let slot = format!("globalThis.{tag}RunSlot{index}");
        for (span, shorthand) in site.hits {
            let start = offset(span.start()).ok_or("Invalid destructured assignment start")?;
            let end = offset(span.end()).ok_or("Invalid destructured assignment end")?;
            let text = if shorthand {
                format!("run: {slot}")
            } else {
                slot.clone()
            };
            edits.push((start, end, text));
        }
        let wrapped = format!("{wrap_run}({slot})");
        for (span, shorthand) in site.defaults {
            let start =
                offset(span.start()).ok_or("Invalid destructured assignment default start")?;
            let end = offset(span.end()).ok_or("Invalid destructured assignment default end")?;
            let text = if shorthand {
                format!("run: {wrapped}")
            } else {
                wrapped.clone()
            };
            edits.push((start, end, text));
        }
        let start = offset(site.span.start()).ok_or("Invalid destructured assignment start")?;
        let end = offset(site.span.end()).ok_or("Invalid destructured assignment end")?;
        edits.push((
            start,
            start,
            format!("(({tag}V) => (run = {wrap_run}({slot}), {tag}V))(("),
        ));
        edits.push((end, end, "))".to_string()));
    }
    edits.sort_by_key(|edit| std::cmp::Reverse(edit.0));
    let mut output = code.to_string();
    for (start, end, text) in edits {
        output.replace_range(start..end, &text);
    }
    Ok(output)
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

    let instrumented = instrument_entry_calls(code)?;
    let tag = internal_prefix(code);
    let setup = r#"globalThis.__gooseEntryCalled = false; globalThis.__gooseEntryActive = 0; globalThis.__gooseEntrySettled = true; globalThis.__gooseEntryPromise = undefined; globalThis.__gooseRunRaw = undefined;
globalThis.__gooseInvokeRun = function (impl, thisArg, args) {
  globalThis.__gooseRunRaw = impl;
  if (globalThis.__gooseEntryActive > 0) return impl.apply(thisArg, args);
  if (globalThis.__gooseEntryCalled) return globalThis.__gooseEntryPromise;
  globalThis.__gooseEntryCalled = true; globalThis.__gooseEntrySettled = false; globalThis.__gooseEntryActive++;
  try {
    const result = impl.apply(thisArg, args), promise = Promise.resolve(result);
    globalThis.__gooseEntryPromise = promise;
    if (result === null || (typeof result !== "object" && typeof result !== "function") || typeof result.then !== "function") globalThis.__gooseEntrySettled = true;
    else promise.then(() => { globalThis.__gooseEntrySettled = true; }, () => { globalThis.__gooseEntrySettled = true; });
    return result;
  } catch (error) { globalThis.__gooseEntryPromise = Promise.reject(error); globalThis.__gooseEntrySettled = true; throw error; } finally { globalThis.__gooseEntryActive--; }
};
globalThis.__gooseRunInternal = function () {
  "use strict";
  const impl = globalThis.__gooseRunRaw;
  if (impl === undefined) { const wrapper = globalThis.run; if (typeof wrapper === "function" && wrapper !== globalThis.__gooseRunInternal) return wrapper.apply(this, arguments); throw new TypeError("run is not a function"); }
  if (globalThis.__gooseEntryCalled && !globalThis.__gooseEntrySettled) return impl.apply(this, arguments);
  return globalThis.__gooseInvokeRun(impl, this, arguments);
};
globalThis.__gooseWrapRun = function (impl) {
  if (typeof impl !== "function") { globalThis.__gooseRunRaw = undefined; globalThis.__gooseEntryCalled = false; globalThis.__gooseEntryPromise = undefined; globalThis.__gooseEntrySettled = true; return impl; }
  if (globalThis.__gooseRunRaw !== impl) { globalThis.__gooseEntryCalled = false; globalThis.__gooseEntryPromise = undefined; globalThis.__gooseEntrySettled = true; }
  globalThis.__gooseRunRaw = impl;
  return function () { "use strict"; return globalThis.__gooseInvokeRun(impl, this, arguments); };
};
globalThis.__gooseWrapIterable = function* (iterable) { for (const value of iterable) yield typeof value === "function" ? globalThis.__gooseWrapRun(value) : value; };"#
    .replace("__goose", &tag);
    Script::parse(Source::from_bytes(&setup), None, &mut context)
        .map_err(|e| e.to_string())?
        .evaluate(&mut context)
        .map_err(|e| e.to_string())?;
    let fallback = ";globalThis.__gooseEntryCalled ? globalThis.__gooseEntryPromise : Promise.resolve((typeof run === \"function\" ? run() : globalThis.run()));"
        .replace("__goose", &tag);
    let source = format!("{instrumented}\n{fallback}");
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

    #[rustfmt::skip]
    async fn assert_once(code: &str) {
        let calls = Arc::new(AtomicUsize::new(0));
        let counter = calls.clone();
        let callback: ToolCallback = Arc::new(move |_, _| { counter.fetch_add(1, Ordering::SeqCst); Box::pin(async { Ok(json!(true)) }) });
        let result = execute(code.to_string(), callback, Duration::from_secs(2), CancellationToken::new(), CancellationToken::new())
            .await.unwrap_or_else(|error| panic!("{code}: {error}"));
        assert_eq!(calls.load(Ordering::SeqCst), 1, "{code}");
        assert_eq!(result, "Result: true", "{code}");
    }
    #[tokio::test]
    #[rustfmt::skip]
    async fn entry_wrapping_runs_once_and_preserves_semantics() {
        let prefix = "async function run() { return await tools.call('once', {}); }\n";
        for body in ["run();\nrun();", "function helper() { return run(); }\nrun();\nhelper();", "Promise.resolve().then(() => run());"] { assert_once(&format!("{prefix}{body}")).await; }
        for code in [
            "let run;\nif (true) { run = async () => { return await tools.call('once', {}); }; run(); }",
            "const { run } = { run: async () => tools.call('once', {}) }, x = run();",
            "let { run } = { run: async () => tools.call('once', {}) }, x = run();",
            "var { run } = { run: async () => tools.call('once', {}) }, x = run();",
            "async function run() { return await tools.call('once', {}); }\nif (true) { var { run } = { run: async () => tools.call('once', {}) }; }\nrun();",
            "for (var run of [async () => tools.call('once', {})]) { run(); }",
            "globalThis[\"run\"] = async () => tools.call('once', {});\nglobalThis[\"run\"]();",
            "function f(run, x = (run = async () => 1)) { return run(); }\nf(() => {});\nasync function run() { return await tools.call('once', {}); }",
            "const __gooseRunEntryImpl = 1;\nglobalThis.__gooseWrapRun = () => {};\nasync function run() { return await tools.call('once', {}); }\nrun();",
            "const x = 1;\rasync function run() { return await tools.call('once', {}); }",
            "const x = 1;\u{2028}async function run() { return await tools.call('once', {}); }",
            "let run;\nfor (run of [async () => tools.call('once', {})]) { run(); }",
            "let run;\n({ run } = { run: async () => tools.call('once', {}) });\nrun();",
            "let run;\nrun = async () => tools.call('once', {});\nrun();",
            "let { run, x = run() } = { run: async () => tools.call('once', {}) };",
            "let run;\n({ run, x = run() } = { run: async () => tools.call('once', {}) });",
            "let { run, x = run } = { run: async () => tools.call('once', {}) };\nx();",
            "for (var { run } = { run: async () => tools.call('once', {}) }; true; ) { run(); break; }",
            "for (var { run } of [{ run: async () => tools.call('once', {}) }]) { run(); }",
        ] { assert_once(code).await; }
        for code in [
            "async function run(n = 0, self = run) {\n  await Promise.resolve();\n  if (n < 2) return await self(n + 1);\n  return n;\n}",
            "async function run(n = 0) {\n  await Promise.resolve();\n  if (n < 2) return await globalThis.run(n + 1);\n  return n;\n}",
            "async function run(n = 0) {\n  await Promise.resolve();\n  if (n < 2) return await globalThis[\"run\"](n + 1);\n  return n;\n}",
            "async function run(n = 0) {\n  function unused() { let run; run = 1; }\n  await Promise.resolve();\n  if (n < 2) return await run(n + 1);\n  return n;\n}",
            "async function helper(n) {\n  await Promise.resolve();\n  if (n < 2) return await run(n + 1);\n  return n;\n}\nasync function run(n = 0) { return await helper(n); }",
            "const helper = async (n) => {\n  await Promise.resolve();\n  if (n < 2) return await run(n + 1);\n  return n;\n};\nasync function run(n = 0) { return await helper(n); }",
            "function makeRun() {\n  return async function f(n = 0) {\n    await Promise.resolve();\n    if (n < 2) return await run(n + 1);\n    return n;\n  };\n}\nconst run = makeRun();",
            "const factory = { makeRun() { return async function f(n = 0) { await Promise.resolve(); if (n < 2) return await run(n + 1); return n; }; } };\nconst run = factory.makeRun();",
            "async function run(n = 0) {\n  await Promise.resolve();\n  if (n < 2) return await run(n + 1);\n  run = null;\n  return n;\n}",
            "async function helper2(n) {\n  await Promise.resolve();\n  if (n < 2) return await run(n + 1);\n  return n;\n}\nasync function helper1(n) { return await helper2(n); }\nasync function run(n = 0) { return await helper1(n); }",
            "let calls = 0;\nlet run = async () => { calls++; };\nrun();\nrun = async () => { calls++; return calls; };",
        ] { assert_eq!(run(code).await.unwrap_or_else(|error| panic!("{code:?}: {error}")), "Result: 2", "{code}"); }
        for code in [
            "async function run() {\n  const f = (run) => run();\n  return f(() => 1);\n}",
            "function* source() { yield async () => 1; throw new Error(\"too many\"); }\nasync function run() { for (const fn of source()) return await fn(); }",
            "async function run() { run++; return 1; }",
            "async function run() { ({ run } = { run: null }); return 1; }",
            "async function run() { for (run of [() => 1]) {} return 1; }",
            "async function run() { for (run in { a: 1 }) {} return 1; }",
            "async function run() { run += 1; return 1; }",
            "const helper = (run) => run();\nasync function run() { return helper(() => 1); }",
            "async function helper() { globalThis.run = () => 1; return run(); }\nasync function run() { return helper(); }",
            "let calls = 0;\nconst xs = [{ run: async () => { calls++; return calls; } }];\nfor (var { run } of xs) run() /* ; */",
            "let calls = 0;\nconst xs = [{ run: async () => { calls++; return calls; } }];\nfor (var { run } of xs) { const r = /}/; run(); }",
        ] { assert_eq!(run(code).await.unwrap(), "Result: 1", "{code}"); }
        let property = "const obj = { run: 42 };\nasync function run(x = obj.run) { return x; }";
        assert_eq!(run(property).await.unwrap(), "Result: 42");
        let shorthand = "async function run(x = typeof { run }.run) { return x; }";
        assert_eq!(run(shorthand).await.unwrap(), "Result: \"function\"");
        for code in [
            "globalThis.read = () => run;\nconst helper = () => { run = null; return globalThis.read() === null; };\nlet run = async () => helper();",
            "globalThis.read = () => run;\nlet run = async () => { run = null; return globalThis.read() === null; };",
            "async function run() { return x() === x; }\nconst x = function run() { return run; };",
            "let run;\nconst rhs = { run: async () => 1 };\nconst x = ({ run } = rhs);\nrun = async () => x === rhs;",
            "async function run() {\n  return helper() === run;\n}\nfunction helper() {\n  return run;\n}",
        ] { assert_eq!(run(code).await.unwrap(), "Result: true", "{code}"); }
        let for_decl = "for (var { run } = { run: async () => 7 }; false; ) {}";
        assert_eq!(run(for_decl).await.unwrap(), "Result: 7");
        assert_eq!(run("async function run() {\n  run = null;\n  return run;\n}").await.unwrap(), "Result: null");
        assert!(run("async function run() {\n  run = null;\n  return helper();\n}\nfunction helper() { return run(); }").await.unwrap_err().contains("run is not a function"));
        for keyword in ["let", "const", "var"] {
            let code = format!("{keyword} {{ run, x = run }} = {{ run: async () => 42 }};");
            assert_eq!(run(&code).await.unwrap(), "Result: 42", "{code}");
        }
        let order = "let order = []; async function run() { order.push(\"run\"); return order; } Promise.resolve().then(() => order.push(\"microtask\"));";
        assert_eq!(run(order).await.unwrap(), "Result: [\"run\",\"microtask\"]");
        assert_eq!(run("\"use strict\";\nasync function run() { return 42; }").await.unwrap(), "Result: 42");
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
}
