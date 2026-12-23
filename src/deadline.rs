//! A hook's own time limit, and a record of where its time went.
//!
//! An agent gives a hook a few seconds and then kills it, and a killed hook
//! can say nothing: the user sees "timed out" and the log is empty. So a
//! hook keeps its own, shorter limit. Past it, the hook writes one line to
//! the log naming the stage it was in and how long each stage took, and
//! exits 0 with no output, as it does on any other failure. A hook that
//! finishes but was slow leaves the same line.
//!
//! A timeout the agent reports with no line in the log therefore means the
//! time went before Muistio ran: starting the process, or the shell around
//! it.

use std::cell::RefCell;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, mpsc};
use std::time::{Duration, Instant};

use crate::paths::log_line;

/// The limit when `MUISTIO_HOOK_LIMIT_MS` is not set. Agents allow 5 s and
/// more; this leaves room to log and exit before they give up.
pub const DEFAULT_LIMIT_MS: u64 = 4000;

/// A hook that took this long is logged even though it finished, when
/// `MUISTIO_HOOK_SLOW_MS` is not set.
pub const DEFAULT_SLOW_MS: u128 = 1000;

/// From how many ms a finished hook is logged as slow; `None` for never
/// (`MUISTIO_HOOK_SLOW_MS=0`).
fn slow_ms() -> Option<u128> {
    let ms = std::env::var("MUISTIO_HOOK_SLOW_MS")
        .ok()
        .and_then(|v| v.trim().parse::<u128>().ok())
        .unwrap_or(DEFAULT_SLOW_MS);
    (ms > 0).then_some(ms)
}

struct Run {
    event: String,
    started: Instant,
    stages: Mutex<Vec<(&'static str, Instant)>>,
    /// Who ends the hook: the hook itself by printing its answer, or the
    /// watchdog by exiting. Exactly one of them wins.
    claimed: AtomicBool,
    /// The hook's waits for the store's write lock (the hook thread counts,
    /// the watchdog reads).
    lock: Mutex<Option<Arc<crate::store::LockWait>>>,
}

impl Run {
    fn timings(&self, now: Instant) -> String {
        let stages = self.stages.lock().map(|s| s.clone()).unwrap_or_default();
        let mut parts = Vec::new();
        for (i, (name, at)) in stages.iter().enumerate() {
            let end = stages.get(i + 1).map_or(now, |next| next.1);
            parts.push(format!("{name} {} ms", end.duration_since(*at).as_millis()));
        }
        if parts.is_empty() {
            "no stage reached".to_string()
        } else {
            parts.join(", ")
        }
    }

    /// What to add to a log line when the store's write lock was in the way.
    fn lock_note(&self) -> String {
        let waited = self
            .lock
            .lock()
            .ok()
            .and_then(|l| l.as_ref().map(|l| l.waited()))
            .unwrap_or((0, false));
        match waited {
            (0, false) => String::new(),
            (ms, false) => format!("; waited {ms} ms for another process's write to the store"),
            (ms, true) => format!(
                "; another process held the store's write lock: waited {ms} ms, then skipped the writes that needed it"
            ),
        }
    }

    fn skipped_writes(&self) -> bool {
        self.lock
            .lock()
            .ok()
            .and_then(|l| l.as_ref().map(|l| l.waited().1))
            .unwrap_or(false)
    }

    fn current(&self) -> &'static str {
        self.stages
            .lock()
            .ok()
            .and_then(|s| s.last().map(|(name, _)| *name))
            .unwrap_or("starting")
    }
}

thread_local! {
    static CURRENT: RefCell<Option<Arc<Run>>> = const { RefCell::new(None) };
}

/// The hook on this thread enters a stage. Outside a hook this does nothing.
pub fn stage(name: &'static str) {
    CURRENT.with(|c| {
        if let Some(run) = c.borrow().as_ref()
            && let Ok(mut stages) = run.stages.lock()
        {
            stages.push((name, Instant::now()));
        }
    });
}

/// The limit in force: `MUISTIO_HOOK_LIMIT_MS`, 0 for none. A unit test
/// build has none, since a watchdog would end the whole test process.
fn limit() -> Option<Duration> {
    if cfg!(test) {
        return None;
    }
    let ms = std::env::var("MUISTIO_HOOK_LIMIT_MS")
        .ok()
        .and_then(|v| v.trim().parse::<u64>().ok())
        .unwrap_or(DEFAULT_LIMIT_MS);
    (ms > 0).then(|| Duration::from_millis(ms))
}

/// A running hook's clock. Dropping it stops the watchdog.
pub struct Clock {
    run: Arc<Run>,
    _alive: Option<mpsc::Sender<()>>,
}

/// Start the clock for the hook on this thread and, unless turned off, the
/// watchdog that ends the process when the limit passes.
pub fn start(event: &str) -> Clock {
    let run = Arc::new(Run {
        event: event.to_string(),
        started: Instant::now(),
        stages: Mutex::new(Vec::new()),
        claimed: AtomicBool::new(false),
        lock: Mutex::new(None),
    });
    CURRENT.with(|c| *c.borrow_mut() = Some(run.clone()));
    let alive = limit().and_then(|limit| {
        let (tx, rx) = mpsc::channel::<()>();
        let watched = run.clone();
        std::thread::Builder::new()
            .name("muistio-hook-limit".into())
            .spawn(move || watch(&watched, &rx, limit))
            .ok()
            .map(|_| tx)
    });
    Clock { run, _alive: alive }
}

fn watch(run: &Run, done: &mpsc::Receiver<()>, limit: Duration) {
    let mut told = false;
    // The sender is never used: the wait ends early only when the hook
    // drops it, which is the hook finishing.
    while matches!(
        done.recv_timeout(limit),
        Err(mpsc::RecvTimeoutError::Timeout)
    ) {
        if crate::store::upgrading() {
            // Ending now would only make the next hook start the upgrade
            // again. The agent's own timeout still applies.
            if !told {
                log_line(&format!(
                    "hook {} is past its {} ms limit while the store is being upgraded; not giving up ({})",
                    run.event,
                    limit.as_millis(),
                    run.timings(Instant::now())
                ));
                told = true;
            }
            continue;
        }
        if run.claimed.swap(true, Ordering::SeqCst) {
            return; // the hook is printing its answer
        }
        log_line(&format!(
            "hook {} gave up after {} ms in stage \"{}\"; nothing was added to the session ({}){}",
            run.event,
            run.started.elapsed().as_millis(),
            run.current(),
            run.timings(Instant::now()),
            run.lock_note(),
        ));
        std::process::exit(0);
    }
}

impl Clock {
    /// Count this hook's waits for the store's write lock in its log lines.
    pub fn watch_lock(&self, lock: Arc<crate::store::LockWait>) {
        if let Ok(mut slot) = self.run.lock.lock() {
            *slot = Some(lock);
        }
    }

    /// Whether the hook may print its answer: false when the watchdog has
    /// already ended it.
    pub fn claim(&self) -> bool {
        !self.run.claimed.swap(true, Ordering::SeqCst)
    }

    /// The watchdog has taken over: wait for it to log and end the
    /// process. Returning instead could end the process first, with no
    /// answer and no line in the log.
    pub fn leave_to_the_watchdog(&self) -> ! {
        loop {
            std::thread::park();
        }
    }

    /// Log a hook that finished but was slow, or that could not write.
    pub fn finish(&self) {
        let took = self.run.started.elapsed().as_millis();
        let slow = slow_ms().is_some_and(|slow| took >= slow);
        if slow || self.run.skipped_writes() {
            log_line(&format!(
                "hook {} took {took} ms ({}){}",
                self.run.event,
                self.run.timings(Instant::now()),
                self.run.lock_note(),
            ));
        }
    }
}

impl Drop for Clock {
    fn drop(&mut self) {
        CURRENT.with(|c| *c.borrow_mut() = None);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn timings_name_each_stage_and_the_last_one_runs_to_now() {
        let clock = start("UserPromptSubmit");
        let t0 = Instant::now();
        {
            let mut stages = clock.run.stages.lock().unwrap();
            stages.push(("input", t0));
            stages.push(("store", t0 + Duration::from_millis(5)));
            stages.push(("search", t0 + Duration::from_millis(12)));
        }
        assert_eq!(
            clock.run.timings(t0 + Duration::from_millis(2512)),
            "input 5 ms, store 7 ms, search 2500 ms"
        );
        assert_eq!(clock.run.current(), "search");
    }

    #[test]
    fn only_one_side_ends_a_hook() {
        let clock = start("Stop");
        assert!(clock.claim(), "the hook prints");
        assert!(!clock.claim(), "and nothing ends it a second time");
    }

    #[test]
    fn a_stage_outside_a_hook_is_ignored() {
        stage("nowhere");
        let clock = start("Stop");
        stage("input");
        assert_eq!(clock.run.current(), "input");
        drop(clock);
        stage("after");
    }
}
