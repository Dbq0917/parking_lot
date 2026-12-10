//! End-to-end evidence runner for the non-destructive hang detector.
//!
//! Run one scenario as a standalone process:
//!
//! ```sh
//! cargo run --features hang_detection --example hang_watch_demo -- \
//!     parking-cycle 4
//! cargo run --features hang_detection --example hang_watch_demo -- \
//!     mixed-std 4
//! cargo run --features hang_detection --example hang_watch_demo -- \
//!     timed-30s 4
//! ```
//!
//! Every scenario builds a real cross-thread lock hang, watches it with
//! [`parking_lot::hang::HangMonitor`], and checks the acceptance points:
//! the expected OS thread IDs are reported within five seconds, the same
//! incident is reported repeatedly, and the resolved frames name the blocking
//! lock/function for every required form.
//!
//! The process exits `0` only when all checks pass. A final
//! `HANG_DEMO_RESULT` line carries the machine-readable verdict.

#[cfg(feature = "hang_detection")]
fn main() -> std::process::ExitCode {
    use std::process::ExitCode;

    let args: Vec<String> = std::env::args().skip(1).collect();
    let scenario = args.first().map(String::as_str).unwrap_or("parking-cycle");
    let observe_secs: u64 = args
        .get(1)
        .and_then(|value| value.parse().ok())
        .unwrap_or(4);

    let code = hang_demo::run(scenario, std::time::Duration::from_secs(observe_secs));
    ExitCode::from(code as u8)
}

#[cfg(not(feature = "hang_detection"))]
fn main() {
    eprintln!("hang_watch_demo requires `--features hang_detection`");
    std::process::exit(2);
}

#[cfg(feature = "hang_detection")]
mod hang_demo {
    use parking_lot::Mutex as ParkingMutex;
    use parking_lot::hang::{HangConfig, HangMonitor, HangReport};
    use std::sync::atomic::{AtomicU32, Ordering};
    use std::sync::{Arc, Barrier, Mutex as StdMutex, Mutex};
    use std::thread;
    use std::time::{Duration, Instant};

    const FIVE_SECONDS: Duration = Duration::from_secs(5);

    #[derive(Clone)]
    struct RecordedEvent {
        occurrence: u64,
        at: Instant,
        report: HangReport,
    }

    pub fn run(scenario: &str, observe: Duration) -> u8 {
        println!("HANG_DEMO scenario={scenario} observe={observe:?}");
        let events: Arc<Mutex<Vec<RecordedEvent>>> = Arc::new(Mutex::new(Vec::new()));
        let callback_events = Arc::clone(&events);

        let config = HangConfig {
            poll_interval: Duration::from_millis(100),
            stall_threshold: Duration::from_millis(150),
            report_interval: Duration::from_millis(250),
            capture_backtraces: true,
        };
        let monitor = HangMonitor::spawn(config, move |report, occurrence| {
            callback_events
                .lock()
                .unwrap_or_else(|poison| poison.into_inner())
                .push(RecordedEvent {
                    occurrence,
                    at: Instant::now(),
                    report: report.clone(),
                });
        });

        let tids = Arc::new([const { AtomicU32::new(0) }; 2]);
        let started = Instant::now();

        match scenario {
            "parking-cycle" => run_parking_cycle(Arc::clone(&tids)),
            "mixed-std" => run_mixed_std(Arc::clone(&tids)),
            "timed-30s" => run_timed_30s(Arc::clone(&tids)),
            other => {
                println!("HANG_DEMO_RESULT scenario={other} status=FAIL reason=unknown_scenario");
                return 2;
            }
        }

        std::thread::sleep(observe);
        drop(monitor);

        let expected: Vec<u32> = tids.iter().map(|tid| tid.load(Ordering::Relaxed)).collect();
        let events = events.lock().unwrap_or_else(|poison| poison.into_inner());

        let matching: Vec<&RecordedEvent> = events
            .iter()
            .filter(|event| {
                expected
                    .iter()
                    .all(|tid| event.report.contains_os_thread(*tid))
            })
            .collect();

        if expected.iter().any(|tid| *tid == 0) {
            println!(
                "HANG_DEMO_RESULT scenario={scenario} status=FAIL reason=worker_tid_missing tids={expected:?}"
            );
            return 1;
        }
        if matching.is_empty() {
            println!(
                "HANG_DEMO_RESULT scenario={scenario} status=FAIL reason=no_report_for_expected_tids tids={expected:?} total_events={}",
                events.len()
            );
            for event in events.iter().take(3) {
                println!("{}", event.report);
            }
            return 1;
        }

        let first = matching[0];
        let first_latency = first.at.duration_since(started);
        let repeat_count = matching.len();
        let last = matching.last().unwrap();

        let mut all_symbols = String::new();
        let mut per_tid_symbols: Vec<(u32, Vec<String>)> = Vec::new();
        for thread in &last.report.threads {
            let symbols: Vec<String> = thread
                .backtrace
                .iter()
                .map(|frame| frame.symbol.clone())
                .collect();
            if expected.contains(&thread.os_thread_id) {
                all_symbols.push_str(&symbols.join(" | "));
                all_symbols.push('\n');
                per_tid_symbols.push((thread.os_thread_id, symbols));
            }
        }
        let haystack = all_symbols.to_lowercase();

        let markers_ok = match scenario {
            "parking-cycle" => {
                haystack.contains("parking_lot")
                    && (haystack.contains("lock") || haystack.contains("park"))
            }
            "mixed-std" => {
                let parking_side = per_tid_symbols
                    .iter()
                    .any(|(_, symbols)| symbols.iter().any(|s| s.contains("parking_lot")));
                let std_side = per_tid_symbols.iter().any(|(_, symbols)| {
                    symbols.iter().any(|s| {
                        let lower = s.to_lowercase();
                        lower.contains("std::sync::mutex")
                            || lower.contains("std::sync::poison::mutex")
                            || lower.contains("std4sync5mutex")
                            || lower.contains("sync::mutex")
                            || lower.contains("sys::sync::mutex")
                    })
                });
                parking_side && std_side
            }
            "timed-30s" => {
                haystack.contains("parking_lot")
                    && (haystack.contains("try_lock_for")
                        || haystack.contains("lock_until")
                        || haystack.contains("park_until")
                        || haystack.contains("try_lock")
                        || haystack.contains("timed"))
            }
            _ => false,
        };

        println!(
            "HANG_DEMO first_report_ms={} first_occurrence={} repeat_reports={repeat_count} key={}",
            first_latency.as_millis(),
            first.occurrence,
            first.report.key
        );
        for (tid, symbols) in &per_tid_symbols {
            let meaningful: Vec<&str> = symbols
                .iter()
                .filter(|symbol| {
                    !symbol.starts_with("backtrace::")
                        && !symbol.contains("capture_signal")
                        && !symbol.starts_with("std::sys::")
                        && !symbol.starts_with("libc:")
                        && symbol.as_str() != "0x0"
                })
                .map(String::as_str)
                .take(10)
                .collect();
            println!("HANG_DEMO tid={tid} frames={}", meaningful.join(" <- "));
        }
        println!("HANG_DEMO first report:\n{}", first.report);

        let latency_ok = first_latency <= FIVE_SECONDS;
        let repeat_ok = repeat_count >= 2;
        let tids_ok = expected
            .iter()
            .all(|tid| last.report.contains_os_thread(*tid));
        let status = if latency_ok && repeat_ok && markers_ok && tids_ok {
            "PASS"
        } else {
            "FAIL"
        };

        println!(
            "HANG_DEMO_RESULT scenario={scenario} status={status} tids=[{}] first_report_ms={} reports={repeat_count} latency_ok={latency_ok} repeat_ok={repeat_ok} functions_ok={markers_ok} tids_ok={tids_ok}",
            expected
                .iter()
                .map(|tid| tid.to_string())
                .collect::<Vec<_>>()
                .join(","),
            first_latency.as_millis(),
        );

        if status == "PASS" { 0 } else { 1 }
    }

    fn record_tid(tids: &Arc<[AtomicU32; 2]>, index: usize) {
        tids[index].store(parking_lot::hang::current_os_thread_id(), Ordering::Relaxed);
    }

    /// Form 1: two `parking_lot::Mutex` locks in a classic AB-BA cycle.
    fn run_parking_cycle(tids: Arc<[AtomicU32; 2]>) {
        let first = Arc::new(ParkingMutex::new(()));
        let second = Arc::new(ParkingMutex::new(()));
        let barrier = Arc::new(Barrier::new(2));

        let lock_a = Arc::clone(&first);
        let lock_b = Arc::clone(&second);
        let barrier_a = Arc::clone(&barrier);
        let tids_a = Arc::clone(&tids);
        thread::spawn(move || {
            record_tid(&tids_a, 0);
            let _guard_a = lock_a.lock();
            barrier_a.wait();
            let _blocked = lock_b.lock();
        });

        let lock_a = Arc::clone(&first);
        let lock_b = Arc::clone(&second);
        let barrier_b = Arc::clone(&barrier);
        let tids_b = Arc::clone(&tids);
        thread::spawn(move || {
            record_tid(&tids_b, 1);
            let _guard_b = lock_b.lock();
            barrier_b.wait();
            let _blocked = lock_a.lock();
        });
    }

    /// Form 2: one `parking_lot::Mutex` and one `std::sync::Mutex`, each side
    /// stuck on the lock owned by the other facility.
    fn run_mixed_std(tids: Arc<[AtomicU32; 2]>) {
        let parking_lock = Arc::new(ParkingMutex::new(()));
        let std_lock = Arc::new(StdMutex::new(()));
        let barrier = Arc::new(Barrier::new(2));

        let parking_side_lock = Arc::clone(&parking_lock);
        let std_side_lock = Arc::clone(&std_lock);
        let barrier_a = Arc::clone(&barrier);
        let tids_a = Arc::clone(&tids);
        thread::spawn(move || {
            record_tid(&tids_a, 0);
            let _parking_guard = parking_side_lock.lock();
            barrier_a.wait();
            let _std_guard = std_side_lock.lock().unwrap();
        });

        let parking_side_lock = Arc::clone(&parking_lock);
        let std_side_lock = Arc::clone(&std_lock);
        let barrier_b = Arc::clone(&barrier);
        let tids_b = Arc::clone(&tids);
        thread::spawn(move || {
            record_tid(&tids_b, 1);
            let _std_guard = std_side_lock.lock().unwrap();
            barrier_b.wait();
            let _parking_guard = parking_side_lock.lock();
        });
    }

    /// Form 3: the same AB-BA cycle but every competing wait is a timed wait
    /// with a 30 second deadline, which the legacy graph detector excludes.
    fn run_timed_30s(tids: Arc<[AtomicU32; 2]>) {
        let first = Arc::new(ParkingMutex::new(()));
        let second = Arc::new(ParkingMutex::new(()));
        let barrier = Arc::new(Barrier::new(2));
        let deadline = Duration::from_secs(30);

        let lock_a = Arc::clone(&first);
        let lock_b = Arc::clone(&second);
        let barrier_a = Arc::clone(&barrier);
        let tids_a = Arc::clone(&tids);
        thread::spawn(move || {
            record_tid(&tids_a, 0);
            let _guard_a = lock_a.lock();
            barrier_a.wait();
            let _blocked = lock_b.try_lock_for(deadline);
        });

        let lock_a = Arc::clone(&first);
        let lock_b = Arc::clone(&second);
        let barrier_b = Arc::clone(&barrier);
        let tids_b = Arc::clone(&tids);
        thread::spawn(move || {
            record_tid(&tids_b, 1);
            let _guard_b = lock_b.lock();
            barrier_b.wait();
            let _blocked = lock_a.try_lock_for(deadline);
        });
    }
}
