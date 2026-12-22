//! Wasmtime-hosted QuickJS command.
//!
//! The supported Node `fs` subset intentionally omits `statSync` timestamp,
//! inode, uid, and gid fields until the VFS exposes them. Scripts execute as
//! CommonJS wrappers; the entry script's wrapper is an async function, so it may
//! use top-level `await`. The guest runs a Node-style event loop over promise
//! jobs, timers, and immediates; while it waits for a timer, the host thread
//! sleeps until the timer is due or the run is cancelled.
//! The guest also receives `fetch`, `Headers`, and `Response` globals backed by
//! an embedder-provided fetch handler. This is a WHATWG subset: there is no
//! `Request` class, streams, `AbortController`, redirects, or full header
//! mutator/iterator surface; header names are normalized without validation;
//! direct `Response` construction synthesizes a default reason phrase for
//! `statusText`; and tinysandbox accepts a non-standard `Response` `url` init.
//! JS execution uses the sandbox wall-clock budget, but timeout handling returns
//! a clean 124 result. Output streams directly through the command pipes, so
//! partial output remains available when execution stops. Module stack traces
//! still reflect QuickJS details: wrapper prefixes leave a line-1 column offset, method frames are named like `at boom`,
//! and visible `<tinysandbox>` glue frames can appear below user frames.
//!
//! The build script precompiles `quickjs.wasm` for this crate's target. The
//! runtime loads that embedded artifact, falling back to compiling the fixed
//! Wasm module when necessary. Applications configure the sandbox, not the
//! engine or native artifacts.
//!
//! The first run also boots one guest (QuickJS context plus shim glue) and keeps
//! a copy of its linear memory. Every run restores that copy into its own store
//! and memory, so runs share the cost of booting and no mutable state.

use std::collections::BTreeMap;
use std::future::Future;
use std::pin::Pin;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::task::Poll;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use base64::{Engine as _, engine::general_purpose::STANDARD as BASE64_STANDARD};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use tokio::io::AsyncWriteExt;
use tokio::sync::{mpsc, oneshot};
use wasmtime::{
    Caller, Engine, Extern, Linker, Memory, MemoryType, Module, ResourceLimiter, Store, Trap,
    TypedFunc,
};

use crate::sandbox::HostContext;
use crate::sandbox::command::{Command, CommandContext, CommandFuture, CommandResult};
use crate::sandbox::fs::{Fs, join_path};
use crate::sandbox::host::{Fetch, FetchRequest, FetchResponse, HostError, JsGlobal};
use crate::vfs::{Errno, FileHandle, FileType, Metadata, OpenMode, VfsError};

use crate::wasm::EPOCH_TICK;

const QUICKJS_WASM: &[u8] = include_bytes!("../../assets/quickjs.wasm");
/// Machine code for [`QUICKJS_WASM`], produced by `build.rs` for this target.
#[cfg(quickjs_precompiled)]
const QUICKJS_CWASM: &[u8] = include_bytes!(concat!(env!("OUT_DIR"), "/quickjs.cwasm"));
const WASM_PAGE_BYTES: usize = 64 * 1024;
const QUICKJS_INITIAL_MEMORY_PAGES: u32 = 19;
/// Granularity at which a [`BootSnapshot`] skips zeroed memory.
const SNAPSHOT_BLOCK_BYTES: usize = 4096;
const MAX_HOST_READ_BYTES: usize = 16 * 1024 * 1024;
const OUTPUT_CHUNK_BYTES: usize = 16 * 1024;
const OUTPUT_CHANNEL_CAPACITY: usize = 8;
const COPY_CHUNK_BYTES: usize = 64 * 1024;
/// Host answer to a call: response staged now, or settled later.
const HOST_INLINE: i32 = 0;
const HOST_DEFERRED: i32 = 1;
/// `tinysandbox_run`, `tinysandbox_resolve`, or `tinysandbox_wake` returned with
/// the guest still alive.
const GUEST_SUSPENDED: i32 = i32::MIN;

/// Registers the `js` command in a sandbox command registry.
pub(crate) fn register(commands: &mut BTreeMap<String, Arc<dyn Command>>) {
    commands.insert("js".to_owned(), Arc::new(js_command));
}

fn js_command(ctx: CommandContext) -> CommandFuture {
    Box::pin(async move {
        let CommandContext {
            args,
            env,
            cwd,
            mut stdout,
            mut stderr,
            fs,
            limits,
            js_globals,
            js_fetch,
            js_prelude,
            ..
        } = ctx;

        let started = Instant::now();
        let source_bytes = limits.host_input_bytes.min(limits.wasm_memory_bytes);
        // Admission is bounded independently of Tokio's blocking pool. The
        // worker owns the permit until it has actually exited, even when the
        // command future is cancelled while a host callback is still running.
        let workers = fs.pools().js_workers();
        let remaining = fs
            .remaining_wall_time()
            .unwrap_or_else(|| limits.wall_time.saturating_sub(started.elapsed()));
        let permit = match tokio::time::timeout(remaining, workers.acquire_owned()).await {
            Ok(Ok(permit)) => permit,
            _ => return CommandResult::new(124),
        };
        let invocation = match Invocation::parse(args, &fs, source_bytes).await {
            Ok(invocation) => invocation,
            Err(message) => {
                if fs.is_cancelled() {
                    return CommandResult::new(124);
                }
                let _ = stderr.write_all(message.as_bytes()).await;
                return CommandResult::new(1);
            }
        };
        let host_runtime = tokio::runtime::Handle::current();

        let (output, mut chunks) = mpsc::channel::<OutputChunk>(OUTPUT_CHANNEL_CAPACITY);
        let output_error: Arc<Mutex<Option<std::io::Error>>> = Arc::new(Mutex::new(None));
        let pools = Arc::clone(fs.pools());
        let config = JsRunConfig {
            invocation,
            env,
            cwd,
            fs,
            js_globals,
            js_fetch,
            js_prelude,
            limits: JsRuntimeLimits {
                wasm_memory_bytes: limits.wasm_memory_bytes,
                fetch_response_bytes: limits.fetch_response_bytes,
                source_bytes,
                // A serialized host response larger than the guest's entire
                // linear-memory allowance can never cross successfully.
                host_response_bytes: limits.wasm_memory_bytes,
                host_input_bytes: limits.host_input_bytes,
                max_open_files: limits.max_open_files,
                wall_time: limits.wall_time,
            },
            host_runtime,
            output,
            output_error: Arc::clone(&output_error),
            started,
        };

        let (finished, result) = oneshot::channel();
        if let Err(err) = pools.spawn_js_worker(Box::new(move || {
            let _permit = permit;
            let _ = finished.send(run_quickjs(config));
        })) {
            let _ = stderr
                .write_all(format!("js: failed to start runtime thread: {err}\n").as_bytes())
                .await;
            return CommandResult::failure();
        }

        // Bounded channel provides backpressure and preserves ordering while
        // avoiding a synchronous round-trip per console.log. Dropping `chunks`
        // on write failure signals the producer to stop early.
        let mut pipe_error = None;
        while let Some(chunk) = chunks.recv().await {
            let destination = if chunk.stdout {
                &mut stdout
            } else {
                &mut stderr
            };
            if let Err(err) = destination.write_all(&chunk.bytes).await {
                *output_error.lock().unwrap_or_else(|e| e.into_inner()) =
                    Some(std::io::Error::new(err.kind(), err.to_string()));
                pipe_error = Some(err);
                drop(chunks);
                break;
            }
        }
        let result = result.await.unwrap_or_else(|_| JsRunResult {
            exit_code: 1,
            stderr: b"js: runtime thread panicked\n".to_vec(),
            peak_wasm_memory_bytes: 0,
        });
        if let Some(err) = pipe_error
            && result.exit_code == 0
        {
            if err.kind() == std::io::ErrorKind::BrokenPipe {
                return CommandResult::new(141)
                    .with_peak_wasm_memory(result.peak_wasm_memory_bytes);
            }
            let _ = stderr.write_all(format!("js: {err}\n").as_bytes()).await;
            return CommandResult::new(1).with_peak_wasm_memory(result.peak_wasm_memory_bytes);
        }
        let _ = stderr.write_all(&result.stderr).await;
        CommandResult::new(result.exit_code).with_peak_wasm_memory(result.peak_wasm_memory_bytes)
    })
}

struct JsRunConfig {
    invocation: Invocation,
    env: BTreeMap<String, String>,
    cwd: String,
    fs: Fs,
    js_globals: Arc<BTreeMap<String, Arc<dyn JsGlobal>>>,
    js_fetch: Option<Arc<dyn Fetch>>,
    js_prelude: Arc<str>,
    limits: JsRuntimeLimits,
    host_runtime: tokio::runtime::Handle,
    output: mpsc::Sender<OutputChunk>,
    output_error: Arc<Mutex<Option<std::io::Error>>>,
    started: Instant,
}

#[derive(Clone, Copy)]
struct JsRuntimeLimits {
    wasm_memory_bytes: usize,
    fetch_response_bytes: usize,
    source_bytes: usize,
    host_response_bytes: usize,
    host_input_bytes: usize,
    max_open_files: usize,
    wall_time: Duration,
}

struct OutputChunk {
    stdout: bool,
    bytes: Vec<u8>,
}

struct Invocation {
    code: String,
    script_path: String,
    argv: Vec<String>,
}

impl Invocation {
    async fn parse(args: Vec<String>, fs: &Fs, source_bytes: usize) -> Result<Self, String> {
        match args.as_slice() {
            [] => Err("js: usage: js [-e code] script.js [args...]\n".to_owned()),
            [flag, ..] if flag == "-e" => {
                if args.len() < 2 {
                    return Err("js: option requires an argument -- e\n".to_owned());
                }
                if args[1].len() > source_bytes {
                    return Err(format!(
                        "js: script source exceeded limit of {source_bytes} bytes\n"
                    ));
                }
                let code = args[1].clone();
                let mut argv = vec!["js".to_owned(), "-e".to_owned()];
                argv.extend(args[2..].iter().cloned());
                Ok(Self {
                    code,
                    script_path: "[eval]".to_owned(),
                    argv,
                })
            }
            [flag, ..] if flag.starts_with('-') => Err(format!("js: unsupported option {flag}\n")),
            [script, rest @ ..] => {
                let data = fs
                    .read_file_bounded(script, source_bytes)
                    .await
                    .map_err(|err| {
                        format!("js: {script}: {}\n", node_errno_message(err.errno()))
                    })?;
                let code = String::from_utf8(data)
                    .map_err(|_| format!("js: {script}: script is not valid UTF-8\n"))?;
                let mut argv = vec!["js".to_owned(), script.clone()];
                argv.extend(rest.iter().cloned());
                Ok(Self {
                    code,
                    script_path: fs.resolve(script),
                    argv,
                })
            }
        }
    }
}

#[derive(Serialize)]
struct GuestConfig<'a> {
    code: &'a str,
    #[serde(rename = "scriptPath")]
    script_path: &'a str,
    argv: &'a [String],
    env: &'a BTreeMap<String, String>,
    cwd: &'a str,
    globals: &'a [String],
    prelude: &'a str,
    vfs: bool,
}

struct JsRunResult {
    exit_code: i32,
    stderr: Vec<u8>,
    peak_wasm_memory_bytes: usize,
}

fn run_quickjs(config: JsRunConfig) -> JsRunResult {
    let peak = Arc::new(AtomicUsize::new(0));
    match run_quickjs_inner(config, Arc::clone(&peak)) {
        Ok(result) => result,
        Err(err) if is_epoch_timeout(&err) => JsRunResult {
            exit_code: 124,
            stderr: b"js: command timed out\n".to_vec(),
            peak_wasm_memory_bytes: peak.load(Ordering::Relaxed),
        },
        Err(err)
            if err
                .downcast_ref::<std::io::Error>()
                .is_some_and(|err| err.kind() == std::io::ErrorKind::BrokenPipe) =>
        {
            JsRunResult {
                exit_code: 141,
                stderr: Vec::new(),
                peak_wasm_memory_bytes: peak.load(Ordering::Relaxed),
            }
        }
        Err(err) => JsRunResult {
            exit_code: 1,
            stderr: format!("js: {err}\n").into_bytes(),
            peak_wasm_memory_bytes: peak.load(Ordering::Relaxed),
        },
    }
}

fn run_quickjs_inner(
    config: JsRunConfig,
    peak_memory_bytes: Arc<AtomicUsize>,
) -> wasmtime::Result<JsRunResult> {
    let JsRunConfig {
        invocation,
        env,
        cwd,
        fs,
        js_globals,
        js_fetch,
        js_prelude,
        limits,
        host_runtime,
        output,
        output_error,
        started,
    } = config;
    if fs.is_cancelled()
        || fs
            .remaining_wall_time()
            .unwrap_or_else(|| limits.wall_time.saturating_sub(started.elapsed()))
            .is_zero()
    {
        return Err(Trap::Interrupt.into());
    }
    let compiled = compiled_runtime()?;
    let _epoch_guard = crate::wasm::activate_epoch_ticker()?;
    if invocation.code.len() > limits.source_bytes {
        return Err(wasmtime::Error::msg(format!(
            "script source exceeded limit of {} bytes",
            limits.source_bytes
        )));
    }
    let mut store = Store::new(
        &compiled.engine,
        HostState::new(HostStateConfig {
            fs,
            host_runtime,
            globals: js_globals,
            fetch: js_fetch,
            limits,
            output,
            output_error,
            started,
            peak_memory_bytes,
        }),
    );
    store.limiter(|state| &mut state.limiter);
    let remaining = store.data().remaining_wall_time();
    if remaining.is_zero() || store.data().fs.is_cancelled() {
        return Err(Trap::Interrupt.into());
    }
    store.set_epoch_deadline(epoch_ticks(remaining));
    store.epoch_deadline_trap();

    let max_pages = (limits.wasm_memory_bytes / WASM_PAGE_BYTES).min(65_536);
    if max_pages < compiled.snapshot.pages as usize {
        return Err(wasmtime::Error::msg(
            "tinysandbox wasm memory limit exceeded",
        ));
    }
    let memory = Memory::new(
        &mut store,
        MemoryType::new(compiled.snapshot.pages, Some(max_pages as u32)),
    )?;
    let mut linker = compiled.linker.clone();
    linker.define(&mut store, "env", "memory", memory)?;
    let instance = linker.instantiate(&mut store, &compiled.module)?;
    // Instantiation writes the module's data segments, so restore after it.
    compiled.snapshot.restore(&mut store, memory)?;
    let memory = instance
        .get_memory(&mut store, "memory")
        .ok_or_else(|| wasmtime::Error::msg("quickjs wasm did not export memory"))?;
    let initial_memory = memory.data_size(&store);
    store.data_mut().limiter.record_peak(initial_memory);
    if initial_memory > limits.wasm_memory_bytes {
        return Err(wasmtime::Error::msg(
            "tinysandbox wasm memory limit exceeded",
        ));
    }

    let alloc = instance.get_typed_func::<i32, i32>(&mut store, "tinysandbox_alloc")?;
    let run = instance.get_typed_func::<(i32, i32, i32), i32>(&mut store, "tinysandbox_run")?;
    let resolve = instance.get_typed_func::<i32, i32>(&mut store, "tinysandbox_resolve")?;
    let timer_delay = instance.get_typed_func::<(), i32>(&mut store, "tinysandbox_timer_delay")?;
    let wake = instance.get_typed_func::<(), i32>(&mut store, "tinysandbox_wake")?;

    let global_names = store.data().globals.keys().cloned().collect::<Vec<_>>();
    let config = GuestConfig {
        code: &invocation.code,
        script_path: &invocation.script_path,
        argv: &invocation.argv,
        env: &env,
        cwd: &cwd,
        globals: &global_names,
        prelude: &js_prelude,
        vfs: true,
    };
    let input = bounded_json(&config, limits.wasm_memory_bytes).map_err(wasmtime::Error::new)?;
    let len = i32::try_from(input.len()).map_err(|_| wasmtime::Error::msg("script too large"))?;
    let ptr = alloc.call(&mut store, len)?;
    memory.write(&mut store, ptr_usize(ptr)?, &input)?;
    let heap_limit = i32::try_from(limits.wasm_memory_bytes).unwrap_or(i32::MAX);
    let exit_code = match run_guest(
        &mut store,
        &run,
        &resolve,
        &timer_delay,
        &wake,
        (ptr, len, heap_limit),
    ) {
        Ok(exit_code) => exit_code,
        Err(_) if store.data().limiter.limit_exceeded => {
            store.data_mut().flush_output_best_effort();
            return Ok(JsRunResult {
                exit_code: 1,
                stderr: b"js: wasm memory limit exceeded\n".to_vec(),
                peak_wasm_memory_bytes: store.data().limiter.peak(),
            });
        }
        Err(err) => {
            store.data_mut().flush_output_best_effort();
            if store.data().timed_out
                || store.data().fs.is_cancelled()
                || store.data().remaining_wall_time().is_zero()
            {
                return Err(Trap::Interrupt.into());
            }
            return Err(err);
        }
    };
    // Drop any abandoned pending calls (for example after process.exit()) so
    // their callback contexts cancel immediately before teardown completes.
    store.data_mut().deferred.clear();
    if store.data().timed_out || store.data().fs.is_cancelled() {
        store.data_mut().flush_output_best_effort();
        return Err(Trap::Interrupt.into());
    }
    store.data_mut().flush_output()?;

    // Reaching here means the guest ran to its own end. The exit status is the
    // script's to choose, and a descriptor it closed itself already committed
    // regardless of it; keying durability on the status would split one run's
    // writes between committed and discarded. Rollback belongs to the paths
    // above and to Drop, which cover the runs the host cut short.
    store.data_mut().finish_files(true)?;
    let state = store.data();
    Ok(JsRunResult {
        exit_code,
        stderr: Vec::new(),
        peak_wasm_memory_bytes: state.limiter.peak(),
    })
}

/// Runs the guest to completion, concurrently driving deferred host calls
/// (`global`, `fetch`, `fs.promises`) alongside guest timers and cancellation.
fn run_guest(
    store: &mut Store<HostState>,
    run: &TypedFunc<(i32, i32, i32), i32>,
    resolve: &TypedFunc<i32, i32>,
    timer_delay: &TypedFunc<(), i32>,
    wake: &TypedFunc<(), i32>,
    input: (i32, i32, i32),
) -> wasmtime::Result<i32> {
    let mut exit_code = run.call(&mut *store, input)?;
    while exit_code == GUEST_SUSPENDED {
        // Flush any buffered stdout/stderr before waiting on async work or timers.
        store.data_mut().flush_output()?;
        let delay = timer_delay.call(&mut *store, ())?;
        if store.data().deferred.is_empty() && delay < 0 {
            return Err(wasmtime::Error::msg(
                "guest suspended with nothing to wait on",
            ));
        }
        match wait_for_guest_event(store.data_mut(), delay)? {
            WaitEvent::TimerDue => {
                if store.data().fs.is_cancelled() || store.data().remaining_wall_time().is_zero() {
                    return Err(Trap::Interrupt.into());
                }
                exit_code = wake.call(&mut *store, ())?;
            }
            WaitEvent::Settled { call_id, outcome } => {
                let response = apply_deferred_outcome(store.data_mut(), outcome)?;
                if store.data().fs.is_cancelled() || store.data().remaining_wall_time().is_zero() {
                    return Err(Trap::Interrupt.into());
                }
                stage_response(store.data_mut(), &response);
                exit_code = resolve.call(&mut *store, call_id)?;
            }
        }
    }
    Ok(exit_code)
}

enum WaitEvent {
    TimerDue,
    Settled {
        call_id: i32,
        outcome: DeferredOutcome,
    },
}

/// Waits for the earliest of: a deferred host call completing, the guest's next
/// timer coming due, cancellation, or the wall-clock deadline.
fn wait_for_guest_event(state: &mut HostState, delay: i32) -> wasmtime::Result<WaitEvent> {
    let remaining = state.remaining_wall_time();
    if remaining.is_zero() || state.fs.is_cancelled() {
        return Err(Trap::Interrupt.into());
    }
    if delay == 0 && state.deferred.is_empty() {
        return Ok(WaitEvent::TimerDue);
    }
    let context = state.fs.host_context();
    let timer_delay = u64::try_from(delay).ok().map(Duration::from_millis);
    let host_runtime = state.host_runtime.clone();
    let deferred = &mut state.deferred;
    host_runtime.block_on(async {
        if context.is_cancelled() {
            return Err(Trap::Interrupt.into());
        }
        let mut cancelled = std::pin::pin!(context.cancelled());
        let mut wall_sleep = std::pin::pin!(tokio::time::sleep(remaining));
        let mut timer_sleep = timer_delay
            .filter(|d| !d.is_zero())
            .map(|d| Box::pin(tokio::time::sleep(d)));
        let immediate_timer = timer_delay.is_some_and(|d| d.is_zero());

        std::future::poll_fn(|cx| {
            if context.is_cancelled() {
                return Poll::Ready(Err(Trap::Interrupt.into()));
            }
            for index in 0..deferred.len() {
                if let Poll::Ready(outcome) = deferred[index].future.as_mut().poll(cx) {
                    let pending = deferred.swap_remove(index);
                    return Poll::Ready(Ok(WaitEvent::Settled {
                        call_id: pending.call_id,
                        outcome,
                    }));
                }
            }
            if cancelled.as_mut().poll(cx).is_ready() || wall_sleep.as_mut().poll(cx).is_ready() {
                return Poll::Ready(Err(Trap::Interrupt.into()));
            }
            if immediate_timer {
                return Poll::Ready(Ok(WaitEvent::TimerDue));
            }
            if let Some(timer) = timer_sleep.as_mut()
                && timer.as_mut().poll(cx).is_ready()
            {
                return Poll::Ready(Ok(WaitEvent::TimerDue));
            }
            Poll::Pending
        })
        .await
    })
}

fn apply_deferred_outcome(
    state: &mut HostState,
    outcome: DeferredOutcome,
) -> wasmtime::Result<HostResponse> {
    match outcome {
        DeferredOutcome::Response(response) => Ok(response),
        DeferredOutcome::Opened { path, result } => {
            state.opening_fds = state.opening_fds.saturating_sub(1);
            match result {
                Ok(handle) => {
                    if state.fs.is_cancelled() || state.remaining_wall_time().is_zero() {
                        let _ = state.block_on(state.fs.abort(handle));
                        return Err(Trap::Interrupt.into());
                    }
                    let fd = state.next_fd;
                    state.next_fd += 1;
                    state.fds.insert(
                        fd,
                        OpenFile {
                            handle,
                            position: 0,
                        },
                    );
                    Ok(HostResponse::value(json!(fd)))
                }
                Err(err) => Ok(HostResponse::error(node_error(err, "open", Some(path)))),
            }
        }
        DeferredOutcome::Read { advance_fd, result } => match result {
            Ok((mut data, n)) => {
                data.truncate(n);
                if let Some((fd, base_pos)) = advance_fd
                    && let Some(entry) = state.fds.get_mut(&fd)
                {
                    entry.position = base_pos.saturating_add(n as u64);
                }
                Ok(HostResponse::value(json!({
                    "bytesRead": n,
                    "data": base64_encode(&data),
                })))
            }
            Err(err) => Ok(HostResponse::error(node_error(err, "read", None))),
        },
        DeferredOutcome::Write { advance_fd, result } => match result {
            Ok(n) => {
                if let Some((fd, base_pos)) = advance_fd
                    && let Some(entry) = state.fds.get_mut(&fd)
                {
                    entry.position = base_pos.saturating_add(n as u64);
                }
                Ok(HostResponse::value(json!(n)))
            }
            Err(err) => Ok(HostResponse::error(node_error(err, "write", None))),
        },
    }
}

fn is_epoch_timeout(err: &wasmtime::Error) -> bool {
    matches!(err.downcast_ref::<Trap>(), Some(Trap::Interrupt))
}

fn epoch_ticks(wall_time: Duration) -> u64 {
    let tick_ms = EPOCH_TICK.as_millis().max(1);
    let ticks = wall_time.as_millis().div_ceil(tick_ms);
    u64::try_from(ticks.max(1)).unwrap_or(u64::MAX)
}

struct CompiledRuntime {
    engine: Engine,
    module: Module,
    linker: Linker<HostState>,
    snapshot: BootSnapshot,
}

/// Linear memory of a guest that has booted and has seen no run input.
struct BootSnapshot {
    pages: u32,
    /// Non-zero regions, each with its offset. Fresh memory is already zeroed.
    regions: Vec<(usize, Vec<u8>)>,
}

impl BootSnapshot {
    fn capture(engine: &Engine, module: &Module) -> wasmtime::Result<Self> {
        let mut store = Store::new(engine, ());
        // Boot runs our fixed glue, so it needs no deadline.
        store.set_epoch_deadline(u64::MAX / 2);
        let memory = Memory::new(
            &mut store,
            MemoryType::new(QUICKJS_INITIAL_MEMORY_PAGES, None),
        )?;
        let mut linker = Linker::new(engine);
        linker.define(&mut store, "env", "memory", memory)?;
        linker.func_wrap("tinysandbox", "should_interrupt", || -> i32 { 0 })?;
        // A fixed clock keeps the snapshot deterministic. Each run reads the real
        // one when it starts.
        linker.func_wrap(
            "wasi_snapshot_preview1",
            "clock_time_get",
            move |mut caller: Caller<'_, ()>, _id: i32, _precision: i64, result: i32| {
                memory.write(&mut caller, ptr_usize(result)?, &0_u64.to_le_bytes())?;
                wasmtime::Result::Ok(WASI_ERRNO_SUCCESS)
            },
        )?;
        linker.define_unknown_imports_as_traps(module)?;
        let instance = linker.instantiate(&mut store, module)?;
        let boot = instance.get_typed_func::<(), i32>(&mut store, "tinysandbox_boot")?;
        if boot.call(&mut store, ())? != 0 {
            return Err(wasmtime::Error::msg("quickjs guest failed to boot"));
        }

        let data = memory.data(&store);
        let mut regions: Vec<(usize, Vec<u8>)> = Vec::new();
        for (index, block) in data.chunks(SNAPSHOT_BLOCK_BYTES).enumerate() {
            if block.iter().all(|byte| *byte == 0) {
                continue;
            }
            let offset = index * SNAPSHOT_BLOCK_BYTES;
            match regions.last_mut() {
                Some((start, bytes)) if *start + bytes.len() == offset => {
                    bytes.extend_from_slice(block);
                }
                _ => regions.push((offset, block.to_vec())),
            }
        }
        Ok(Self {
            pages: u32::try_from(memory.size(&store))?,
            regions,
        })
    }

    fn restore(&self, store: &mut Store<HostState>, memory: Memory) -> wasmtime::Result<()> {
        for (offset, bytes) in &self.regions {
            memory.write(&mut *store, *offset, bytes)?;
        }
        Ok(())
    }
}

static RUNTIME: OnceLock<wasmtime::Result<CompiledRuntime>> = OnceLock::new();

fn compiled_runtime() -> wasmtime::Result<&'static CompiledRuntime> {
    RUNTIME
        .get_or_init(|| {
            let engine = crate::wasm::engine()?.clone();
            let module = load_module(&engine)?;
            let mut linker = Linker::new(&engine);
            define_tinysandbox_imports(&mut linker)?;
            define_wasi_imports(&mut linker)?;
            let snapshot = BootSnapshot::capture(&engine, &module)?;
            Ok(CompiledRuntime {
                engine,
                module,
                linker,
                snapshot,
            })
        })
        .as_ref()
        .map_err(|err| wasmtime::Error::msg(err.to_string()))
}

/// Loads the module, preferring the build script's trusted artifact.
fn load_module(engine: &Engine) -> wasmtime::Result<Module> {
    #[cfg(quickjs_precompiled)]
    // SAFETY: build.rs generated these embedded bytes from our fixed guest.
    #[allow(unsafe_code)]
    if let Ok(module) = unsafe { Module::deserialize(engine, QUICKJS_CWASM) } {
        return Ok(module);
    }
    Module::new(engine, QUICKJS_WASM)
}

type DeferredFuture = Pin<Box<dyn Future<Output = DeferredOutcome> + Send>>;

struct PendingDeferred {
    call_id: i32,
    future: DeferredFuture,
}

enum DeferredOutcome {
    Response(HostResponse),
    Opened {
        path: String,
        result: Result<FileHandle, VfsError>,
    },
    Read {
        advance_fd: Option<(i32, u64)>,
        result: Result<(Vec<u8>, usize), VfsError>,
    },
    Write {
        advance_fd: Option<(i32, u64)>,
        result: Result<usize, VfsError>,
    },
}

struct HostState {
    fs: Fs,
    host_runtime: tokio::runtime::Handle,
    globals: Arc<BTreeMap<String, Arc<dyn JsGlobal>>>,
    fetch: Option<Arc<dyn Fetch>>,
    output: mpsc::Sender<OutputChunk>,
    output_error: Arc<Mutex<Option<std::io::Error>>>,
    out_buf: Vec<u8>,
    out_buf_stdout: bool,
    response: Vec<u8>,
    deferred: Vec<PendingDeferred>,
    fds: BTreeMap<i32, OpenFile>,
    opening_fds: usize,
    next_fd: i32,
    limiter: WasmLimiter,
    fetch_response_bytes: usize,
    host_response_bytes: usize,
    host_input_bytes: usize,
    max_open_files: usize,
    started: Instant,
    wall_time: Duration,
    timed_out: bool,
}

struct HostStateConfig {
    fs: Fs,
    host_runtime: tokio::runtime::Handle,
    globals: Arc<BTreeMap<String, Arc<dyn JsGlobal>>>,
    fetch: Option<Arc<dyn Fetch>>,
    limits: JsRuntimeLimits,
    output: mpsc::Sender<OutputChunk>,
    output_error: Arc<Mutex<Option<std::io::Error>>>,
    started: Instant,
    peak_memory_bytes: Arc<AtomicUsize>,
}

impl HostState {
    fn new(config: HostStateConfig) -> Self {
        let HostStateConfig {
            fs,
            host_runtime,
            globals,
            fetch,
            limits,
            output,
            output_error,
            started,
            peak_memory_bytes,
        } = config;
        let limiter = WasmLimiter::new(limits.wasm_memory_bytes, peak_memory_bytes, fs.clone());
        Self {
            fs,
            host_runtime,
            globals,
            fetch,
            output,
            output_error,
            out_buf: Vec::new(),
            out_buf_stdout: true,
            response: Vec::new(),
            deferred: Vec::new(),
            fds: BTreeMap::new(),
            opening_fds: 0,
            next_fd: 3,
            limiter,
            fetch_response_bytes: limits.fetch_response_bytes,
            host_response_bytes: limits.host_response_bytes,
            host_input_bytes: limits.host_input_bytes,
            max_open_files: limits.max_open_files,
            started,
            wall_time: limits.wall_time,
            timed_out: false,
        }
    }

    fn block_on<F: Future>(&self, future: F) -> F::Output {
        self.host_runtime.block_on(future)
    }

    fn remaining_wall_time(&self) -> Duration {
        self.fs
            .remaining_wall_time()
            .unwrap_or_else(|| self.wall_time.saturating_sub(self.started.elapsed()))
    }

    fn host_read_bytes(&self) -> usize {
        // Reserve room for JSON framing and base64 expansion before reading.
        self.host_input_bytes
            .min(self.host_response_bytes.saturating_sub(128) / 4 * 3)
    }

    fn take_output_error(&self) -> std::io::Error {
        self.output_error
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .take()
            .unwrap_or_else(|| std::io::Error::from(std::io::ErrorKind::BrokenPipe))
    }

    fn send_output_chunk(&self, stdout: bool, bytes: Vec<u8>) -> wasmtime::Result<()> {
        if bytes.is_empty() {
            return Ok(());
        }
        if self.fs.is_cancelled() || self.remaining_wall_time().is_zero() {
            return Err(Trap::Interrupt.into());
        }
        match self.output.try_send(OutputChunk { stdout, bytes }) {
            Ok(()) => Ok(()),
            Err(mpsc::error::TrySendError::Closed(_)) => {
                Err(wasmtime::Error::new(self.take_output_error()))
            }
            Err(mpsc::error::TrySendError::Full(chunk)) => {
                let context = self.fs.host_context();
                let remaining = self.remaining_wall_time();
                self.host_runtime.block_on(async {
                    let mut cancelled = std::pin::pin!(context.cancelled());
                    let mut send =
                        std::pin::pin!(tokio::time::timeout(remaining, self.output.send(chunk)));
                    std::future::poll_fn(|cx| {
                        if cancelled.as_mut().poll(cx).is_ready() {
                            return std::task::Poll::Ready(Err(Trap::Interrupt.into()));
                        }
                        match send.as_mut().poll(cx) {
                            std::task::Poll::Ready(Ok(Ok(()))) => std::task::Poll::Ready(Ok(())),
                            std::task::Poll::Ready(Ok(Err(_))) => std::task::Poll::Ready(Err(
                                wasmtime::Error::new(self.take_output_error()),
                            )),
                            std::task::Poll::Ready(Err(_)) => {
                                std::task::Poll::Ready(Err(Trap::Interrupt.into()))
                            }
                            std::task::Poll::Pending => std::task::Poll::Pending,
                        }
                    })
                    .await
                })
            }
        }
    }

    fn flush_output(&mut self) -> wasmtime::Result<()> {
        if self.out_buf.is_empty() {
            return Ok(());
        }
        let stdout = self.out_buf_stdout;
        let bytes = std::mem::take(&mut self.out_buf);
        self.send_output_chunk(stdout, bytes)
    }

    fn flush_output_best_effort(&mut self) {
        if self.out_buf.is_empty() {
            return;
        }
        let stdout = self.out_buf_stdout;
        let bytes = std::mem::take(&mut self.out_buf);
        let _ = self.output.try_send(OutputChunk { stdout, bytes });
    }

    fn finish_files(&mut self, commit: bool) -> wasmtime::Result<()> {
        let mut failure = None;
        for (_, file) in std::mem::take(&mut self.fds) {
            let result = if commit && !self.fs.is_cancelled() {
                self.block_on(self.fs.close(file.handle))
            } else {
                self.block_on(self.fs.abort(file.handle))
            };
            if let Err(err) = result {
                failure.get_or_insert(err);
            }
        }
        failure.map_or(Ok(()), |err| Err(wasmtime::Error::new(err)))
    }
}

impl Drop for HostState {
    fn drop(&mut self) {
        // Cancel all deferred callback contexts first, then abort any staged
        // files from an unsuccessful execution.
        self.deferred.clear();
        let _ = self.finish_files(false);
    }
}

struct HostCallTimeout;

struct CancelOnDrop(HostContext);
impl Drop for CancelOnDrop {
    fn drop(&mut self) {
        self.0.cancel();
    }
}

fn child_host_context(state: &HostState) -> HostContext {
    // Preserve time for the guest to catch/render host errors before the outer
    // command expires. This shorter deadline is visible to the callback too.
    let headroom = (EPOCH_TICK * 10).min(state.wall_time / 4);
    let remaining = state.remaining_wall_time().saturating_sub(headroom);
    let deadline = Instant::now()
        .checked_add(remaining)
        .unwrap_or_else(Instant::now);
    state.fs.host_context().child(deadline)
}

async fn race_context_timeout<F, T>(context: &HostContext, future: F) -> Result<T, HostCallTimeout>
where
    F: Future<Output = T>,
{
    if context.is_cancelled() {
        return Err(HostCallTimeout);
    }
    let mut future = std::pin::pin!(future);
    let mut cancelled = std::pin::pin!(context.cancelled());
    std::future::poll_fn(|cx| {
        if context.is_cancelled() {
            return Poll::Ready(Err(HostCallTimeout));
        }
        if let Poll::Ready(value) = future.as_mut().poll(cx) {
            return Poll::Ready(if context.is_cancelled() {
                Err(HostCallTimeout)
            } else {
                Ok(value)
            });
        }
        if cancelled.as_mut().poll(cx).is_ready() {
            Poll::Ready(Err(HostCallTimeout))
        } else {
            Poll::Pending
        }
    })
    .await
}

#[derive(Clone)]
struct OpenFile {
    handle: FileHandle,
    position: u64,
}

struct WasmLimiter {
    max_memory_bytes: usize,
    peak_memory_bytes: Arc<AtomicUsize>,
    fs: Fs,
    limit_exceeded: bool,
}

fn capture_output(
    caller: &mut Caller<'_, HostState>,
    memory: &Memory,
    ptr: i32,
    len: i32,
    stdout: bool,
) -> wasmtime::Result<i32> {
    let len = usize_len(len)?;
    let ptr = ptr_usize(ptr)?;
    let end = ptr
        .checked_add(len)
        .ok_or_else(|| wasmtime::Error::msg("invalid output range"))?;
    if end > memory.data_size(&*caller) {
        return Err(wasmtime::Error::msg("output range exceeds guest memory"));
    }
    if len == 0 {
        return Ok(0);
    }
    if !caller.data().out_buf.is_empty() && caller.data().out_buf_stdout != stdout {
        caller.data_mut().flush_output()?;
    }
    let data = &memory.data(&*caller)[ptr..end];
    if caller.data().out_buf.is_empty() && data.len() >= OUTPUT_CHUNK_BYTES {
        let owned = data.to_vec();
        for chunk in owned.chunks(OUTPUT_CHUNK_BYTES) {
            caller.data().send_output_chunk(stdout, chunk.to_vec())?;
        }
    } else {
        let owned = data.to_vec();
        let state = caller.data_mut();
        state.out_buf_stdout = stdout;
        if state.out_buf.len() + owned.len() >= OUTPUT_CHUNK_BYTES {
            let mut combined = std::mem::take(&mut state.out_buf);
            combined.extend_from_slice(&owned);
            let mut offset = 0;
            while combined.len() - offset >= OUTPUT_CHUNK_BYTES {
                state.send_output_chunk(
                    stdout,
                    combined[offset..offset + OUTPUT_CHUNK_BYTES].to_vec(),
                )?;
                offset += OUTPUT_CHUNK_BYTES;
            }
            if offset < combined.len() {
                state.out_buf.extend_from_slice(&combined[offset..]);
            }
        } else {
            state.out_buf.extend_from_slice(&owned);
        }
    }
    Ok(i32::try_from(len).unwrap_or(i32::MAX))
}

/// Stops serialization before allocation exceeds the response budget.
fn bounded_json(value: &impl Serialize, cap: usize) -> serde_json::Result<Vec<u8>> {
    struct Writer {
        bytes: Vec<u8>,
        cap: usize,
    }
    impl std::io::Write for Writer {
        fn write(&mut self, data: &[u8]) -> std::io::Result<usize> {
            if data.len() > self.cap.saturating_sub(self.bytes.len()) {
                return Err(std::io::Error::other("host response exceeded limit"));
            }
            let needed = self.bytes.len() + data.len();
            if needed > self.bytes.capacity() {
                let capacity = needed
                    .max(self.bytes.capacity().saturating_mul(2))
                    .min(self.cap);
                self.bytes.reserve_exact(capacity - self.bytes.len());
            }
            self.bytes.extend_from_slice(data);
            Ok(data.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }
    let mut writer = Writer {
        bytes: Vec::new(),
        cap,
    };
    serde_json::to_writer(&mut writer, value)?;
    Ok(writer.bytes)
}

impl WasmLimiter {
    fn new(max_memory_bytes: usize, peak_memory_bytes: Arc<AtomicUsize>, fs: Fs) -> Self {
        Self {
            max_memory_bytes,
            peak_memory_bytes,
            fs,
            limit_exceeded: false,
        }
    }

    fn record_peak(&mut self, bytes: usize) {
        self.peak_memory_bytes.fetch_max(bytes, Ordering::Relaxed);
        self.fs.record_peak_wasm_memory(bytes);
    }

    fn peak(&self) -> usize {
        self.peak_memory_bytes.load(Ordering::Relaxed)
    }
}

impl ResourceLimiter for WasmLimiter {
    fn memory_growing(
        &mut self,
        _current: usize,
        desired: usize,
        _maximum: Option<usize>,
    ) -> wasmtime::Result<bool> {
        if desired > self.max_memory_bytes {
            self.limit_exceeded = true;
            Err(wasmtime::Error::msg(
                "tinysandbox wasm memory limit exceeded",
            ))
        } else {
            self.record_peak(desired);
            Ok(true)
        }
    }

    fn table_growing(
        &mut self,
        _current: usize,
        desired: usize,
        maximum: Option<usize>,
    ) -> wasmtime::Result<bool> {
        Ok(maximum.is_none_or(|max| desired <= max))
    }

    fn memories(&self) -> usize {
        1
    }
}

fn stage_response(state: &mut HostState, response: &HostResponse) {
    let cap = state.host_response_bytes;
    let bytes = bounded_json(response, cap).unwrap_or_else(|_| {
        bounded_json(
            &HostResponse::error(HostCallError {
                code: "E2BIG",
                message: format!("host response exceeded limit of {cap} bytes"),
            }),
            cap,
        )
        .unwrap_or_default()
    });
    state.response = bytes;
}

fn define_tinysandbox_imports(linker: &mut Linker<HostState>) -> wasmtime::Result<()> {
    linker.func_wrap(
        "tinysandbox",
        "should_interrupt",
        |mut caller: Caller<'_, HostState>| -> i32 {
            if caller.data().fs.is_cancelled() || caller.data().remaining_wall_time().is_zero() {
                caller.data_mut().timed_out = true;
                1
            } else {
                0
            }
        },
    )?;
    linker.func_wrap(
        "tinysandbox",
        "host_call",
        |mut caller: Caller<'_, HostState>,
         op_ptr: i32,
         op_len: i32,
         json_ptr: i32,
         json_len: i32,
         call_id: i32|
         -> wasmtime::Result<i32> {
            if caller.data().fs.is_cancelled() || caller.data().remaining_wall_time().is_zero() {
                return Err(Trap::Interrupt.into());
            }
            caller.data_mut().flush_output()?;
            let memory = memory(&mut caller)?;
            let op = read_utf8(&caller, &memory, op_ptr, op_len)?;
            let input = read_utf8(&caller, &memory, json_ptr, json_len)?;
            let args: Value = match serde_json::from_str(&input) {
                Ok(args) => args,
                Err(err) => {
                    stage_response(
                        caller.data_mut(),
                        &HostResponse::error(HostCallError::invalid_json(err)),
                    );
                    return Ok(HOST_INLINE);
                }
            };
            match dispatch_host_call(caller.data_mut(), &op, args, call_id) {
                HostCallDispatch::Inline(response) => {
                    stage_response(caller.data_mut(), &response);
                    Ok(HOST_INLINE)
                }
                HostCallDispatch::Deferred(future) => {
                    caller
                        .data_mut()
                        .deferred
                        .push(PendingDeferred { call_id, future });
                    Ok(HOST_DEFERRED)
                }
            }
        },
    )?;
    linker.func_wrap(
        "tinysandbox",
        "host_response_len",
        |caller: Caller<'_, HostState>| -> i32 {
            i32::try_from(caller.data().response.len()).unwrap_or(i32::MAX)
        },
    )?;
    linker.func_wrap(
        "tinysandbox",
        "host_response_read",
        |mut caller: Caller<'_, HostState>, ptr: i32, len: i32| -> wasmtime::Result<i32> {
            let memory = memory(&mut caller)?;
            let len = usize_len(len)?;
            let ptr = ptr_usize(ptr)?;
            let data = std::mem::take(&mut caller.data_mut().response);
            let n = data.len().min(len);
            memory.write(&mut caller, ptr, &data[..n])?;
            Ok(i32::try_from(n).unwrap_or(i32::MAX))
        },
    )?;
    linker.func_wrap(
        "tinysandbox",
        "write_stdout",
        |mut caller: Caller<'_, HostState>, ptr: i32, len: i32| -> wasmtime::Result<i32> {
            let memory = memory(&mut caller)?;
            capture_output(&mut caller, &memory, ptr, len, true)
        },
    )?;
    linker.func_wrap(
        "tinysandbox",
        "write_stderr",
        |mut caller: Caller<'_, HostState>, ptr: i32, len: i32| -> wasmtime::Result<i32> {
            let memory = memory(&mut caller)?;
            capture_output(&mut caller, &memory, ptr, len, false)
        },
    )?;
    Ok(())
}

fn define_wasi_imports(linker: &mut Linker<HostState>) -> wasmtime::Result<()> {
    linker.func_wrap("wasi_snapshot_preview1", "fd_write", wasi_fd_write)?;
    linker.func_wrap(
        "wasi_snapshot_preview1",
        "fd_close",
        |_caller: Caller<'_, HostState>, _fd: i32| -> i32 { WASI_ERRNO_SUCCESS },
    )?;
    linker.func_wrap(
        "wasi_snapshot_preview1",
        "fd_seek",
        |_caller: Caller<'_, HostState>,
         _fd: i32,
         _offset: i64,
         _whence: i32,
         _new_offset: i32|
         -> i32 { WASI_ERRNO_BADF },
    )?;
    linker.func_wrap(
        "wasi_snapshot_preview1",
        "fd_fdstat_get",
        |_caller: Caller<'_, HostState>, _fd: i32, _stat: i32| -> i32 { WASI_ERRNO_BADF },
    )?;
    linker.func_wrap(
        "wasi_snapshot_preview1",
        "clock_time_get",
        wasi_clock_time_get,
    )?;
    Ok(())
}

const WASI_ERRNO_SUCCESS: i32 = 0;
const WASI_ERRNO_BADF: i32 = 8;
const WASI_ERRNO_INVAL: i32 = 28;

fn wasi_fd_write(
    mut caller: Caller<'_, HostState>,
    fd: i32,
    iovs: i32,
    iovs_len: i32,
    nwritten: i32,
) -> wasmtime::Result<i32> {
    let memory = memory(&mut caller)?;
    if !matches!(fd, 1 | 2) {
        return Ok(WASI_ERRNO_BADF);
    }
    let mut total = 0_u32;
    for index in 0..usize_len(iovs_len)? {
        let base = ptr_usize(iovs)? + index * 8;
        let ptr = read_u32(&caller, &memory, base)? as i32;
        let len = read_u32(&caller, &memory, base + 4)? as i32;
        let captured = capture_output(&mut caller, &memory, ptr, len, fd == 1)?;
        total = total.saturating_add(captured as u32);
    }
    write_u32(&mut caller, &memory, nwritten, total)?;
    Ok(WASI_ERRNO_SUCCESS)
}

fn wasi_clock_time_get(
    mut caller: Caller<'_, HostState>,
    clock_id: i32,
    _precision: i64,
    result: i32,
) -> wasmtime::Result<i32> {
    let nanos = match clock_id {
        0 => SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos(),
        1 => caller.data().started.elapsed().as_nanos(),
        _ => return Ok(WASI_ERRNO_INVAL),
    };
    let memory = memory(&mut caller)?;
    memory.write(
        &mut caller,
        ptr_usize(result)?,
        &(nanos as u64).to_le_bytes(),
    )?;
    Ok(WASI_ERRNO_SUCCESS)
}

#[derive(Serialize)]
struct HostResponse {
    #[serde(skip_serializing_if = "Option::is_none")]
    value: Option<Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    error: Option<Value>,
}

impl HostResponse {
    fn value(value: Value) -> Self {
        Self {
            value: Some(value),
            error: None,
        }
    }

    fn error(error: impl Serialize) -> Self {
        Self {
            value: None,
            error: Some(serde_json::to_value(error).expect("host errors serialize")),
        }
    }
}

#[derive(Serialize)]
struct HostCallError {
    code: &'static str,
    message: String,
}

impl HostCallError {
    fn invalid_json(error: serde_json::Error) -> Self {
        Self {
            code: "EINVAL",
            message: format!("invalid host call JSON: {error}"),
        }
    }
}

#[derive(Serialize)]
struct HostErrorPayload {
    message: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    code: Option<String>,
}

impl From<HostError> for HostErrorPayload {
    fn from(error: HostError) -> Self {
        Self {
            message: error.message,
            code: error.code,
        }
    }
}

#[derive(Serialize)]
struct NodeError {
    code: &'static str,
    errno: i32,
    message: &'static str,
    syscall: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    path: Option<String>,
}

enum HostCallDispatch {
    Inline(HostResponse),
    Deferred(DeferredFuture),
}

fn dispatch_host_call(
    state: &mut HostState,
    op: &str,
    args: Value,
    call_id: i32,
) -> HostCallDispatch {
    if op == "global" {
        dispatch_js_global(state, &args, call_id)
    } else if op == "fetch" {
        dispatch_fetch(state, &args, call_id)
    } else if call_id >= 0 {
        dispatch_fs_deferred(state, op, &args)
    } else {
        let host_runtime = state.host_runtime.clone();
        match host_runtime.block_on(handle_fs_call_inline(state, op, &args)) {
            Ok(value) => HostCallDispatch::Inline(HostResponse::value(value)),
            Err(err) => HostCallDispatch::Inline(HostResponse::error(err)),
        }
    }
}

#[derive(Deserialize)]
struct FetchHostRequest {
    url: String,
    method: String,
    headers: Vec<(String, String)>,
    body: Option<String>,
}

#[derive(Serialize)]
struct FetchHostResponse {
    status: u16,
    headers: Vec<(String, String)>,
    body: String,
}

fn dispatch_fetch(state: &HostState, args: &Value, call_id: i32) -> HostCallDispatch {
    if call_id < 0 {
        return HostCallDispatch::Inline(HostResponse::error(HostErrorPayload::from(
            HostError::new("fetch exceeded the concurrent host call limit"),
        )));
    }
    let Some(fetch) = state.fetch.clone() else {
        return HostCallDispatch::Inline(HostResponse::error(HostErrorPayload::from(
            HostError::new("network is not available in this sandbox: no fetch handler registered"),
        )));
    };
    let payload: FetchHostRequest = match serde_json::from_value(args.clone()) {
        Ok(payload) => payload,
        Err(err) => {
            return HostCallDispatch::Inline(HostResponse::error(HostErrorPayload::from(
                HostError::new(format!("invalid fetch request: {err}")),
            )));
        }
    };
    let body = match payload
        .body
        .as_deref()
        .map(|body| {
            BASE64_STANDARD
                .decode(body)
                .map_err(|_| HostError::new("invalid fetch request body encoding"))
        })
        .transpose()
    {
        Ok(body) => body,
        Err(err) => {
            return HostCallDispatch::Inline(HostResponse::error(HostErrorPayload::from(err)));
        }
    };
    let request = FetchRequest {
        url: payload.url,
        method: payload.method,
        headers: payload.headers,
        body,
    };
    let fetch_response_bytes = state.fetch_response_bytes;
    let host_response_bytes = state.host_response_bytes;
    let context = child_host_context(state);
    let guard = CancelOnDrop(context.clone());
    let future = fetch.fetch_with_context(request, context.clone());
    HostCallDispatch::Deferred(Box::pin(async move {
        let _guard = guard;
        let result = race_context_timeout(&context, future).await;
        drop(_guard);
        let response = match result {
            Ok(Ok(response)) => {
                if response.body.len() > fetch_response_bytes {
                    HostResponse::error(HostErrorPayload::from(HostError::new(format!(
                        "fetch response body exceeded limit of {fetch_response_bytes} bytes"
                    ))))
                } else if response.body.len() > host_response_bytes.saturating_sub(128) / 4 * 3 {
                    HostResponse::error(HostErrorPayload::from(
                        HostError::new(format!(
                            "host response exceeded limit of {host_response_bytes} bytes"
                        ))
                        .with_code("E2BIG"),
                    ))
                } else {
                    match fetch_response_json(response) {
                        Ok(value) => HostResponse::value(value),
                        Err(err) => HostResponse::error(HostErrorPayload::from(HostError::new(
                            err.to_string(),
                        ))),
                    }
                }
            }
            Ok(Err(err)) => HostResponse::error(HostErrorPayload::from(err)),
            Err(HostCallTimeout) => {
                HostResponse::error(HostErrorPayload::from(HostError::new("fetch timed out")))
            }
        };
        DeferredOutcome::Response(response)
    }))
}

fn fetch_response_json(response: FetchResponse) -> serde_json::Result<Value> {
    serde_json::to_value(FetchHostResponse {
        status: response.status,
        headers: response.headers,
        body: base64_encode(&response.body),
    })
}

fn dispatch_js_global(state: &HostState, args: &Value, call_id: i32) -> HostCallDispatch {
    let Some(name) = args.get("name").and_then(Value::as_str) else {
        return HostCallDispatch::Inline(HostResponse::error(HostErrorPayload::from(
            HostError::new("global host call requires a string name"),
        )));
    };
    let Some(global) = state.globals.get(name).cloned() else {
        return HostCallDispatch::Inline(HostResponse::error(HostErrorPayload::from(
            HostError::new(format!("unknown global '{name}'")),
        )));
    };
    if call_id < 0 {
        return HostCallDispatch::Inline(HostResponse::error(HostErrorPayload::from(
            HostError::new(format!(
                "global '{name}' exceeded the concurrent host call limit"
            )),
        )));
    }
    let payload = args.get("args").cloned().unwrap_or(Value::Null);
    let name_owned = name.to_owned();
    let context = child_host_context(state);
    let guard = CancelOnDrop(context.clone());
    let future = global.call_with_context(payload, context.clone());
    HostCallDispatch::Deferred(Box::pin(async move {
        let _guard = guard;
        let result = race_context_timeout(&context, future).await;
        drop(_guard);
        let response = match result {
            Ok(Ok(value)) => HostResponse::value(value),
            Ok(Err(err)) => HostResponse::error(HostErrorPayload::from(err)),
            Err(HostCallTimeout) => HostResponse::error(HostErrorPayload::from(HostError::new(
                format!("global '{name_owned}' timed out"),
            ))),
        };
        DeferredOutcome::Response(response)
    }))
}

fn dispatch_fs_deferred(state: &mut HostState, op: &str, args: &Value) -> HostCallDispatch {
    match op {
        "open" => {
            if state.fds.len() + state.opening_fds >= state.max_open_files
                || state.next_fd == i32::MAX
            {
                return HostCallDispatch::Inline(HostResponse::error(node_error(
                    VfsError::new(Errno::ENOSPC),
                    "open",
                    None,
                )));
            }
            let path = match string_arg(args, "path") {
                Ok(path) => path,
                Err(err) => return HostCallDispatch::Inline(HostResponse::error(err)),
            };
            let flags = match string_arg(args, "flags") {
                Ok(flags) => flags,
                Err(err) => return HostCallDispatch::Inline(HostResponse::error(err)),
            };
            let mode = match open_mode(&flags) {
                Ok(mode) => mode,
                Err(err) => {
                    return HostCallDispatch::Inline(HostResponse::error(node_error(
                        err,
                        "open",
                        Some(path),
                    )));
                }
            };
            state.opening_fds += 1;
            let fs = state.fs.clone();
            HostCallDispatch::Deferred(Box::pin(async move {
                let result = fs.open(&path, mode).await;
                DeferredOutcome::Opened { path, result }
            }))
        }
        "read" => {
            let fd = match i32_arg(args, "fd") {
                Ok(fd) => fd,
                Err(err) => return HostCallDispatch::Inline(HostResponse::error(err)),
            };
            let offset = match u64_arg(args, "position") {
                Ok(offset) => offset,
                Err(err) => return HostCallDispatch::Inline(HostResponse::error(err)),
            };
            let len = match usize_arg(args, "length") {
                Ok(len) => len,
                Err(err) => return HostCallDispatch::Inline(HostResponse::error(err)),
            };
            let Some(file) = state.fds.get(&fd).cloned() else {
                return HostCallDispatch::Inline(HostResponse::error(node_error(
                    VfsError::new(Errno::EBADF),
                    "read",
                    None,
                )));
            };
            let read_offset = offset.unwrap_or(file.position);
            let len = len.min(MAX_HOST_READ_BYTES).min(state.host_read_bytes());
            let advance_fd = offset.is_none().then_some((fd, file.position));
            let fs = state.fs.clone();
            HostCallDispatch::Deferred(Box::pin(async move {
                let result = fs.read_at(file.handle, read_offset, vec![0; len]).await;
                DeferredOutcome::Read { advance_fd, result }
            }))
        }
        "write" => {
            let fd = match i32_arg(args, "fd") {
                Ok(fd) => fd,
                Err(err) => return HostCallDispatch::Inline(HostResponse::error(err)),
            };
            let data = match bytes_arg(args, "data") {
                Ok(data) => data,
                Err(err) => return HostCallDispatch::Inline(HostResponse::error(err)),
            };
            let offset = match u64_arg(args, "position") {
                Ok(offset) => offset,
                Err(err) => return HostCallDispatch::Inline(HostResponse::error(err)),
            };
            let Some(file) = state.fds.get(&fd).cloned() else {
                return HostCallDispatch::Inline(HostResponse::error(node_error(
                    VfsError::new(Errno::EBADF),
                    "write",
                    None,
                )));
            };
            let write_offset = offset.unwrap_or(file.position);
            let advance_fd = offset.is_none().then_some((fd, file.position));
            let fs = state.fs.clone();
            HostCallDispatch::Deferred(Box::pin(async move {
                let result = fs.write_at(file.handle, write_offset, data).await;
                DeferredOutcome::Write { advance_fd, result }
            }))
        }
        "ftruncate" => {
            let fd = match i32_arg(args, "fd") {
                Ok(fd) => fd,
                Err(err) => return HostCallDispatch::Inline(HostResponse::error(err)),
            };
            let len = match u64_arg(args, "len") {
                Ok(len) => len.unwrap_or(0),
                Err(err) => return HostCallDispatch::Inline(HostResponse::error(err)),
            };
            let Some(file) = state.fds.get(&fd).cloned() else {
                return HostCallDispatch::Inline(HostResponse::error(node_error(
                    VfsError::new(Errno::EBADF),
                    "ftruncate",
                    None,
                )));
            };
            let fs = state.fs.clone();
            HostCallDispatch::Deferred(Box::pin(async move {
                let response = match fs.truncate(file.handle, len).await {
                    Ok(()) => HostResponse::value(Value::Null),
                    Err(err) => HostResponse::error(node_error(err, "ftruncate", None)),
                };
                DeferredOutcome::Response(response)
            }))
        }
        "close" => {
            let fd = match i32_arg(args, "fd") {
                Ok(fd) => fd,
                Err(err) => return HostCallDispatch::Inline(HostResponse::error(err)),
            };
            let Some(file) = state.fds.remove(&fd) else {
                return HostCallDispatch::Inline(HostResponse::error(node_error(
                    VfsError::new(Errno::EBADF),
                    "close",
                    None,
                )));
            };
            let fs = state.fs.clone();
            HostCallDispatch::Deferred(Box::pin(async move {
                let response = match fs.close(file.handle).await {
                    Ok(()) => HostResponse::value(Value::Null),
                    Err(err) => HostResponse::error(node_error(err, "close", None)),
                };
                DeferredOutcome::Response(response)
            }))
        }
        _ => {
            let fs = state.fs.clone();
            let op_owned = op.to_owned();
            let args_owned = args.clone();
            let host_read_bytes = state.host_read_bytes();
            let host_input_bytes = state.host_input_bytes;
            HostCallDispatch::Deferred(Box::pin(async move {
                let response = match handle_fs_stateless(
                    &fs,
                    &op_owned,
                    &args_owned,
                    host_read_bytes,
                    host_input_bytes,
                )
                .await
                {
                    Ok(value) => HostResponse::value(value),
                    Err(err) => HostResponse::error(err),
                };
                DeferredOutcome::Response(response)
            }))
        }
    }
}

async fn handle_fs_call_inline(
    state: &mut HostState,
    op: &str,
    args: &Value,
) -> Result<Value, NodeError> {
    match op {
        "open" => {
            if state.fds.len() + state.opening_fds >= state.max_open_files
                || state.next_fd == i32::MAX
            {
                return Err(node_error(VfsError::new(Errno::ENOSPC), "open", None));
            }
            let path = string_arg(args, "path")?;
            let flags = string_arg(args, "flags")?;
            let mode =
                open_mode(&flags).map_err(|err| node_error(err, "open", Some(path.clone())))?;
            let handle = state
                .fs
                .open(&path, mode)
                .await
                .map_err(|err| node_error(err, "open", Some(path.clone())))?;
            let fd = state.next_fd;
            state.next_fd += 1;
            state.fds.insert(
                fd,
                OpenFile {
                    handle,
                    position: 0,
                },
            );
            Ok(json!(fd))
        }
        "read" => {
            let fd = i32_arg(args, "fd")?;
            let offset = u64_arg(args, "position")?;
            let len = usize_arg(args, "length")?;
            let file = state
                .fds
                .get(&fd)
                .cloned()
                .ok_or_else(|| node_error(VfsError::new(Errno::EBADF), "read", None))?;
            let read_offset = offset.unwrap_or(file.position);
            // File identity belongs to the open handle, regardless of what
            // currently occupies its original path. Short reads are valid.
            let len = len.min(MAX_HOST_READ_BYTES).min(state.host_read_bytes());
            let (mut data, n) = state
                .fs
                .read_at(file.handle, read_offset, vec![0; len])
                .await
                .map_err(|err| node_error(err, "read", None))?;
            data.truncate(n);
            if offset.is_none() {
                state.fds.get_mut(&fd).expect("fd was validated").position =
                    file.position.saturating_add(n as u64);
            }
            Ok(json!({ "bytesRead": n, "data": base64_encode(&data) }))
        }
        "write" => {
            let fd = i32_arg(args, "fd")?;
            let data = bytes_arg(args, "data")?;
            let offset = u64_arg(args, "position")?;
            let file = state
                .fds
                .get(&fd)
                .cloned()
                .ok_or_else(|| node_error(VfsError::new(Errno::EBADF), "write", None))?;
            let write_offset = offset.unwrap_or(file.position);
            let n = state
                .fs
                .write_at(file.handle, write_offset, data)
                .await
                .map_err(|err| node_error(err, "write", None))?;
            if offset.is_none() {
                state.fds.get_mut(&fd).expect("fd was validated").position =
                    file.position.saturating_add(n as u64);
            }
            Ok(json!(n))
        }
        "ftruncate" => {
            let fd = i32_arg(args, "fd")?;
            let len = u64_arg(args, "len")?.unwrap_or(0);
            let file = state
                .fds
                .get(&fd)
                .cloned()
                .ok_or_else(|| node_error(VfsError::new(Errno::EBADF), "ftruncate", None))?;
            state
                .fs
                .truncate(file.handle, len)
                .await
                .map_err(|err| node_error(err, "ftruncate", None))?;
            Ok(Value::Null)
        }
        "close" => {
            let fd = i32_arg(args, "fd")?;
            let file = state
                .fds
                .remove(&fd)
                .ok_or_else(|| node_error(VfsError::new(Errno::EBADF), "close", None))?;
            state
                .fs
                .close(file.handle)
                .await
                .map_err(|err| node_error(err, "close", None))?;
            Ok(Value::Null)
        }
        _ => {
            handle_fs_stateless(
                &state.fs,
                op,
                args,
                state.host_read_bytes(),
                state.host_input_bytes,
            )
            .await
        }
    }
}

async fn handle_fs_stateless(
    fs: &Fs,
    op: &str,
    args: &Value,
    host_read_bytes: usize,
    host_input_bytes: usize,
) -> Result<Value, NodeError> {
    match op {
        "readFile" => {
            let path = string_arg(args, "path")?;
            let data = fs
                .read_file_bounded(&path, host_read_bytes)
                .await
                .map_err(|err| node_error(err, "open", Some(path.clone())))?;
            Ok(json!(base64_encode(&data)))
        }
        "writeFile" => {
            let path = string_arg(args, "path")?;
            let data = bytes_arg(args, "data")?;
            fs.write_file(&path, &data, false)
                .await
                .map_err(|err| node_error(err, "open", Some(path)))?;
            Ok(Value::Null)
        }
        "appendFile" => {
            let path = string_arg(args, "path")?;
            let data = bytes_arg(args, "data")?;
            fs.write_file(&path, &data, true)
                .await
                .map_err(|err| node_error(err, "open", Some(path)))?;
            Ok(Value::Null)
        }
        "mkdir" => {
            let path = string_arg(args, "path")?;
            if bool_arg(args, "recursive") {
                mkdir_recursive(fs, &path).await?;
            } else {
                fs.mkdir(&path)
                    .await
                    .map_err(|err| node_error(err, "mkdir", Some(path)))?;
            }
            Ok(Value::Null)
        }
        "readdir" => {
            let path = string_arg(args, "path")?;
            let entries = fs
                .readdir(&path)
                .await
                .map_err(|err| node_error(err, "scandir", Some(path)))?;
            if bool_arg(args, "withFileTypes") {
                Ok(json!(
                    entries
                        .into_iter()
                        .map(|entry| json!({
                            "name": entry.name,
                            "isFile": entry.metadata.file_type == FileType::File,
                            "isDirectory": entry.metadata.file_type == FileType::Directory,
                        }))
                        .collect::<Vec<_>>()
                ))
            } else {
                Ok(json!(
                    entries
                        .into_iter()
                        .map(|entry| entry.name)
                        .collect::<Vec<_>>()
                ))
            }
        }
        "stat" => {
            let path = string_arg(args, "path")?;
            let metadata = fs
                .stat(&path)
                .await
                .map_err(|err| node_error(err, "stat", Some(path)))?;
            Ok(metadata_json(metadata))
        }
        "rename" => {
            let from = string_arg(args, "from")?;
            let to = string_arg(args, "to")?;
            fs.rename(&from, &to)
                .await
                .map_err(|err| node_error(err, "rename", Some(from)))?;
            Ok(Value::Null)
        }
        "rm" => {
            let path = string_arg(args, "path")?;
            match remove_path(fs, &path, bool_arg(args, "recursive")).await {
                Ok(()) => Ok(Value::Null),
                Err(err) if err.code == "ENOENT" && bool_arg(args, "force") => Ok(Value::Null),
                Err(err) => Err(err),
            }
        }
        "unlink" => {
            let path = string_arg(args, "path")?;
            fs.unlink(&path)
                .await
                .map_err(|err| node_error(err, "unlink", Some(path)))?;
            Ok(Value::Null)
        }
        "rmdir" => {
            let path = string_arg(args, "path")?;
            if bool_arg(args, "recursive") {
                remove_path(fs, &path, true).await?;
            } else {
                fs.rmdir(&path)
                    .await
                    .map_err(|err| node_error(err, "rmdir", Some(path)))?;
            }
            Ok(Value::Null)
        }
        "exists" => {
            let path = string_arg(args, "path")?;
            Ok(json!(fs.stat(&path).await.is_ok()))
        }
        "copyFile" => {
            let src = string_arg(args, "src")?;
            let dest = string_arg(args, "dest")?;
            copy_file_streaming(fs, &src, &dest, host_input_bytes).await?;
            Ok(Value::Null)
        }
        _ => Err(node_error(
            VfsError::new(Errno::EINVAL),
            "tinysandbox",
            None,
        )),
    }
}

async fn copy_file_streaming(
    fs: &Fs,
    src: &str,
    dest: &str,
    max_bytes: usize,
) -> Result<(), NodeError> {
    let src_resolved = fs.resolve(src);
    let dest_resolved = fs.resolve(dest);
    let meta = fs
        .stat(src)
        .await
        .map_err(|err| node_error(err, "copyfile", Some(src.to_owned())))?;
    if meta.file_type == FileType::Directory {
        return Err(node_error(
            VfsError::new(Errno::EISDIR),
            "copyfile",
            Some(src.to_owned()),
        ));
    }
    if meta.len > max_bytes as u64 {
        return Err(node_error(
            VfsError::new(Errno::EFBIG),
            "copyfile",
            Some(src.to_owned()),
        ));
    }
    if src_resolved == dest_resolved {
        let src_handle = fs
            .open(src, OpenMode::read_only())
            .await
            .map_err(|err| node_error(err, "copyfile", Some(src.to_owned())))?;
        let dest_check = fs.open(dest, OpenMode::write_only()).await;
        let _ = fs.close(src_handle).await;
        let dest_handle =
            dest_check.map_err(|err| node_error(err, "copyfile", Some(dest.to_owned())))?;
        fs.close(dest_handle)
            .await
            .map_err(|err| node_error(err, "copyfile", Some(dest.to_owned())))?;
        return Ok(());
    }
    let src_handle = fs
        .open(src, OpenMode::read_only())
        .await
        .map_err(|err| node_error(err, "copyfile", Some(src.to_owned())))?;
    let dest_handle = match fs
        .open(dest, OpenMode::write_only().create().truncate())
        .await
    {
        Ok(handle) => handle,
        Err(err) => {
            let _ = fs.close(src_handle).await;
            return Err(node_error(err, "copyfile", Some(dest.to_owned())));
        }
    };
    let copy_result: Result<(), NodeError> = async {
        let mut offset = 0_u64;
        let mut read_buf = vec![0_u8; COPY_CHUNK_BYTES];
        loop {
            fs.checkpoint()
                .await
                .map_err(|err| node_error(err, "copyfile", Some(src.to_owned())))?;
            let (buf, n) = fs
                .read_at(src_handle, offset, read_buf)
                .await
                .map_err(|err| node_error(err, "copyfile", Some(src.to_owned())))?;
            if n == 0 {
                break;
            }
            let next_end = offset.saturating_add(n as u64);
            if next_end > max_bytes as u64 {
                return Err(node_error(
                    VfsError::new(Errno::EFBIG),
                    "copyfile",
                    Some(src.to_owned()),
                ));
            }
            let mut written = 0;
            while written < n {
                fs.checkpoint()
                    .await
                    .map_err(|err| node_error(err, "copyfile", Some(dest.to_owned())))?;
                let count = fs
                    .write_at(
                        dest_handle,
                        offset.saturating_add(written as u64),
                        buf[written..n].to_vec(),
                    )
                    .await
                    .map_err(|err| node_error(err, "copyfile", Some(dest.to_owned())))?;
                if count == 0 {
                    return Err(node_error(
                        VfsError::new(Errno::ENOSPC),
                        "copyfile",
                        Some(dest.to_owned()),
                    ));
                }
                written += count;
            }
            offset = next_end;
            read_buf = buf;
        }
        Ok(())
    }
    .await;
    let src_close = fs.close(src_handle).await;
    if copy_result.is_err() {
        let _ = fs.abort(dest_handle).await;
        return copy_result;
    }
    fs.close(dest_handle)
        .await
        .map_err(|err| node_error(err, "copyfile", Some(dest.to_owned())))?;
    src_close.map_err(|err| node_error(err, "copyfile", Some(src.to_owned())))
}

async fn mkdir_recursive(fs: &Fs, path: &str) -> Result<(), NodeError> {
    let resolved = fs.resolve(path);
    if resolved == "/" {
        return Ok(());
    }
    let mut current = String::new();
    for part in resolved.trim_start_matches('/').split('/') {
        fs.checkpoint()
            .await
            .map_err(|err| node_error(err, "mkdir", Some(path.to_owned())))?;
        current.push('/');
        current.push_str(part);
        match fs.mkdir(&current).await {
            Ok(()) => {}
            Err(err) if err.errno() == Errno::EEXIST => match fs.stat(&current).await {
                Ok(metadata) if metadata.file_type == FileType::Directory => {}
                Ok(_) => return Err(node_error(err, "mkdir", Some(path.to_owned()))),
                Err(stat_err) => return Err(node_error(stat_err, "mkdir", Some(path.to_owned()))),
            },
            Err(err) => return Err(node_error(err, "mkdir", Some(path.to_owned()))),
        }
    }
    Ok(())
}

async fn remove_path(fs: &Fs, path: &str, recursive: bool) -> Result<(), NodeError> {
    fs.checkpoint()
        .await
        .map_err(|err| node_error(err, "rm", Some(path.to_owned())))?;
    let metadata = fs
        .stat(path)
        .await
        .map_err(|err| node_error(err, "rm", Some(path.to_owned())))?;
    if metadata.file_type != FileType::Directory {
        return fs
            .unlink(path)
            .await
            .map_err(|err| node_error(err, "unlink", Some(path.to_owned())));
    }
    if !recursive {
        return Err(node_error(
            VfsError::new(Errno::EISDIR),
            "rm",
            Some(path.to_owned()),
        ));
    }
    let mut stack = vec![(path.to_owned(), false)];
    while let Some((current, expanded)) = stack.pop() {
        fs.checkpoint()
            .await
            .map_err(|err| node_error(err, "rm", Some(current.clone())))?;
        if expanded {
            fs.rmdir(&current)
                .await
                .map_err(|err| node_error(err, "rmdir", Some(current)))?;
            continue;
        }
        let entries = fs
            .readdir(&current)
            .await
            .map_err(|err| node_error(err, "scandir", Some(current.clone())))?;
        stack.push((current.clone(), true));
        for entry in entries {
            let child = join_path(&current, &entry.name);
            if entry.metadata.file_type == FileType::Directory {
                stack.push((child, false));
            } else {
                fs.checkpoint()
                    .await
                    .map_err(|err| node_error(err, "unlink", Some(child.clone())))?;
                fs.unlink(&child)
                    .await
                    .map_err(|err| node_error(err, "unlink", Some(child)))?;
            }
        }
    }
    Ok(())
}

fn metadata_json(metadata: Metadata) -> Value {
    json!({
        "size": metadata.len,
        "isFile": metadata.file_type == FileType::File,
        "isDirectory": metadata.file_type == FileType::Directory,
    })
}

fn open_mode(flags: &str) -> Result<OpenMode, VfsError> {
    match flags {
        "r" => Ok(OpenMode::read_only()),
        "r+" => Ok(OpenMode::read_write()),
        "w" => Ok(OpenMode::write_only().create().truncate()),
        "wx" | "xw" => Ok(OpenMode::write_only().create_new().truncate()),
        "w+" => Ok(OpenMode::read_write().create().truncate()),
        "wx+" | "w+x" | "xw+" | "x+w" => Ok(OpenMode::read_write().create_new().truncate()),
        "a" => Ok(OpenMode::write_only().create().append()),
        "ax" | "xa" => Ok(OpenMode::write_only().create_new().append()),
        "a+" => Ok(OpenMode::read_write().create().append()),
        "ax+" | "a+x" | "xa+" | "x+a" => Ok(OpenMode::read_write().create_new().append()),
        _ => Err(VfsError::new(Errno::EINVAL)),
    }
}

fn string_arg(args: &Value, name: &str) -> Result<String, NodeError> {
    args.get(name)
        .and_then(Value::as_str)
        .map(str::to_owned)
        .ok_or_else(|| node_error(VfsError::new(Errno::EINVAL), "tinysandbox", None))
}

fn bool_arg(args: &Value, name: &str) -> bool {
    args.get(name).and_then(Value::as_bool).unwrap_or(false)
}

fn i32_arg(args: &Value, name: &str) -> Result<i32, NodeError> {
    let value = args
        .get(name)
        .and_then(Value::as_i64)
        .ok_or_else(|| node_error(VfsError::new(Errno::EINVAL), "tinysandbox", None))?;
    i32::try_from(value).map_err(|_| node_error(VfsError::new(Errno::EINVAL), "tinysandbox", None))
}

fn usize_arg(args: &Value, name: &str) -> Result<usize, NodeError> {
    let value = args
        .get(name)
        .and_then(Value::as_u64)
        .ok_or_else(|| node_error(VfsError::new(Errno::EINVAL), "tinysandbox", None))?;
    usize::try_from(value)
        .map_err(|_| node_error(VfsError::new(Errno::EINVAL), "tinysandbox", None))
}

fn u64_arg(args: &Value, name: &str) -> Result<Option<u64>, NodeError> {
    match args.get(name) {
        Some(Value::Null) | None => Ok(None),
        Some(value) => value
            .as_u64()
            .map(Some)
            .ok_or_else(|| node_error(VfsError::new(Errno::EINVAL), "tinysandbox", None)),
    }
}

fn bytes_arg(args: &Value, name: &str) -> Result<Vec<u8>, NodeError> {
    let data = args
        .get(name)
        .and_then(Value::as_str)
        .ok_or_else(|| node_error(VfsError::new(Errno::EINVAL), "tinysandbox", None))?;
    BASE64_STANDARD
        .decode(data)
        .map_err(|_| node_error(VfsError::new(Errno::EINVAL), "tinysandbox", None))
}

fn base64_encode(data: &[u8]) -> String {
    BASE64_STANDARD.encode(data)
}

fn node_error(err: VfsError, syscall: &'static str, path: Option<String>) -> NodeError {
    let errno = err.errno();
    NodeError {
        code: errno.name(),
        errno: libuv_errno(errno),
        message: node_errno_message(errno),
        syscall,
        path,
    }
}

fn libuv_errno(errno: Errno) -> i32 {
    // Verified with Node v24.15.0 via process.binding('uv').UV_*.
    match errno {
        Errno::EBADF => -9,
        Errno::EBUSY => -16,
        Errno::EXDEV => -18,
        Errno::EACCES => -13,
        Errno::EEXIST => -17,
        Errno::EFBIG => -27,
        Errno::EIO => -5,
        Errno::EINVAL => -22,
        Errno::EISDIR => -21,
        Errno::ENOENT => -2,
        Errno::ENOSPC => -28,
        Errno::ENOTDIR => -20,
        Errno::ENOTEMPTY => -66,
    }
}

fn node_errno_message(errno: Errno) -> &'static str {
    match errno {
        Errno::EBADF => "bad file descriptor",
        Errno::EBUSY => "resource busy or locked",
        Errno::EXDEV => "cross-device link not permitted",
        Errno::EACCES => "permission denied",
        Errno::EEXIST => "file already exists",
        Errno::EFBIG => "file too large",
        Errno::EIO => "i/o error",
        Errno::EINVAL => "invalid argument",
        Errno::EISDIR => "illegal operation on a directory",
        Errno::ENOENT => "no such file or directory",
        Errno::ENOSPC => "no space left on device",
        Errno::ENOTDIR => "not a directory",
        Errno::ENOTEMPTY => "directory not empty",
    }
}

fn memory<T>(caller: &mut Caller<'_, T>) -> wasmtime::Result<Memory> {
    match caller.get_export("memory") {
        Some(Extern::Memory(memory)) => Ok(memory),
        _ => Err(wasmtime::Error::msg("guest memory export missing")),
    }
}

fn read_utf8<T>(
    caller: &Caller<'_, T>,
    memory: &Memory,
    ptr: i32,
    len: i32,
) -> wasmtime::Result<String> {
    String::from_utf8(read_bytes(caller, memory, ptr, len)?).map_err(wasmtime::Error::new)
}

fn read_bytes<T>(
    caller: &Caller<'_, T>,
    memory: &Memory,
    ptr: i32,
    len: i32,
) -> wasmtime::Result<Vec<u8>> {
    let ptr = ptr_usize(ptr)?;
    let len = usize_len(len)?;
    let end = ptr
        .checked_add(len)
        .ok_or_else(|| wasmtime::Error::msg("invalid guest range"))?;
    memory
        .data(caller)
        .get(ptr..end)
        .map(<[u8]>::to_vec)
        .ok_or_else(|| wasmtime::Error::msg("range exceeds guest memory"))
}

fn read_u32<T>(caller: &Caller<'_, T>, memory: &Memory, ptr: usize) -> wasmtime::Result<u32> {
    let mut bytes = [0_u8; 4];
    memory.read(caller, ptr, &mut bytes)?;
    Ok(u32::from_le_bytes(bytes))
}

fn write_u32<T>(
    caller: &mut Caller<'_, T>,
    memory: &Memory,
    ptr: i32,
    value: u32,
) -> wasmtime::Result<()> {
    memory.write(caller, ptr_usize(ptr)?, &value.to_le_bytes())?;
    Ok(())
}

fn ptr_usize(ptr: i32) -> wasmtime::Result<usize> {
    usize::try_from(ptr).map_err(|_| wasmtime::Error::msg("negative guest pointer"))
}

fn usize_len(len: i32) -> wasmtime::Result<usize> {
    usize::try_from(len).map_err(|_| wasmtime::Error::msg("negative guest length"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(quickjs_precompiled)]
    #[test]
    fn embedded_artifact_matches_the_runtime_engine() {
        // Check compatibility directly so a silent runtime compile fallback
        // cannot hide a build/runtime configuration mismatch.
        #[allow(unsafe_code)]
        // SAFETY: the artifact is the fixed build output embedded in this crate.
        unsafe { Module::deserialize(crate::wasm::engine().unwrap(), QUICKJS_CWASM) }
            .expect("embedded QuickJS artifact is compatible");
    }

    #[test]
    fn concurrent_runtime_initialization_keeps_the_engine_ticking() {
        let barrier = Arc::new(std::sync::Barrier::new(8));
        let threads = (0..8)
            .map(|_| {
                let barrier = barrier.clone();
                std::thread::spawn(move || {
                    barrier.wait();
                    compiled_runtime().expect("initialize runtime")
                })
            })
            .collect::<Vec<_>>();
        let runtime = compiled_runtime().expect("shared runtime");
        let _epoch_guard = crate::wasm::activate_epoch_ticker().expect("activate epoch ticker");
        for thread in threads {
            let initialized = thread.join().expect("initialization did not panic");
            assert!(std::ptr::eq(initialized, runtime));
        }
        // A tiny module with one empty exported function checks epoch handling
        // at function entry. It cannot hang if the ticker is broken, and does
        // not rely on QuickJS's separate should_interrupt host callback.
        let module = Module::new(
            &runtime.engine,
            [
                0, 97, 115, 109, 1, 0, 0, 0, 1, 4, 1, 96, 0, 0, 3, 2, 1, 0, 7, 7, 1, 3, 114, 117,
                110, 0, 0, 10, 4, 1, 2, 0, 11,
            ],
        )
        .expect("valid empty wasm function");
        let mut store = Store::new(&runtime.engine, ());
        store.set_epoch_deadline(1);
        store.epoch_deadline_trap();
        let instance = wasmtime::Instance::new(&mut store, &module, &[]).expect("instantiate");
        let run = instance
            .get_typed_func::<(), ()>(&mut store, "run")
            .expect("export");
        let started = Instant::now();
        loop {
            std::thread::sleep(EPOCH_TICK);
            if let Err(error) = run.call(&mut store, ()) {
                assert!(is_epoch_timeout(&error), "{error}");
                break;
            }
            assert!(
                started.elapsed() < Duration::from_secs(1),
                "shared engine has no ticker"
            );
        }
    }

    #[test]
    fn bounded_serialization_stops_before_writing_an_oversized_value() {
        let value = json!({ "data": "x".repeat(512) });
        assert!(bounded_json(&value, 128).is_err());
        let exact = serde_json::to_vec(&value).unwrap();
        assert_eq!(bounded_json(&value, exact.len()).unwrap(), exact);
    }
}
