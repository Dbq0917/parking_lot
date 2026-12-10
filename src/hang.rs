//! Non-destructive hang detection for threads blocked in synchronization.
//!
//! The legacy [`crate::deadlock`] detector builds a wait-for graph and removes
//! detected threads from their parking queues before capturing their stacks.
//! That makes each component reportable once and only covers resources tracked
//! by `parking_lot`. This module uses a process-wide thread snapshot instead:
//!
//! - threads waiting in Linux futex/lock paths are discovered through
//!   `/proc/self/task`;
//! - stacks are captured cooperatively on the blocked threads with a small
//!   signal handler, so `std::sync::Mutex` and other futex-based locks are
//!   included;
//! - timed waits are not excluded;
//! - scans do not remove or permanently park threads, so the same hang is
//!   returned on every scan and can be reported repeatedly by
//!   [`HangMonitor`].
//!
//! The feature is independent of guard ownership bookkeeping and can be enabled
//! together with `send_guard`.
//!
//! # Example
//!
//! ```no_run
//! use parking_lot::hang::{HangConfig, HangMonitor};
//!
//! let _monitor = HangMonitor::spawn(HangConfig::default(), |report, occurrence| {
//!     eprintln!("hang occurrence {occurrence}: {report}");
//! });
//! ```

use std::fmt;
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

#[cfg(target_os = "linux")]
use std::collections::{HashMap, HashSet};
#[cfg(target_os = "linux")]
use std::sync::atomic::{AtomicBool, AtomicI32, AtomicUsize, Ordering};
#[cfg(target_os = "linux")]
use std::sync::{Arc, Mutex, OnceLock};

/// One resolved instruction pointer from a blocked thread's backtrace.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HangFrame {
    /// Raw instruction address.
    pub address: usize,
    /// Best available symbol name, or `0x...` when no symbol was found.
    pub symbol: String,
}

impl fmt::Display for HangFrame {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{:016x} {}", self.address, self.symbol)
    }
}

/// Information about one thread observed while it remained in a lock wait.
#[derive(Debug, Clone)]
pub struct HangThread {
    /// Linux thread ID (the value shown by `ps -L` and `/proc/self/task`).
    pub os_thread_id: u32,
    /// Kernel wait channel, for example `futex_wait_queue`.
    pub wait_point: String,
    /// Linux syscall number observed in `/proc/.../syscall`, if readable.
    pub syscall_number: Option<i64>,
    /// First argument of the blocking syscall, usually the futex word address.
    pub futex_address: Option<usize>,
    /// How long this thread has continuously occupied the same wait state.
    pub stalled_for: Duration,
    /// Resolved user-space backtrace captured on the blocked thread.
    pub backtrace: Vec<HangFrame>,
}

impl HangThread {
    /// Returns the first frame that looks like application or library code.
    ///
    /// Runtime and unwind frames are skipped when a more specific symbol is
    /// available.
    pub fn top_function(&self) -> Option<&str> {
        self.backtrace
            .iter()
            .map(|frame| frame.symbol.as_str())
            .find(|symbol| {
                !symbol.is_empty()
                    && !symbol.starts_with("backtrace::")
                    && !symbol.contains("hang::capture_signal")
                    && !symbol.starts_with("std::sys::")
                    && *symbol != "0x0"
            })
    }

    /// Formats at most `max_frames` backtrace frames.
    pub fn format_backtrace(&self, max_frames: usize) -> String {
        self.backtrace
            .iter()
            .take(max_frames)
            .map(HangFrame::to_string)
            .collect::<Vec<_>>()
            .join("\n")
    }
}

/// A non-destructive snapshot of one set of currently stalled threads.
#[derive(Debug, Clone)]
pub struct HangReport {
    /// Stable identifier for the observed thread set.
    pub key: String,
    /// Instant at which this report was produced.
    pub detected_at: Instant,
    /// Age threshold used to select the threads in this report.
    pub threshold: Duration,
    /// Threads belonging to the report.
    pub threads: Vec<HangThread>,
}

impl HangReport {
    /// Returns the Linux thread IDs in this report, sorted for stable output.
    pub fn os_thread_ids(&self) -> Vec<u32> {
        let mut ids: Vec<u32> = self
            .threads
            .iter()
            .map(|thread| thread.os_thread_id)
            .collect();
        ids.sort_unstable();
        ids
    }

    /// Returns `true` if the report contains the given Linux thread ID.
    pub fn contains_os_thread(&self, os_thread_id: u32) -> bool {
        self.threads
            .iter()
            .any(|thread| thread.os_thread_id == os_thread_id)
    }

    /// Returns the most specific function found for each reported thread.
    pub fn functions(&self) -> Vec<Option<&str>> {
        self.threads.iter().map(HangThread::top_function).collect()
    }
}

impl fmt::Display for HangReport {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        writeln!(
            f,
            "hang report {}: {} thread(s), threshold {:?}",
            self.key,
            self.threads.len(),
            self.threshold
        )?;
        for thread in &self.threads {
            writeln!(
                f,
                "  TID {} waited {:?} at {} (syscall={:?}, futex={:?})",
                thread.os_thread_id,
                thread.stalled_for,
                thread.wait_point,
                thread.syscall_number,
                thread.futex_address,
            )?;
            for frame in thread.backtrace.iter().take(24) {
                writeln!(f, "    {frame}")?;
            }
        }
        Ok(())
    }
}

/// Configuration for [`HangMonitor`] and threshold-based scans.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct HangConfig {
    /// Interval between process thread snapshots.
    pub poll_interval: Duration,
    /// A thread must remain in the same wait state for at least this long.
    pub stall_threshold: Duration,
    /// Minimum interval between repeated callbacks for the same incident.
    pub report_interval: Duration,
    /// Capture and resolve backtraces when a new incident is first seen.
    pub capture_backtraces: bool,
}

impl Default for HangConfig {
    fn default() -> Self {
        Self {
            poll_interval: Duration::from_millis(100),
            stall_threshold: Duration::from_millis(500),
            report_interval: Duration::from_millis(500),
            capture_backtraces: true,
        }
    }
}

impl HangConfig {
    /// Fast configuration intended for tests and emergency diagnostics.
    ///
    /// The first report is normally produced well below the required five
    /// second detection bound.
    pub fn fast() -> Self {
        Self {
            poll_interval: Duration::from_millis(50),
            stall_threshold: Duration::from_millis(100),
            report_interval: Duration::from_millis(100),
            capture_backtraces: true,
        }
    }
}

/// A background thread that repeatedly scans for hangs and invokes a callback.
///
/// Dropping the monitor stops its background scan and waits for it to exit.
#[must_use = "the monitor stops scanning when this value is dropped"]
pub struct HangMonitor {
    #[cfg(target_os = "linux")]
    stop: Arc<AtomicBool>,
    #[cfg(not(target_os = "linux"))]
    stop: Arc<std::sync::atomic::AtomicBool>,
    handle: Option<JoinHandle<()>>,
}

impl HangMonitor {
    /// Starts a monitor with the supplied configuration and report callback.
    ///
    /// The second callback argument is the one-based occurrence number for the
    /// same stable thread set.
    pub fn spawn<F>(config: HangConfig, callback: F) -> Self
    where
        F: FnMut(&HangReport, u64) + Send + 'static,
    {
        let stop = Arc::new(AtomicBool::new(false));

        #[cfg(target_os = "linux")]
        let handle = {
            let stop = Arc::clone(&stop);
            thread::spawn(move || run_monitor(config, stop, callback))
        };
        #[cfg(not(target_os = "linux"))]
        let handle = {
            let stop = Arc::clone(&stop);
            thread::spawn(move || {
                drop(callback);
                while !stop.load(std::sync::atomic::Ordering::Acquire) {
                    thread::sleep(Duration::from_millis(50));
                }
            })
        };

        Self {
            stop,
            handle: Some(handle),
        }
    }
}

impl Drop for HangMonitor {
    fn drop(&mut self) {
        self.stop.store(true, OrderingLike::Release);
        if let Some(handle) = self.handle.take() {
            let _ = handle.join();
        }
    }
}

#[cfg(target_os = "linux")]
use std::sync::atomic::Ordering as OrderingLike;
#[cfg(not(target_os = "linux"))]
use std::sync::atomic::Ordering as OrderingLike;

/// Returns the current Linux thread ID, or `0` on platforms without the probe.
#[cfg(target_os = "linux")]
pub fn current_os_thread_id() -> u32 {
    unsafe { libc::syscall(libc::SYS_gettid) as u32 }
}

/// Returns `0` on platforms where the Linux thread probe is unavailable.
#[cfg(not(target_os = "linux"))]
pub fn current_os_thread_id() -> u32 {
    0
}

/// Performs one immediate scan and returns every current lock-wait thread.
///
/// This is non-destructive and can be called repeatedly. Unlike the legacy
/// deadlock checker, it does not remove threads from parking queues.
pub fn check_hangs() -> Vec<HangReport> {
    check_hangs_with_config(HangConfig {
        stall_threshold: Duration::ZERO,
        ..HangConfig::default()
    })
}

/// Performs one scan after tracking wait continuity in the process-global
/// observation state. Threads must have remained in the same wait state for at
/// least `threshold` before they are included.
pub fn check_hangs_after(threshold: Duration) -> Vec<HangReport> {
    check_hangs_with_config(HangConfig {
        stall_threshold: threshold,
        ..HangConfig::default()
    })
}

/// Performs one scan using the supplied scan configuration.
pub fn check_hangs_with_config(config: HangConfig) -> Vec<HangReport> {
    scan_with_config(&config)
}

#[cfg(target_os = "linux")]
fn scan_with_config(config: &HangConfig) -> Vec<HangReport> {
    let now = Instant::now();
    let processes = snapshot_threads();
    let observations = OBSERVATIONS.get_or_init(|| Mutex::new(HashMap::new()));
    let mut ages = HashMap::new();
    let mut current = HashSet::new();

    {
        let mut guard = observations
            .lock()
            .unwrap_or_else(|poison| poison.into_inner());
        for thread in &processes {
            if !is_lock_wait(thread) {
                continue;
            }
            current.insert(thread.tid);
            let signature = wait_signature(thread);
            let entry = guard
                .entry(thread.tid)
                .or_insert_with(|| (now, signature.clone()));
            if entry.1 != signature {
                *entry = (now, signature);
            }
            ages.insert(thread.tid, now.duration_since(entry.0));
        }
        guard.retain(|tid, _| current.contains(tid));
    }

    let candidates: Vec<&ProcThread> = processes
        .iter()
        .filter(|thread| is_lock_wait(thread))
        .filter(|thread| ages[&thread.tid] >= config.stall_threshold)
        .collect();
    if candidates.is_empty() {
        return Vec::new();
    }

    let tids: Vec<i32> = candidates.iter().map(|thread| thread.tid).collect();
    let traces = if config.capture_backtraces {
        capture_backtraces(&tids)
    } else {
        vec![Vec::new(); tids.len()]
    };

    let threads = candidates
        .iter()
        .zip(traces)
        .map(|(thread, backtrace)| make_thread(thread, ages[&thread.tid], backtrace))
        .collect();

    vec![HangReport {
        key: report_key(&tids),
        detected_at: now,
        threshold: config.stall_threshold,
        threads,
    }]
}

#[cfg(not(target_os = "linux"))]
fn scan_with_config(_config: &HangConfig) -> Vec<HangReport> {
    Vec::new()
}

#[cfg(target_os = "linux")]
struct ActiveIncident {
    key: String,
    threads: Vec<HangThread>,
    detected_at: Instant,
    last_report: Instant,
    reports: u64,
}

#[cfg(target_os = "linux")]
fn run_monitor<F>(config: HangConfig, stop: Arc<AtomicBool>, mut callback: F)
where
    F: FnMut(&HangReport, u64),
{
    let mut first_seen: HashMap<i32, Instant> = HashMap::new();
    let mut active: Option<ActiveIncident> = None;

    while !stop.load(Ordering::Acquire) {
        let now = Instant::now();
        let processes = snapshot_threads();
        let mut current = HashSet::new();

        for thread in &processes {
            if is_lock_wait(thread) {
                current.insert(thread.tid);
                first_seen.entry(thread.tid).or_insert(now);
            }
        }
        first_seen.retain(|tid, _| current.contains(tid));

        let eligible: Vec<&ProcThread> = processes
            .iter()
            .filter(|thread| is_lock_wait(thread))
            .filter(|thread| now.duration_since(first_seen[&thread.tid]) >= config.stall_threshold)
            .collect();

        if eligible.is_empty() {
            active = None;
        } else {
            let tids: Vec<i32> = eligible.iter().map(|thread| thread.tid).collect();
            let key = report_key(&tids);
            if active.as_ref().is_some_and(|incident| incident.key != key) {
                active = None;
            }

            let capture_now = config.capture_backtraces
                && active
                    .as_ref()
                    .is_none_or(|incident| incident.threads.is_empty());
            let traces = if capture_now {
                capture_backtraces(&tids)
            } else {
                Vec::new()
            };

            let threads = if capture_now {
                eligible
                    .iter()
                    .zip(traces)
                    .map(|(thread, backtrace)| {
                        make_thread(
                            thread,
                            now.duration_since(first_seen[&thread.tid]),
                            backtrace,
                        )
                    })
                    .collect()
            } else if let Some(incident) = &active {
                let mut cached = incident.threads.clone();
                for thread in &mut cached {
                    if let Some(first) = first_seen.get(&(thread.os_thread_id as i32)) {
                        thread.stalled_for = now.duration_since(*first);
                    }
                }
                cached
            } else {
                eligible
                    .iter()
                    .map(|thread| {
                        make_thread(
                            thread,
                            now.duration_since(first_seen[&thread.tid]),
                            Vec::new(),
                        )
                    })
                    .collect()
            };

            let report_due = active.as_ref().map_or(true, |incident| {
                now.duration_since(incident.last_report) >= config.report_interval
            });

            if report_due {
                let occurrence = active.as_ref().map_or(1, |incident| incident.reports + 1);
                let detected_at = active.as_ref().map_or(now, |incident| incident.detected_at);
                let report = HangReport {
                    key: key.clone(),
                    detected_at,
                    threshold: config.stall_threshold,
                    threads: threads.clone(),
                };
                callback(&report, occurrence);
                active = Some(ActiveIncident {
                    key,
                    threads,
                    detected_at,
                    last_report: now,
                    reports: occurrence,
                });
            } else if let Some(incident) = active.as_mut() {
                incident.threads = threads;
            }
        }

        sleep_until_or_stop(config.poll_interval, &stop);
    }
}

#[cfg(target_os = "linux")]
fn sleep_until_or_stop(interval: Duration, stop: &AtomicBool) {
    let deadline = Instant::now() + interval;
    while Instant::now() < deadline {
        if stop.load(Ordering::Acquire) {
            return;
        }
        thread::sleep(Duration::from_millis(10).min(interval));
    }
}

#[cfg(target_os = "linux")]
static OBSERVATIONS: OnceLock<Mutex<HashMap<i32, (Instant, String)>>> = OnceLock::new();

#[cfg(target_os = "linux")]
struct ProcThread {
    tid: i32,
    wait_point: String,
    syscall_number: Option<i64>,
    futex_address: Option<usize>,
}

#[cfg(target_os = "linux")]
fn snapshot_threads() -> Vec<ProcThread> {
    let Ok(entries) = std::fs::read_dir("/proc/self/task") else {
        return Vec::new();
    };

    let mut threads = Vec::new();
    for entry in entries.flatten() {
        let file_name = entry.file_name();
        let Some(name) = file_name.to_str() else {
            continue;
        };
        let Ok(tid) = name.parse::<i32>() else {
            continue;
        };

        let task_dir = format!("/proc/self/task/{tid}");
        let wait_point = read_proc_file(&format!("{task_dir}/wchan"));
        let syscall = read_proc_file(&format!("{task_dir}/syscall"));
        let (syscall_number, futex_address) = parse_syscall(&syscall);

        threads.push(ProcThread {
            tid,
            wait_point: wait_point.trim().to_owned(),
            syscall_number,
            futex_address,
        });
    }
    threads
}

#[cfg(target_os = "linux")]
fn read_proc_file(path: &str) -> String {
    std::fs::read_to_string(path).unwrap_or_default()
}

#[cfg(target_os = "linux")]
fn parse_syscall(text: &str) -> (Option<i64>, Option<usize>) {
    let tokens: Vec<&str> = text.split_whitespace().collect();
    let number = tokens.first().and_then(|value| value.parse::<i64>().ok());
    let futex_address = tokens
        .get(1)
        .and_then(|value| value.strip_prefix("0x"))
        .and_then(|hex| usize::from_str_radix(hex, 16).ok());
    (number, futex_address)
}

#[cfg(target_os = "linux")]
fn is_lock_wait(thread: &ProcThread) -> bool {
    thread.wait_point.contains("futex") || thread.syscall_number == Some(libc::SYS_futex as i64)
}

#[cfg(target_os = "linux")]
fn wait_signature(thread: &ProcThread) -> String {
    format!(
        "{}:{:?}:{:?}",
        thread.wait_point, thread.syscall_number, thread.futex_address
    )
}

#[cfg(target_os = "linux")]
fn report_key(tids: &[i32]) -> String {
    let mut ids: Vec<u32> = tids.iter().map(|tid| *tid as u32).collect();
    ids.sort_unstable();
    let ids = ids
        .into_iter()
        .map(|tid| tid.to_string())
        .collect::<Vec<_>>()
        .join(",");
    format!("parking-hang:{ids}")
}

#[cfg(target_os = "linux")]
fn make_thread(
    thread: &ProcThread,
    stalled_for: Duration,
    backtrace: Vec<HangFrame>,
) -> HangThread {
    HangThread {
        os_thread_id: thread.tid as u32,
        wait_point: thread.wait_point.clone(),
        syscall_number: thread.syscall_number,
        futex_address: thread.futex_address,
        stalled_for,
        backtrace,
    }
}

const CAPTURE_CHUNK: usize = 64;
const MAX_FRAMES: usize = 128;
const CAPTURE_SIGNAL: libc::c_int = libc::SIGUSR2;

#[cfg(target_os = "linux")]
struct CaptureSlot {
    tid: AtomicI32,
    ready: AtomicBool,
    frame_count: AtomicUsize,
    frames: [AtomicUsize; MAX_FRAMES],
}

#[cfg(target_os = "linux")]
const fn new_capture_slot() -> CaptureSlot {
    CaptureSlot {
        tid: AtomicI32::new(0),
        ready: AtomicBool::new(false),
        frame_count: AtomicUsize::new(0),
        frames: [const { AtomicUsize::new(0) }; MAX_FRAMES],
    }
}

#[cfg(target_os = "linux")]
static CAPTURE_SLOTS: [CaptureSlot; CAPTURE_CHUNK] = [const { new_capture_slot() }; CAPTURE_CHUNK];

#[cfg(target_os = "linux")]
fn capture_backtraces(tids: &[i32]) -> Vec<Vec<HangFrame>> {
    let mut results = vec![Vec::new(); tids.len()];
    install_capture_handler();

    for (chunk_index, chunk) in tids.chunks(CAPTURE_CHUNK).enumerate() {
        for (slot, tid) in CAPTURE_SLOTS.iter().zip(chunk.iter()) {
            slot.ready.store(false, Ordering::Release);
            slot.frame_count.store(0, Ordering::Release);
            slot.tid.store(*tid, Ordering::Release);
        }

        for tid in chunk {
            let result = unsafe { libc::tgkill(libc::getpid(), *tid, CAPTURE_SIGNAL) };
            if result != 0 {
                // The thread may have exited between snapshot and signal.
                continue;
            }
        }

        let deadline = Instant::now() + Duration::from_millis(200);
        loop {
            let ready = CAPTURE_SLOTS
                .iter()
                .take(chunk.len())
                .filter(|slot| slot.ready.load(Ordering::Acquire))
                .count();
            if ready == chunk.len() || Instant::now() >= deadline {
                break;
            }
            thread::sleep(Duration::from_millis(2));
        }

        for (offset, (slot, _tid)) in CAPTURE_SLOTS.iter().zip(chunk.iter()).enumerate() {
            let result_index = chunk_index * CAPTURE_CHUNK + offset;
            if slot.ready.load(Ordering::Acquire) {
                let count = slot.frame_count.load(Ordering::Acquire).min(MAX_FRAMES);
                let addresses = (0..count)
                    .map(|index| slot.frames[index].load(Ordering::Acquire))
                    .collect::<Vec<_>>();
                results[result_index] = resolve_frames(&addresses);
            }
            slot.ready.store(false, Ordering::Release);
            slot.tid.store(0, Ordering::Release);
        }
    }

    results
}

#[cfg(target_os = "linux")]
fn install_capture_handler() {
    static INSTALLED: OnceLock<()> = OnceLock::new();
    INSTALLED.get_or_init(|| {
        let previous =
            unsafe { libc::signal(CAPTURE_SIGNAL, capture_signal_handler as *const () as usize) };
        if previous == libc::SIG_ERR {
            // Capture attempts will time out and return empty stacks. The
            // thread IDs and wait channels remain usable.
        }
    });
}

#[cfg(target_os = "linux")]
extern "C" fn capture_signal_handler(_signum: libc::c_int) {
    let tid = unsafe { libc::syscall(libc::SYS_gettid) } as i32;
    for slot in &CAPTURE_SLOTS {
        if slot.tid.load(Ordering::Relaxed) != tid || slot.ready.load(Ordering::Acquire) {
            continue;
        }

        // Unwind only inside the handler: store raw instruction pointers in
        // the lock-free slot. Symbol resolution happens later on the scanner
        // thread, which keeps the signal context minimal.
        let mut count = 0usize;
        unsafe {
            backtrace::trace_unsynchronized(|frame| {
                if count >= MAX_FRAMES {
                    return false;
                }
                slot.frames[count].store(frame.ip() as usize, Ordering::Release);
                count += 1;
                true
            });
        }
        slot.frame_count.store(count, Ordering::Release);
        slot.ready.store(true, Ordering::Release);
        return;
    }
}

#[cfg(target_os = "linux")]
fn resolve_frames(addresses: &[usize]) -> Vec<HangFrame> {
    addresses
        .iter()
        .map(|address| {
            let mut symbol = String::new();
            backtrace::resolve(*address as *mut std::ffi::c_void, |frame| {
                if let Some(name) = frame.name() {
                    symbol = name.to_string();
                }
            });
            HangFrame {
                address: *address,
                symbol: if symbol.is_empty() {
                    format!("0x{address:x}")
                } else {
                    symbol
                },
            }
        })
        .collect()
}

#[cfg(all(test, target_os = "linux", feature = "hang_detection"))]
mod tests {
    use super::*;

    #[test]
    fn report_key_is_order_independent() {
        assert_eq!(report_key(&[12, 3]), report_key(&[3, 12]));
        assert_eq!(report_key(&[12, 3]), "parking-hang:3,12");
    }

    #[test]
    fn top_function_skips_runtime_frames() {
        let report = HangReport {
            key: "k".into(),
            detected_at: Instant::now(),
            threshold: Duration::ZERO,
            threads: vec![HangThread {
                os_thread_id: 1,
                wait_point: "futex_wait_queue_me".into(),
                syscall_number: Some(libc::SYS_futex as i64),
                futex_address: None,
                stalled_for: Duration::from_millis(10),
                backtrace: vec![
                    HangFrame {
                        address: 1,
                        symbol: "backtrace::trace".into(),
                    },
                    HangFrame {
                        address: 2,
                        symbol: "parking_lot::hang::capture_signal_handler".into(),
                    },
                    HangFrame {
                        address: 3,
                        symbol: "parking_lot::mutex::Mutex::<T>::lock".into(),
                    },
                ],
            }],
        };
        assert_eq!(
            report.threads[0].top_function(),
            Some("parking_lot::mutex::Mutex::<T>::lock")
        );
        assert_eq!(report.os_thread_ids(), vec![1]);
    }

    #[test]
    fn signal_sampler_captures_blocked_thread_stack() {
        let worker_tid = Arc::new(AtomicI32::new(0));
        let sampler_tid = Arc::clone(&worker_tid);
        let handle = thread::spawn(move || {
            sampler_tid.store(current_os_thread_id() as i32, Ordering::Relaxed);
            std::thread::park();
        });

        let deadline = Instant::now() + Duration::from_secs(2);
        while worker_tid.load(Ordering::Relaxed) == 0 && Instant::now() < deadline {
            thread::sleep(Duration::from_millis(10));
        }
        let tid = worker_tid.load(Ordering::Relaxed);
        assert!(tid != 0);
        thread::sleep(Duration::from_millis(100));

        let traces = capture_backtraces(&[tid]);
        assert_eq!(traces.len(), 1);
        assert!(!traces[0].is_empty(), "signal sampling returned no frames");
        let joined = traces[0]
            .iter()
            .map(|frame| frame.symbol.as_str())
            .collect::<Vec<_>>()
            .join(" ");
        assert!(
            joined.contains("hang") || joined.contains("park") || joined.contains("thread"),
            "unexpected frames: {joined}"
        );

        // Unpark and detach the worker so the test process can exit cleanly.
        handle.thread().unpark();
        let _ = handle.join();
    }
}
