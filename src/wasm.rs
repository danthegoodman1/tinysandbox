//! Shared compiler configuration and demand-driven epoch clock for isolated
//! guest stores.

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Condvar, Mutex, OnceLock};
use std::time::Duration;
use wasmtime::Engine;

include!("wasm_config.rs");

pub(crate) const EPOCH_TICK: Duration = Duration::from_millis(5);

struct SharedEngine {
    engine: Engine,
    clock: &'static EpochClock,
}

struct EpochClock {
    active_stores: Mutex<usize>,
    wake: Condvar,
    ticks: AtomicU64,
}

impl EpochClock {
    const fn new() -> Self {
        Self {
            active_stores: Mutex::new(0),
            wake: Condvar::new(),
            ticks: AtomicU64::new(0),
        }
    }

    fn activate(&'static self) -> ActiveStoreGuard {
        let mut active = self.active_stores.lock().unwrap_or_else(|e| e.into_inner());
        let was_idle = *active == 0;
        *active += 1;
        if was_idle {
            self.wake.notify_one();
        }
        ActiveStoreGuard { clock: self }
    }
}

/// Keeps the shared epoch ticker running while a Wasm guest store executes.
/// When the last guard drops, the ticker parks on a condvar with zero idle wakeups.
pub(crate) struct ActiveStoreGuard {
    clock: &'static EpochClock,
}

impl Drop for ActiveStoreGuard {
    fn drop(&mut self) {
        let mut active = self
            .clock
            .active_stores
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        *active = active.saturating_sub(1);
    }
}

static SHARED: OnceLock<wasmtime::Result<SharedEngine>> = OnceLock::new();
static EPOCH_CLOCK: EpochClock = EpochClock::new();

fn shared() -> wasmtime::Result<&'static SharedEngine> {
    SHARED
        .get_or_init(|| {
            let engine = Engine::new(&engine_config(None)?)?;
            let ticker = engine.clone();
            std::thread::Builder::new()
                .name("tinysandbox-wasm-epochs".into())
                .spawn(move || {
                    loop {
                        {
                            let mut active = EPOCH_CLOCK
                                .active_stores
                                .lock()
                                .unwrap_or_else(|e| e.into_inner());
                            while *active == 0 {
                                active = EPOCH_CLOCK
                                    .wake
                                    .wait(active)
                                    .unwrap_or_else(|e| e.into_inner());
                            }
                        }
                        std::thread::sleep(EPOCH_TICK);
                        let active = *EPOCH_CLOCK
                            .active_stores
                            .lock()
                            .unwrap_or_else(|e| e.into_inner());
                        if active > 0 {
                            ticker.increment_epoch();
                            EPOCH_CLOCK.ticks.fetch_add(1, Ordering::Relaxed);
                        }
                    }
                })?;
            Ok(SharedEngine {
                engine,
                clock: &EPOCH_CLOCK,
            })
        })
        .as_ref()
        .map_err(|err| wasmtime::Error::msg(err.to_string()))
}

pub(crate) fn engine() -> wasmtime::Result<&'static Engine> {
    Ok(&shared()?.engine)
}

/// Activates the demand-driven epoch ticker for the lifetime of the returned guard.
pub(crate) fn activate_epoch_ticker() -> wasmtime::Result<ActiveStoreGuard> {
    Ok(shared()?.clock.activate())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Instant;
    use wasmtime::{Instance, Memory, MemoryType, Module, Store, Trap};

    #[test]
    fn shared_engine_keeps_store_memory_and_interruption_independent() {
        let engine = engine().unwrap();
        assert!(Engine::same(engine, super::engine().unwrap()));
        let _guard = activate_epoch_ticker().unwrap();
        // An empty exported function checks epochs at entry without risking a
        // hung test if the shared ticker stops.
        let module = Module::new(
            engine,
            [
                0, 97, 115, 109, 1, 0, 0, 0, 1, 4, 1, 96, 0, 0, 3, 2, 1, 0, 7, 7, 1, 3, 114, 117,
                110, 0, 0, 10, 4, 1, 2, 0, 11,
            ],
        )
        .unwrap();
        let mut expiring = Store::new(engine, ());
        expiring.set_epoch_deadline(1);
        expiring.epoch_deadline_trap();
        let mut live = Store::new(engine, ());
        live.set_epoch_deadline(u64::MAX / 2);
        live.epoch_deadline_trap();
        let first_memory = Memory::new(&mut expiring, MemoryType::new(1, Some(1))).unwrap();
        let second_memory = Memory::new(&mut live, MemoryType::new(1, Some(1))).unwrap();
        first_memory.write(&mut expiring, 0, b"private").unwrap();
        assert_eq!(&second_memory.data(&live)[..7], &[0; 7]);
        let first = Instance::new(&mut expiring, &module, &[])
            .unwrap()
            .get_typed_func::<(), ()>(&mut expiring, "run")
            .unwrap();
        let second = Instance::new(&mut live, &module, &[])
            .unwrap()
            .get_typed_func::<(), ()>(&mut live, "run")
            .unwrap();
        let started = Instant::now();
        loop {
            std::thread::sleep(EPOCH_TICK);
            if let Err(error) = first.call(&mut expiring, ()) {
                assert!(matches!(
                    error.downcast_ref::<Trap>(),
                    Some(Trap::Interrupt)
                ));
                break;
            }
            assert!(
                started.elapsed() < Duration::from_secs(2),
                "epoch clock stopped"
            );
        }
        second.call(&mut live, ()).unwrap();
        assert_eq!(&first_memory.data(&expiring)[..7], b"private");
    }

    #[test]
    fn idle_epoch_ticker_parks_with_zero_wakeups_and_wakes_for_active_store() {
        let _ = engine().unwrap();
        let guard = activate_epoch_ticker().unwrap();
        let before = EPOCH_CLOCK.ticks.load(Ordering::Relaxed);
        let started = Instant::now();
        while EPOCH_CLOCK.ticks.load(Ordering::Relaxed) == before {
            assert!(
                started.elapsed() < Duration::from_secs(1),
                "ticker did not wake for active guard"
            );
            std::thread::sleep(EPOCH_TICK);
        }
        drop(guard);
        // Wait for any in-flight tick sleep to park when no other test holds a guard.
        std::thread::sleep(EPOCH_TICK * 3);
        let active_now = *EPOCH_CLOCK
            .active_stores
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        if active_now == 0 {
            let parked_ticks = EPOCH_CLOCK.ticks.load(Ordering::Relaxed);
            std::thread::sleep(EPOCH_TICK * 6);
            let active_after = *EPOCH_CLOCK
                .active_stores
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            if active_after == 0 {
                assert_eq!(
                    EPOCH_CLOCK.ticks.load(Ordering::Relaxed),
                    parked_ticks,
                    "epoch ticker ticked while no stores were active"
                );
            }
        }
    }
}
