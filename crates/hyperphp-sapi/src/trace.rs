//! OpenTelemetry spans of the PHP requests (`otel` feature).
//!
//! The server records the span of a request and gives it to the worker
//! ([`RequestInfo::trace`]) when the trace is sampled. The worker then records, under it:
//!
//! - `queue`: the wait for a worker;
//! - `php`: the request in PHP, with `startup` and `shutdown`, and a span for each call of the
//!   functions of [`TraceConfig`](crate::TraceConfig), nested as they call each other.
//!
//! The functions go through the Zend observer API: PHP asks once per function whether to observe
//! it, so the others cost nothing. The spans go to the tracer provider of the process
//! (`opentelemetry::global`): in a worker process, its own.

use std::{
    cell::RefCell,
    collections::HashSet,
    ptr,
    sync::{
        OnceLock,
        atomic::{AtomicBool, Ordering},
    },
    time::{Duration, SystemTime},
};

use ext_php_rs::{
    ffi::{ext_php_rs_executor_globals, zend_execute_data, zval},
    prelude::*,
    types::{ZendObject, Zval},
    zend::ExecuteData,
};
use opentelemetry::{
    Context, KeyValue,
    global::{self, BoxedTracer},
    trace::{Span, SpanContext, SpanId, SpanKind, Status, TraceContextExt, TraceFlags, TraceId, TraceState, Tracer},
};

use crate::request::{RequestInfo, monotonic_ns};

/// Spans of functions in one request, above which the calls get none: a loop of queries would
/// make a trace no one can read.
const MAX_FUNCTION_SPANS: usize = 1000;

/// The function of Symfony that handles a request: its end gives the route.
const SYMFONY_HANDLE: &str = "symfony\\component\\httpkernel\\httpkernel::handle";

static FUNCTIONS: OnceLock<Functions> = OnceLock::new();

/// The route of every request goes to the server, traced or not.
static ROUTES: AtomicBool = AtomicBool::new(false);

/// The functions to observe, lower case.
struct Functions {
    /// `function` or `class::method`.
    names: HashSet<String>,
    /// `class`, for `Class::*`.
    classes: HashSet<String>,
}

impl Functions {
    /// `name`, lower case, has a span.
    fn traced(&self, name: &str) -> bool {
        self.names.contains(name)
            || name
                .split_once("::")
                .is_some_and(|(class, _)| self.classes.contains(class))
    }
}

/// Records spans for the requests, and for `functions`. Before PHP starts: the observer is
/// registered with the module.
pub(crate) fn configure(functions: &[String]) {
    let mut names = HashSet::new();
    let mut classes = HashSet::new();
    for function in functions {
        let function = function.trim().trim_start_matches('\\').to_ascii_lowercase();
        match function.strip_suffix("::*") {
            Some(class) => classes.insert(class.to_owned()),
            None => names.insert(function),
        };
    }
    let _ = FUNCTIONS.set(Functions { names, classes });
}

/// Gives the route of every request to the server ([`EngineConfig::routes`](crate::EngineConfig::routes)).
/// Before PHP starts, as [`configure`].
pub(crate) fn report_routes() {
    ROUTES.store(true, Ordering::Relaxed);
}

/// The spans are recorded.
pub(crate) fn enabled() -> bool {
    FUNCTIONS.get().is_some()
}

/// PHP runs with the observer: for the spans, or for the routes.
pub(crate) fn observed() -> bool {
    enabled() || ROUTES.load(Ordering::Relaxed)
}

/// The trace of the request running on this thread.
struct RequestTrace {
    tracer: BoxedTracer,
    /// The `php` span.
    php: Context,
    /// The functions running, the last one inside the others.
    calls: Vec<Call>,
    function_spans: usize,
}

struct Call {
    /// The frame of the call: its end must be the same.
    frame: *const zend_execute_data,
    span: Context,
}

thread_local! {
    static TRACE: RefCell<Option<RequestTrace>> = const { RefCell::new(None) };
}

/// Starts the spans of the request about to run on this thread, the `served`-th of its worker,
/// when its trace is recorded. Ends the ones of the previous request, if any.
pub(crate) fn start(info: &RequestInfo, served: u64) {
    finish();
    crate::profile::request_start();
    let Some(parent) = &info.trace else {
        return;
    };
    if !enabled() {
        return;
    }

    let parent = Context::new().with_remote_span_context(SpanContext::new(
        TraceId::from_bytes(parent.trace_id),
        SpanId::from_bytes(parent.span_id),
        TraceFlags::SAMPLED,
        true,
        TraceState::default(),
    ));
    let tracer = global::tracer("hyperphp");
    let now = SystemTime::now();

    if info.queued_at != 0 {
        let waited = Duration::from_nanos(monotonic_ns().saturating_sub(info.queued_at));
        tracer
            .span_builder("queue")
            .with_start_time(now - waited)
            .start_with_context(&tracer, &parent)
            .end_with_timestamp(now);
    }

    let php = tracer
        .span_builder("php")
        .with_start_time(now)
        .with_attributes(worker_attributes(info, served))
        .start_with_context(&tracer, &parent);
    let php = parent.with_span(php);

    TRACE.set(Some(RequestTrace {
        tracer,
        php,
        calls: Vec::new(),
        function_spans: 0,
    }));
}

/// The attributes of the `php` span: its script, and the worker that runs it. The resource of a
/// worker process has its pid; the threads of the server share one, their names tell them apart.
fn worker_attributes(info: &RequestInfo, served: u64) -> Vec<KeyValue> {
    let in_process = crate::engine::in_worker_process();
    let mut attributes = vec![
        KeyValue::new("code.file.path", info.script_filename.to_string_lossy().into_owned()),
        KeyValue::new("hyperphp.worker.mode", if in_process { "process" } else { "threads" }),
        KeyValue::new("hyperphp.worker.requests", i64::try_from(served).unwrap_or(i64::MAX)),
    ];
    if !in_process && let Some(name) = std::thread::current().name() {
        attributes.push(KeyValue::new("thread.name", name.to_owned()));
    }
    attributes.extend(profile_attributes());
    attributes
}

/// The attributes that link a span to the samples of the profiler, as Sentry reads them: on each
/// span, without its inheritance from the root span, which the server records.
fn profile_attributes() -> Vec<KeyValue> {
    let Some(profiler_id) = crate::profile::profiler_id() else {
        return Vec::new();
    };
    vec![
        KeyValue::new("sentry.profiler_id", profiler_id.to_owned()),
        KeyValue::new(
            "thread.id",
            i64::try_from(crate::profile::thread_id()).unwrap_or_default(),
        ),
    ]
}

/// Runs `f` in a span `name` of the request of this thread, if its trace is recorded.
pub(crate) fn phase<R>(name: &'static str, f: impl FnOnce() -> R) -> R {
    if !TRACE.with_borrow(Option::is_some) {
        return f();
    }
    let start = SystemTime::now();
    let result = f();
    let end = SystemTime::now();
    TRACE.with_borrow(|trace| {
        if let Some(trace) = trace {
            trace
                .tracer
                .span_builder(name)
                .with_start_time(start)
                .start_with_context(&trace.tracer, &trace.php)
                .end_with_timestamp(end);
        }
    });
    result
}

/// Runs `f` in the context of the `php` span of the request of this thread, if its trace is
/// recorded: the logs it emits belong to the trace.
pub(crate) fn in_request(f: impl FnOnce()) {
    let Some(context) = with_trace(|trace| trace.php.clone()) else {
        return f();
    };
    let _guard = context.attach();
    f();
}

/// Ends the spans of the request of this thread. The calls still open (a fatal error) end now.
pub(crate) fn finish() {
    crate::profile::request_end();
    let Some(trace) = TRACE.take() else {
        return;
    };
    for call in trace.calls.iter().rev() {
        call.span.span().end();
    }
    trace.php.span().end();
}

/// The observer of the functions of [`configure`].
pub(crate) struct Observer;

impl FcallObserver for Observer {
    fn should_observe(&self, info: &FcallInfo) -> bool {
        let Some(function) = info.function_name else {
            return false;
        };
        let name = match info.class_name {
            Some(class) => format!("{class}::{function}"),
            None => function.to_owned(),
        }
        .to_ascii_lowercase();
        name == SYMFONY_HANDLE || FUNCTIONS.get().is_some_and(|functions| functions.traced(&name))
    }

    fn begin(&self, execute_data: &ExecuteData) {
        if !with_trace(|trace| trace.function_spans < MAX_FUNCTION_SPANS).unwrap_or(false) {
            return;
        }
        let Some(name) = function_name(execute_data) else {
            return;
        };
        let lower = name.to_ascii_lowercase();
        // Observed for its route only.
        if !FUNCTIONS.get().is_some_and(|functions| functions.traced(&lower)) {
            return;
        }
        let mut attributes = vec![KeyValue::new("code.function.name", name.clone())];
        attributes.extend(profile_attributes());
        if let Some(query) = query(&lower, execute_data) {
            attributes.push(KeyValue::new("db.query.text", query));
        }

        with_trace(|trace| {
            trace.function_spans += 1;
            let parent = trace.calls.last().map_or(&trace.php, |call| &call.span);
            let span = trace
                .tracer
                .span_builder(name)
                .with_kind(SpanKind::Internal)
                .with_attributes(attributes)
                .start_with_context(&trace.tracer, parent);
            let span = parent.with_span(span);
            trace.calls.push(Call {
                frame: ptr::from_ref(execute_data),
                span,
            });
        });
    }

    fn end(&self, execute_data: &ExecuteData, _retval: Option<&Zval>) {
        // Symfony's handler, with a span of its own or not: the route.
        if function_name(execute_data).is_some_and(|name| name.eq_ignore_ascii_case(SYMFONY_HANDLE)) {
            set_route(execute_data);
        }

        let Some(call) = with_trace(|trace| {
            let last = trace.calls.last()?;
            ptr::eq(last.frame, execute_data).then(|| trace.calls.pop()).flatten()
        })
        .flatten() else {
            return;
        };
        let span = call.span.span();
        // SAFETY: a request runs on this thread.
        let exception = unsafe { (*ext_php_rs_executor_globals()).exception.as_ref() };
        if let Some(exception) = exception {
            let class = exception.get_class_name().unwrap_or_default();
            span.set_attribute(KeyValue::new("exception.type", class.clone()));
            span.set_status(Status::error(class));
        }
        span.end();
    }
}

/// Runs `f` with the trace of the request of this thread, if it is recorded. `None` as well when
/// the trace is in use: PHP code that runs while the observer reads an object (a lazy object
/// initialized) calls the observer again.
fn with_trace<R>(f: impl FnOnce(&mut RequestTrace) -> R) -> Option<R> {
    TRACE.with(|trace| trace.try_borrow_mut().ok()?.as_mut().map(f))
}

/// Gives the route of the Symfony request of a call of `HttpKernel::handle` to the response, when
/// the request is traced or every route is wanted.
fn set_route(execute_data: &ExecuteData) {
    if !ROUTES.load(Ordering::Relaxed) && with_trace(|_| ()).is_none() {
        return;
    }
    if let Some(route) = symfony_route(execute_data)
        && let Some(context) = crate::sapi::context()
    {
        context.writer.set_route(route);
    }
}

/// `Class::method` or `function`, as PHP names it.
fn function_name(execute_data: &ExecuteData) -> Option<String> {
    // SAFETY: PHP gives the frame of a running call, with its function.
    let function = unsafe { &(*execute_data.func).common };
    // SAFETY: the name of a function and of its class live as long as them.
    let name = unsafe { function.function_name.as_ref() }?;
    let name = String::from_utf8_lossy(name.as_bytes());
    // SAFETY: as above.
    match unsafe { function.scope.as_ref().and_then(|class| class.name.as_ref()) } {
        Some(class) => Some(format!("{}::{name}", String::from_utf8_lossy(class.as_bytes()))),
        None => Some(name.into_owned()),
    }
}

/// The SQL a database function runs, from its arguments.
fn query(name: &str, execute_data: &ExecuteData) -> Option<String> {
    let text = |zval: &Zval| {
        let zval = zval.dereference();
        zval.zend_str()
            .map(|s| String::from_utf8_lossy(s.as_bytes()).into_owned())
    };
    match name {
        "pdo::query"
        | "pdo::exec"
        | "pdo::prepare"
        | "mysqli::query"
        | "mysqli::real_query"
        | "mysqli::multi_query"
        | "mysqli::prepare" => argument(execute_data, 0).and_then(text),
        "mysqli_query" | "mysqli_real_query" | "mysqli_multi_query" | "mysqli_prepare" => {
            argument(execute_data, 1).and_then(text)
        }
        // The connection is optional and first.
        "pg_query" => argument(execute_data, 1)
            .or_else(|| argument(execute_data, 0))
            .and_then(text),
        "pg_query_params" => argument(execute_data, 2)
            .and(argument(execute_data, 1))
            .or_else(|| argument(execute_data, 0))
            .and_then(text),
        "pdostatement::execute" => property(this(execute_data)?, "queryString").and_then(text),
        _ => None,
    }
}

/// `$request->attributes->get('_route')` of `HttpKernel::handle($request, $type)`, for the main
/// request only.
fn symfony_route(execute_data: &ExecuteData) -> Option<String> {
    // `HttpKernelInterface::MAIN_REQUEST`, the default.
    if argument(execute_data, 1).is_some_and(|kind| kind.dereference().long() != Some(1)) {
        return None;
    }
    let request = argument(execute_data, 0)?.dereference().object()?;
    let attributes = property(request, "attributes")?.object()?;
    let parameters = property(attributes, "\0*\0parameters")?.array()?;
    let route = parameters.get("_route")?.dereference().zend_str()?;
    Some(String::from_utf8_lossy(route.as_bytes()).into_owned())
}

/// The object a method runs on.
fn this(execute_data: &ExecuteData) -> Option<&ZendObject> {
    execute_data.This.object()
}

/// Argument `n` of a call, from 0.
fn argument(execute_data: &ExecuteData, n: usize) -> Option<&Zval> {
    // SAFETY: `num_args` is the number of arguments of a running call (`ZEND_CALL_NUM_ARGS`).
    let count = unsafe { execute_data.This.u2.num_args } as usize;
    if n >= count {
        return None;
    }
    // `ZEND_CALL_ARG`: the arguments follow the frame, from `ZEND_CALL_FRAME_SLOT`.
    let slot = size_of::<zend_execute_data>().div_ceil(size_of::<zval>());
    // SAFETY: the frame holds `count` arguments after it, alive until the call returns.
    unsafe { ptr::from_ref(execute_data).cast::<Zval>().add(slot + n).as_ref() }
}

/// A property of `object`, by its name in its property table (`\0*\0name` for a protected one).
fn property<'a>(object: &'a ZendObject, name: &str) -> Option<&'a Zval> {
    let value = object.get_properties().ok()?.get(name)?;
    // Declared properties are pointers to the slots of the object.
    Some(value.indirect().unwrap_or(value).dereference())
}
