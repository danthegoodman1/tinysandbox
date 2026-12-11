//! Capability-free jq guest with bounded linear memory and engine interruption.

use std::collections::VecDeque;
use std::io;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex, OnceLock};
use std::time::{Instant, SystemTime, UNIX_EPOCH};

use tokio::sync::Notify;
use wasmtime::{
    Caller, Engine, InstancePre, Linker, Memory, Module, ResourceLimiter, Store, Trap,
    UpdateDeadline,
};

use super::command::{CommandResult, Limits};
use super::control::ExecutionControl;
use super::fs::STREAM_CHUNK_BYTES;
use super::jq_protocol::{JqInputSource, JqOptions, JqRequest};

const JQ_WASM: &[u8] = include_bytes!("../../assets/jq.wasm");
/// Machine code for [`JQ_WASM`], produced by `build.rs` for this target.
#[cfg(jq_precompiled)]
const JQ_CWASM: &[u8] = include_bytes!(concat!(env!("OUT_DIR"), "/jq.cwasm"));

pub(crate) enum JqStreamMessage {
    Stdout(Vec<u8>),
    Stderr(Vec<u8>),
    Done(CommandResult),
}

struct StreamShared {
    state: Mutex<StreamInner>,
    space_available: Condvar,
    item_available: Notify,
    cancelled: AtomicBool,
}

struct StreamInner {
    queue: VecDeque<JqStreamMessage>,
    capacity: usize,
    sender_closed: bool,
    receiver_closed: bool,
}

pub(crate) struct JqStreamTx {
    shared: Arc<StreamShared>,
}

pub(crate) struct JqStreamRx {
    shared: Arc<StreamShared>,
}

#[derive(Clone)]
pub(crate) struct JqStreamCancel {
    shared: Arc<StreamShared>,
}

/// Creates a bounded sync-producer / async-consumer stream channel with
/// condvar-based backpressure and instant cancellation wakeup (no Tokio runtime
/// needed on the worker thread).
pub(crate) fn stream_channel(capacity: usize) -> (JqStreamTx, JqStreamRx, JqStreamCancel) {
    let shared = Arc::new(StreamShared {
        state: Mutex::new(StreamInner {
            queue: VecDeque::with_capacity(capacity.max(1)),
            capacity: capacity.max(1),
            sender_closed: false,
            receiver_closed: false,
        }),
        space_available: Condvar::new(),
        item_available: Notify::new(),
        cancelled: AtomicBool::new(false),
    });
    (
        JqStreamTx {
            shared: Arc::clone(&shared),
        },
        JqStreamRx {
            shared: Arc::clone(&shared),
        },
        JqStreamCancel { shared },
    )
}

impl JqStreamCancel {
    pub(crate) fn cancel(&self) {
        self.shared.cancelled.store(true, Ordering::Release);
        // Acquire the mutex briefly so a sender checking `cancelled` before
        // `wait_timeout` cannot miss this wakeup.
        let _guard = self.shared.state.lock().unwrap_or_else(|e| e.into_inner());
        self.shared.space_available.notify_all();
    }

    pub(crate) fn is_cancelled(&self) -> bool {
        self.shared.cancelled.load(Ordering::Acquire)
    }
}

impl JqStreamTx {
    fn send(&self, message: JqStreamMessage, deadline: Instant) -> wasmtime::Result<bool> {
        send_shared(&self.shared, message, deadline)
    }
}

impl Drop for JqStreamTx {
    fn drop(&mut self) {
        let mut guard = self.shared.state.lock().unwrap_or_else(|e| e.into_inner());
        guard.sender_closed = true;
        drop(guard);
        self.shared.item_available.notify_one();
    }
}

impl JqStreamRx {
    pub(crate) async fn recv(&mut self) -> Option<JqStreamMessage> {
        loop {
            let mut notified = std::pin::pin!(self.shared.item_available.notified());
            notified.as_mut().enable();
            {
                let mut guard = self.shared.state.lock().unwrap_or_else(|e| e.into_inner());
                if let Some(message) = guard.queue.pop_front() {
                    drop(guard);
                    self.shared.space_available.notify_one();
                    return Some(message);
                }
                if guard.sender_closed {
                    return None;
                }
            }
            notified.await;
        }
    }
}

impl Drop for JqStreamRx {
    fn drop(&mut self) {
        let mut guard = self.shared.state.lock().unwrap_or_else(|e| e.into_inner());
        guard.receiver_closed = true;
        drop(guard);
        self.shared.space_available.notify_all();
    }
}

struct CompiledRuntime {
    engine: Engine,
    instance_pre: InstancePre<State>,
}

static RUNTIME: OnceLock<wasmtime::Result<CompiledRuntime>> = OnceLock::new();

fn compiled_runtime() -> wasmtime::Result<&'static CompiledRuntime> {
    RUNTIME
        .get_or_init(|| {
            let engine = crate::wasm::engine()?.clone();
            let module = load_module(&engine)?;
            let mut linker = Linker::new(&engine);
            define_imports(&mut linker)?;
            let instance_pre = linker.instantiate_pre(&module)?;
            Ok(CompiledRuntime {
                engine,
                instance_pre,
            })
        })
        .as_ref()
        .map_err(|err| wasmtime::Error::msg(err.to_string()))
}

/// Loads the module, preferring the build script's trusted artifact.
fn load_module(engine: &Engine) -> wasmtime::Result<Module> {
    #[cfg(jq_precompiled)]
    #[allow(unsafe_code)]
    // SAFETY: only our build script's artifact from the fixed jq guest is embedded.
    if let Ok(module) = unsafe { Module::deserialize(engine, JQ_CWASM) } {
        return Ok(module);
    }
    Module::new(engine, JQ_WASM)
}

struct State {
    inputs: Vec<Vec<u8>>,
    output: Arc<StreamShared>,
    deadline: Instant,
    memory_limit: usize,
    peak_memory: usize,
    control: Option<Arc<ExecutionControl>>,
    memory_exceeded: bool,
}

impl State {
    fn checkpoint(&self) -> wasmtime::Result<()> {
        if self.output.cancelled.load(Ordering::Acquire) || Instant::now() >= self.deadline {
            Err(Trap::Interrupt.into())
        } else {
            Ok(())
        }
    }
}

impl ResourceLimiter for State {
    fn memory_growing(
        &mut self,
        _current: usize,
        desired: usize,
        _maximum: Option<usize>,
    ) -> wasmtime::Result<bool> {
        if desired > self.memory_limit {
            self.memory_exceeded = true;
            return Err(wasmtime::Error::msg("jq memory limit exceeded"));
        }
        self.peak_memory = self.peak_memory.max(desired);
        if let Some(control) = &self.control {
            control.record_peak_wasm_memory(desired);
        }
        Ok(true)
    }

    fn table_growing(
        &mut self,
        _current: usize,
        desired: usize,
        _maximum: Option<usize>,
    ) -> wasmtime::Result<bool> {
        // The fixed guest's function table is small and never needs to grow.
        Ok(desired <= 16_384)
    }

    fn memories(&self) -> usize {
        1
    }
    fn tables(&self) -> usize {
        1
    }
    fn instances(&self) -> usize {
        1
    }
}

pub(crate) fn run(
    options: JqOptions,
    inputs: Vec<JqInputSource>,
    output: JqStreamTx,
    deadline: Instant,
    cancel: JqStreamCancel,
    limits: Limits,
    control: Option<Arc<ExecutionControl>>,
) {
    let result = run_inner(options, inputs, &output, deadline, cancel, limits, control);
    let (result, error) = match result {
        Ok(result) => result,
        Err(err) => (CommandResult::new(5), Some(format!("jq: {err}\n"))),
    };
    if let Some(error) = error {
        let _ = output.send(JqStreamMessage::Stderr(error.into_bytes()), deadline);
    }
    // Delivery is bounded by the same deadline as the output, so a consumer that
    // stalls past it never sees this. The caller reads that silence as the
    // cancellation it is.
    let _ = output.send(JqStreamMessage::Done(result), deadline);
}

fn run_inner(
    options: JqOptions,
    inputs: Vec<JqInputSource>,
    output: &JqStreamTx,
    deadline: Instant,
    cancel: JqStreamCancel,
    limits: Limits,
    control: Option<Arc<ExecutionControl>>,
) -> wasmtime::Result<(CommandResult, Option<String>)> {
    if cancel.is_cancelled() || Instant::now() >= deadline {
        return Ok((CommandResult::new(124), None));
    }
    let runtime = compiled_runtime()?;
    let _epoch_guard = crate::wasm::activate_epoch_ticker()?;
    let request = JqRequest {
        options,
        paths: inputs.iter().map(|source| source.path.clone()).collect(),
    };
    let mut config = BoundedConfig {
        bytes: Vec::new(),
        limit: limits.host_input_bytes.max(limits.shell_input_bytes),
    };
    serde_json::to_writer(&mut config, &request)?;
    let inputs = std::iter::once(config.bytes)
        .chain(inputs.into_iter().map(|source| source.data))
        .collect();
    let mut store = Store::new(
        &runtime.engine,
        State {
            inputs,
            output: Arc::clone(&output.shared),
            deadline,
            memory_limit: limits.jq_memory_bytes,
            peak_memory: 0,
            control,
            memory_exceeded: false,
        },
    );
    store.limiter(|state| state);
    // Recheck the absolute deadline and cancellation every epoch, including
    // loops that never emit values or call imports. No evaluator cooperation.
    store.set_epoch_deadline(1);
    store.epoch_deadline_callback(|store| {
        store.data().checkpoint()?;
        Ok(UpdateDeadline::Continue(1))
    });
    let result = (|| {
        store.data().checkpoint()?;
        let instance = runtime.instance_pre.instantiate(&mut store)?;
        let run = instance.get_typed_func::<(), i32>(&mut store, "run")?;
        run.call(&mut store, ())
    })();
    let state = store.data();
    let (exit_code, error) = match result {
        // A run that reached its own end keeps the code it produced. Testing the
        // clock first reported a timeout for evaluations that had already
        // emitted every value, purely because the deadline passed while the host
        // tidied up afterwards.
        Ok(code) => (code, None),
        Err(_) if state.memory_exceeded => (5, Some("jq: memory limit exceeded\n".into())),
        Err(err) if matches!(err.downcast_ref::<Trap>(), Some(Trap::Interrupt)) => (124, None),
        Err(_) if state.checkpoint().is_err() => (124, None),
        Err(err) => (5, Some(format!("jq: guest execution failed: {err}\n"))),
    };
    Ok((
        CommandResult::new(exit_code).with_peak_wasm_memory(state.peak_memory),
        error,
    ))
}

struct BoundedConfig {
    bytes: Vec<u8>,
    limit: usize,
}

impl io::Write for BoundedConfig {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        if bytes.len() > self.limit.saturating_sub(self.bytes.len()) {
            return Err(io::Error::other(
                "jq configuration exceeds host input limit",
            ));
        }
        self.bytes.extend_from_slice(bytes);
        Ok(bytes.len())
    }
    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

fn memory(caller: &mut Caller<'_, State>) -> wasmtime::Result<Memory> {
    caller
        .get_export("memory")
        .and_then(|item| item.into_memory())
        .ok_or_else(|| wasmtime::Error::msg("jq guest did not export memory"))
}

fn send_shared(
    shared: &Arc<StreamShared>,
    message: JqStreamMessage,
    deadline: Instant,
) -> wasmtime::Result<bool> {
    let mut guard = shared.state.lock().unwrap_or_else(|e| e.into_inner());
    loop {
        if guard.receiver_closed {
            return Ok(false);
        }
        if guard.queue.len() < guard.capacity {
            guard.queue.push_back(message);
            drop(guard);
            shared.item_available.notify_one();
            return Ok(true);
        }
        if shared.cancelled.load(Ordering::Acquire) {
            return Err(Trap::Interrupt.into());
        }
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            return Err(Trap::Interrupt.into());
        }
        let (next_guard, timeout) = shared
            .space_available
            .wait_timeout(guard, remaining)
            .unwrap_or_else(|e| e.into_inner());
        guard = next_guard;
        if timeout.timed_out()
            && guard.queue.len() >= guard.capacity
            && !guard.receiver_closed
            && Instant::now() >= deadline
        {
            return Err(Trap::Interrupt.into());
        }
    }
}

fn transfer_range(ptr: i32, len: i32) -> wasmtime::Result<std::ops::Range<usize>> {
    let start = ptr as u32 as usize;
    let len = usize::try_from(len)?;
    if len > STREAM_CHUNK_BYTES {
        return Err(wasmtime::Error::msg("jq host transfer exceeds chunk limit"));
    }
    let end = start
        .checked_add(len)
        .ok_or_else(|| wasmtime::Error::msg("jq pointer overflow"))?;
    Ok(start..end)
}

fn define_imports(linker: &mut Linker<State>) -> wasmtime::Result<()> {
    linker.func_wrap(
        "tinysandbox_jq",
        "input_len",
        |caller: Caller<'_, State>, index: i32| -> wasmtime::Result<i32> {
            caller.data().checkpoint()?;
            Ok(usize::try_from(index)
                .ok()
                .and_then(|index| caller.data().inputs.get(index))
                .and_then(|input| i32::try_from(input.len()).ok())
                .unwrap_or(-1))
        },
    )?;
    linker.func_wrap(
        "tinysandbox_jq",
        "read_input",
        |mut caller: Caller<'_, State>,
         index: i32,
         offset: i32,
         ptr: i32,
         len: i32|
         -> wasmtime::Result<i32> {
            caller.data().checkpoint()?;
            let range = transfer_range(ptr, len)?;
            let memory = memory(&mut caller)?;
            let (memory, state) = memory.data_and_store_mut(&mut caller);
            let source = usize::try_from(index)
                .ok()
                .and_then(|index| state.inputs.get(index))
                .and_then(|input| {
                    usize::try_from(offset)
                        .ok()
                        .and_then(|offset| input.get(offset..))
                })
                .ok_or_else(|| wasmtime::Error::msg("invalid jq input range"))?;
            let target = memory
                .get_mut(range)
                .ok_or_else(|| wasmtime::Error::msg("invalid jq memory range"))?;
            let n = source.len().min(target.len());
            target[..n].copy_from_slice(&source[..n]);
            Ok(n as i32)
        },
    )?;
    linker.func_wrap(
        "tinysandbox_jq",
        "write_output",
        |mut caller: Caller<'_, State>, kind: i32, ptr: i32, len: i32| -> wasmtime::Result<i32> {
            caller.data().checkpoint()?;
            let range = transfer_range(ptr, len)?;
            let memory = memory(&mut caller)?;
            let data = memory
                .data(&caller)
                .get(range)
                .ok_or_else(|| wasmtime::Error::msg("invalid jq output range"))?
                .to_vec();
            let message = match kind {
                1 => JqStreamMessage::Stdout(data),
                2 => JqStreamMessage::Stderr(data),
                _ => return Err(wasmtime::Error::msg("invalid jq output stream")),
            };
            let state = caller.data();
            Ok(if send_shared(&state.output, message, state.deadline)? {
                len
            } else {
                -1
            })
        },
    )?;
    linker.func_wrap(
        "tinysandbox_jq",
        "now",
        |caller: Caller<'_, State>| -> wasmtime::Result<f64> {
            caller.data().checkpoint()?;
            Ok(SystemTime::now().duration_since(UNIX_EPOCH)?.as_secs_f64())
        },
    )?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::super::jq_protocol::parse_jq_args;
    use super::*;
    use std::time::Duration;

    const WORKER_STACK_BYTES: usize = 16 * 1024 * 1024;

    #[cfg(jq_precompiled)]
    #[test]
    fn embedded_artifact_matches_the_runtime_engine() {
        // Check compatibility directly so a silent runtime compile fallback
        // cannot hide a build/runtime configuration mismatch. Falling back means
        // compiling the guest inside the first jq of the process, with every
        // other worker blocked behind it.
        #[allow(unsafe_code)]
        // SAFETY: the artifact is the fixed build output embedded in this crate.
        unsafe { Module::deserialize(crate::wasm::engine().unwrap(), JQ_CWASM) }
            .expect("embedded jq artifact is compatible");
    }

    #[tokio::test]
    async fn cancellation_interrupts_an_entered_guest_and_releases_its_worker() {
        let (output, mut receiver, cancel) = stream_channel(4);
        let worker_cancel = cancel.clone();
        let options = parse_jq_args(vec![
            "-nr".into(),
            "\"ready\", (reduce range(0;1000000000) as $i (0; .))".into(),
        ])
        .unwrap();
        let worker = std::thread::Builder::new()
            .stack_size(WORKER_STACK_BYTES)
            .spawn(move || {
                run(
                    options,
                    Vec::new(),
                    output,
                    Instant::now() + Duration::from_secs(60),
                    worker_cancel,
                    Limits::default(),
                    None,
                );
            })
            .unwrap();
        let first = tokio::time::timeout(Duration::from_secs(5), receiver.recv())
            .await
            .unwrap()
            .unwrap();
        assert!(matches!(first, JqStreamMessage::Stdout(ref bytes) if bytes == b"ready\n"));
        cancel.cancel();
        let done = tokio::time::timeout(Duration::from_secs(1), receiver.recv())
            .await
            .expect("engine must interrupt the running evaluator, not just return a timeout")
            .unwrap();
        assert!(matches!(done, JqStreamMessage::Done(result) if result.exit_code == 124));
        // Channel closes only when the sender and Store have dropped.
        assert!(
            tokio::time::timeout(Duration::from_secs(1), receiver.recv())
                .await
                .unwrap()
                .is_none()
        );
        worker.join().unwrap();
    }

    #[test]
    fn host_transfers_reject_oversized_or_invalid_lengths_before_copying() {
        assert!(transfer_range(0, STREAM_CHUNK_BYTES as i32 + 1).is_err());
        assert!(transfer_range(0, -1).is_err());
        assert_eq!(transfer_range(100, 3).unwrap(), 100..103);
    }

    #[test]
    fn a_live_but_unpolled_output_receiver_cannot_pin_the_worker() {
        compiled_runtime().unwrap();
        let (output, _unpolled_receiver, cancel) = stream_channel(4);
        let (finished, received) = std::sync::mpsc::channel();
        let worker = std::thread::Builder::new()
            .stack_size(WORKER_STACK_BYTES)
            .spawn(move || {
                let options =
                    parse_jq_args(vec!["-n".into(), "range(0;1000000000)".into()]).unwrap();
                run(
                    options,
                    Vec::new(),
                    output,
                    Instant::now() + Duration::from_millis(100),
                    cancel,
                    Limits::default(),
                    None,
                );
                finished.send(()).unwrap();
            })
            .unwrap();
        received
            .recv_timeout(Duration::from_secs(2))
            .expect("output backpressure must end at the deadline without the caller polling");
        worker.join().unwrap();
    }
}
