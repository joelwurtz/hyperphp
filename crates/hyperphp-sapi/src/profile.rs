//! A sampling profiler of the PHP requests (`otel` feature), as Excimer samples for the profiler of
//! Sentry.
//!
//! A thread of the process ticks every [`INTERVAL`]. For each PHP thread running a request, it
//! sets the interrupt flag of its executor (`EG(vm_interrupt)`), as `max_execution_time` does.
//! PHP calls `zend_interrupt_function` at its next safe point, on its own thread: the profiler
//! reads the stack there, so it reads nothing another thread changes. A PHP thread between two
//! requests gets no tick.
//!
//! The samples of a thread go out in [`Chunk`]s, at the end of a request once [`CHUNK_DURATION`]
//! passed, to the sink of [`start`].

use std::{
    cell::RefCell,
    collections::{HashMap, hash_map::Entry},
    hash::{DefaultHasher, Hash, Hasher},
    sync::{
        Arc, OnceLock,
        atomic::{AtomicBool, AtomicU32, Ordering},
    },
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

use ext_php_rs::ffi::{
    ZEND_USER_FUNCTION, ext_php_rs_executor_globals, zend_atomic_bool, zend_atomic_bool_store, zend_execute_data,
    zend_interrupt_function, zend_string,
};
use parking_lot::Mutex;

/// 101 Hz, as the profilers of Sentry: not in step with what runs every 10 ms.
pub const INTERVAL: Duration = Duration::from_micros(9901);

/// The samples of a thread go out once they cover this, as the chunks of Sentry.
pub const CHUNK_DURATION: Duration = Duration::from_secs(60);

/// The frames of a sample above this are left out, from the root.
const MAX_FRAMES: usize = 128;

/// The samples of one PHP thread, with their frames and stacks once each.
#[derive(Debug, Default, Clone, PartialEq)]
pub struct Chunk {
    /// The thread, as the kernel numbers it (`gettid`): the worker process in `process` mode.
    pub thread_id: u64,
    pub frames: Vec<Frame>,
    /// The frames of each stack, from the one running to the root.
    pub stacks: Vec<Vec<u32>>,
    pub samples: Vec<Sample>,
}

/// A function in a stack, at the line it runs.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Frame {
    /// `Class::method`, `function`, or the file for the code outside of a function.
    pub function: String,
    /// The class of a method.
    pub module: Option<String>,
    /// The file of a function of PHP code, not of an internal one.
    pub abs_path: Option<String>,
    pub lineno: Option<u32>,
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Sample {
    /// Seconds since the Unix epoch.
    pub timestamp: f64,
    pub stack_id: u32,
}

/// Where the chunks go.
pub type Sink = Box<dyn Fn(Chunk) + Send + Sync>;

static ENABLED: AtomicBool = AtomicBool::new(false);
static PREVIOUS: OnceLock<Option<unsafe extern "C" fn(*mut zend_execute_data)>> = OnceLock::new();
static SINK: OnceLock<Sink> = OnceLock::new();
static PROFILER_ID: OnceLock<String> = OnceLock::new();
/// The PHP threads that ran a request, for the ticks.
static THREADS: Mutex<Vec<Arc<Ticked>>> = Mutex::new(Vec::new());
static TICKER: OnceLock<()> = OnceLock::new();
/// The wall clock at a point of the monotonic one: the samples keep their order if it steps.
static CLOCK: OnceLock<(Instant, f64)> = OnceLock::new();

/// A PHP thread, as the ticker sees it.
struct Ticked {
    /// `EG(vm_interrupt)` of the thread.
    vm_interrupt: usize,
    /// The thread runs a request.
    active: AtomicBool,
    /// Ticks since its last sample.
    ticks: AtomicU32,
}

/// The samples of the request running on this thread.
struct Recorder {
    ticked: Arc<Ticked>,
    chunk: Chunk,
    frames: HashMap<u64, u32>,
    stacks: HashMap<Vec<u32>, u32>,
    /// When the first sample of `chunk` was taken.
    started: Option<Instant>,
    last: f64,
}

thread_local! {
    static RECORDER: RefCell<Option<Recorder>> = const { RefCell::new(None) };
}

/// Chains the profiler to `zend_interrupt_function`, after PHP started: the extensions set theirs
/// at their start, and still get called.
pub(crate) fn install() {
    // SAFETY: PHP started on this thread, and no other thread runs PHP yet.
    unsafe {
        let _ = PREVIOUS.set(zend_interrupt_function);
        zend_interrupt_function = Some(on_interrupt);
    }
    ENABLED.store(true, Ordering::Relaxed);
}

/// The profiler is installed in this process.
pub fn enabled() -> bool {
    ENABLED.load(Ordering::Relaxed)
}

/// Sends the chunks of this process to `sink`, as `profiler_id`: one per process, as Sentry links
/// the spans of the process to its samples with it. In a worker process, after the fork.
pub fn start(profiler_id: String, sink: Sink) {
    let _ = PROFILER_ID.set(profiler_id);
    let _ = SINK.set(sink);
}

/// The profiler of this process, once [`start`] ran.
pub fn profiler_id() -> Option<&'static str> {
    PROFILER_ID.get().map(String::as_str)
}

/// The thread id of the samples of this thread: the one of the kernel, unique in the machine, the
/// process on a system without one.
pub(crate) fn thread_id() -> u64 {
    #[cfg(target_os = "linux")]
    return u64::try_from(nix::unistd::gettid().as_raw()).unwrap_or_default();
    #[cfg(not(target_os = "linux"))]
    return u64::from(std::process::id());
}

/// A request starts on this thread: it gets ticks.
pub(crate) fn request_start() {
    if !enabled() || SINK.get().is_none() {
        return;
    }
    RECORDER.with_borrow_mut(|recorder| {
        let recorder = recorder.get_or_insert_with(new_recorder);
        recorder.ticked.ticks.store(0, Ordering::Relaxed);
        recorder.ticked.active.store(true, Ordering::Release);
    });
}

/// The request of this thread ended: no more ticks, and its samples go out once they cover
/// [`CHUNK_DURATION`].
pub(crate) fn request_end() {
    RECORDER.with_borrow_mut(|recorder| {
        let Some(recorder) = recorder else {
            return;
        };
        recorder.ticked.active.store(false, Ordering::Release);
        if recorder
            .started
            .is_some_and(|started| started.elapsed() >= CHUNK_DURATION)
        {
            send(recorder);
        }
    });
}

/// This PHP thread ends: its samples not sent yet go out, and it gets no more ticks.
pub(crate) fn thread_end() {
    if let Some(mut recorder) = RECORDER.take() {
        THREADS.lock().retain(|thread| !Arc::ptr_eq(thread, &recorder.ticked));
        send(&mut recorder);
    }
}

fn send(recorder: &mut Recorder) {
    let thread_id = recorder.chunk.thread_id;
    let chunk = std::mem::replace(
        &mut recorder.chunk,
        Chunk {
            thread_id,
            ..Chunk::default()
        },
    );
    recorder.frames.clear();
    recorder.stacks.clear();
    recorder.started = None;
    if !chunk.samples.is_empty()
        && let Some(sink) = SINK.get()
    {
        sink(chunk);
    }
}

fn new_recorder() -> Recorder {
    // SAFETY: the executor globals of this thread, which runs PHP: they live as long as it.
    let vm_interrupt = unsafe { &raw mut (*ext_php_rs_executor_globals()).vm_interrupt } as usize;
    let ticked = Arc::new(Ticked {
        vm_interrupt,
        active: AtomicBool::new(false),
        ticks: AtomicU32::new(0),
    });
    THREADS.lock().push(ticked.clone());
    TICKER.get_or_init(|| {
        if let Err(err) = std::thread::Builder::new().name("hyperphp-profiler".into()).spawn(tick) {
            tracing::error!("cannot start the profiler: {err}");
        }
    });
    Recorder {
        ticked,
        chunk: Chunk {
            thread_id: thread_id(),
            ..Chunk::default()
        },
        frames: HashMap::new(),
        stacks: HashMap::new(),
        started: None,
        last: 0.0,
    }
}

/// The ticker: interrupts the PHP threads running a request.
fn tick() {
    let mut next = Instant::now();
    loop {
        next += INTERVAL;
        if let Some(wait) = next.checked_duration_since(Instant::now()) {
            std::thread::sleep(wait);
        } else {
            next = Instant::now();
        }
        for thread in THREADS.lock().iter() {
            if thread.active.load(Ordering::Acquire) {
                thread.ticks.fetch_add(1, Ordering::Relaxed);
                // SAFETY: the flag of a PHP thread, which never ends in the life of the process
                // while it gets ticks, set atomically as PHP sets it from its timer signal.
                unsafe { zend_atomic_bool_store(thread.vm_interrupt as *mut zend_atomic_bool, true) };
            }
        }
    }
}

/// `zend_interrupt_function`: PHP reached a safe point after an interrupt.
unsafe extern "C" fn on_interrupt(execute_data: *mut zend_execute_data) {
    RECORDER.with_borrow_mut(|recorder| {
        if let Some(recorder) = recorder {
            let ticks = recorder.ticked.ticks.swap(0, Ordering::Relaxed);
            if ticks > 0 && recorder.ticked.active.load(Ordering::Relaxed) {
                // SAFETY: PHP gives the frame running on this thread.
                unsafe { sample(recorder, execute_data, ticks) };
            }
        }
    });
    if let Some(Some(previous)) = PREVIOUS.get() {
        // SAFETY: the function PHP had, called as PHP would have.
        unsafe { previous(execute_data) };
    }
}

/// Records the stack of `execute_data`, `ticks` ticks after the previous sample.
///
/// # Safety
///
/// `execute_data` is the frame running on this thread, or null.
unsafe fn sample(recorder: &mut Recorder, mut execute_data: *mut zend_execute_data, ticks: u32) {
    let mut stack = Vec::with_capacity(32);
    // SAFETY: the frames of the stack of this thread, from the one running to the root, live
    // while PHP waits for this function.
    while let Some(frame) = unsafe { execute_data.as_ref() } {
        if stack.len() == MAX_FRAMES {
            break;
        }
        if let Some(id) = unsafe { frame_id(recorder, frame) } {
            stack.push(id);
        }
        execute_data = frame.prev_execute_data;
    }
    let stack_id = match recorder.stacks.entry(stack) {
        Entry::Occupied(entry) => *entry.get(),
        Entry::Vacant(entry) => {
            let id = recorder.chunk.stacks.len() as u32;
            recorder.chunk.stacks.push(entry.key().clone());
            *entry.insert(id)
        }
    };

    let (start, wall) = *CLOCK.get_or_init(|| {
        let wall = SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default();
        (Instant::now(), wall.as_secs_f64())
    });
    let now = wall + start.elapsed().as_secs_f64();
    // A call that held PHP over several ticks, as a query: its stack is gone at the safe point,
    // and the previous sample would take the whole wait. This one starts after the first tick.
    let timestamp = if ticks > 1 && recorder.last > 0.0 {
        recorder.last + (now - recorder.last) / f64::from(ticks)
    } else {
        now
    };
    recorder.last = now;
    recorder.started.get_or_insert_with(Instant::now);
    recorder.chunk.samples.push(Sample { timestamp, stack_id });
}

/// The frame of a call, once in the chunk.
///
/// # Safety
///
/// `frame` is a frame of the stack running on this thread.
unsafe fn frame_id(recorder: &mut Recorder, frame: &zend_execute_data) -> Option<u32> {
    // SAFETY: a running frame has its function, or none for a frame of the engine.
    let function = unsafe { frame.func.as_ref() }?;
    // SAFETY: every kind of function starts with the common part.
    let common = unsafe { &function.common };
    let user = u32::from(common.type_) == ZEND_USER_FUNCTION;
    // SAFETY: the names of a function and of its class, and the file of a function of PHP code,
    // live as long as them.
    let name = unsafe { common.function_name.as_ref() }.map(bytes);
    let class = unsafe { common.scope.as_ref().and_then(|class| class.name.as_ref()) }.map(bytes);
    let file = if user {
        unsafe { function.op_array.filename.as_ref() }.map(bytes)
    } else {
        None
    };
    let line = if user {
        // SAFETY: the frame of a function of PHP code has its current instruction, saved at the
        // safe point for the frame running.
        unsafe { frame.opline.as_ref() }.map(|op| op.lineno)
    } else {
        None
    };

    let mut hasher = DefaultHasher::new();
    (name, class, file, line).hash(&mut hasher);
    let key = hasher.finish();
    if let Some(&id) = recorder.frames.get(&key) {
        return Some(id);
    }

    let text = |bytes: &[u8]| String::from_utf8_lossy(bytes).into_owned();
    let function = match (name, class) {
        (Some(name), Some(class)) => format!("{}::{}", text(class), text(name)),
        (Some(name), None) => text(name),
        // The code of a file, outside of a function.
        (None, _) => file.map_or_else(|| "{main}".to_owned(), text),
    };
    let id = recorder.chunk.frames.len() as u32;
    recorder.chunk.frames.push(Frame {
        function,
        module: class.map(text),
        abs_path: file.map(text),
        lineno: line,
    });
    recorder.frames.insert(key, id);
    Some(id)
}

fn bytes(string: &zend_string) -> &[u8] {
    // SAFETY: a zend_string holds `len` bytes from `val`.
    unsafe { std::slice::from_raw_parts(string.val.as_ptr().cast::<u8>(), string.len) }
}
