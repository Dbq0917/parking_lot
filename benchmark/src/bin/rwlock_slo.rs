use parking_lot::RwLock;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Barrier};
use std::thread;
use std::time::{Duration, Instant};

struct Metrics {
    reads: AtomicUsize,
    writes: AtomicUsize,
    upgrades: AtomicUsize,
    max_read_wait_ns: AtomicU64,
    max_write_wait_ns: AtomicU64,
    max_upgrade_wait_ns: AtomicU64,
    shard_ops: Vec<AtomicUsize>,
}

impl Metrics {
    fn new(shards: usize) -> Arc<Self> {
        Arc::new(Self {
            reads: AtomicUsize::new(0),
            writes: AtomicUsize::new(0),
            upgrades: AtomicUsize::new(0),
            max_read_wait_ns: AtomicU64::new(0),
            max_write_wait_ns: AtomicU64::new(0),
            max_upgrade_wait_ns: AtomicU64::new(0),
            shard_ops: (0..shards).map(|_| AtomicUsize::new(0)).collect(),
        })
    }

    fn record_wait(max: &AtomicU64, wait: Duration) {
        max.fetch_max(wait.as_nanos() as u64, Ordering::Relaxed);
    }
}

fn busy(iterations: usize, mut value: u64) -> u64 {
    for index in 0..iterations {
        value = value.wrapping_add((index as u64 + 1).wrapping_mul(0x9E37_79B9_7F4A_7C15));
        value = value.wrapping_mul(0xBF58_476D_1CE4_E5B9);
    }
    std::hint::black_box(value)
}

fn run_window(
    window_index: usize,
    shards: usize,
    reader_threads: usize,
    writer_threads: usize,
    upgrader_threads: usize,
    seconds: u64,
    inner_work: usize,
    outer_work: usize,
    hold_us: u64,
) -> Result<(), String> {
    let locks: Arc<Vec<RwLock<u64>>> = Arc::new((0..shards).map(|_| RwLock::new(0)).collect());
    let metrics = Metrics::new(shards);
    let stop = Arc::new(AtomicBool::new(false));
    let barrier = Arc::new(Barrier::new(
        reader_threads + writer_threads + upgrader_threads,
    ));
    let mut handles = Vec::new();

    for thread_id in 0..reader_threads {
        let locks = Arc::clone(&locks);
        let metrics = Arc::clone(&metrics);
        let stop = Arc::clone(&stop);
        let barrier = Arc::clone(&barrier);
        handles.push(thread::spawn(move || {
            let mut sequence = thread_id as u64;
            let mut local = 0u64;
            barrier.wait();
            while !stop.load(Ordering::Relaxed) {
                let shard = (sequence as usize * 31 + thread_id) % shards;
                sequence = sequence.wrapping_add(1);
                let start = Instant::now();
                let guard = locks[shard].read();
                Metrics::record_wait(&metrics.max_read_wait_ns, start.elapsed());
                local = busy(inner_work, local.wrapping_add(*guard));
                if hold_us != 0 {
                    thread::sleep(Duration::from_micros(hold_us));
                }
                drop(guard);
                let _ = busy(outer_work, local);
                local = local.wrapping_add(1);
                metrics.reads.fetch_add(1, Ordering::Relaxed);
                metrics.shard_ops[shard].fetch_add(1, Ordering::Relaxed);
            }
        }));
    }

    for thread_id in 0..writer_threads {
        let locks = Arc::clone(&locks);
        let metrics = Arc::clone(&metrics);
        let stop = Arc::clone(&stop);
        let barrier = Arc::clone(&barrier);
        handles.push(thread::spawn(move || {
            let mut sequence = writer_threads as u64 + thread_id as u64;
            let mut local = thread_id as u64;
            barrier.wait();
            while !stop.load(Ordering::Relaxed) {
                let shard = (sequence as usize * 37 + thread_id) % shards;
                sequence = sequence.wrapping_add(1);
                let start = Instant::now();
                let mut guard = locks[shard].write();
                Metrics::record_wait(&metrics.max_write_wait_ns, start.elapsed());
                *guard = busy(inner_work, (*guard).wrapping_add(local));
                if hold_us != 0 {
                    thread::sleep(Duration::from_micros(hold_us));
                }
                drop(guard);
                let _ = busy(outer_work, local);
                local = local.wrapping_add(1);
                metrics.writes.fetch_add(1, Ordering::Relaxed);
                metrics.shard_ops[shard].fetch_add(1, Ordering::Relaxed);
            }
        }));
    }

    for thread_id in 0..upgrader_threads {
        let locks = Arc::clone(&locks);
        let metrics = Arc::clone(&metrics);
        let stop = Arc::clone(&stop);
        let barrier = Arc::clone(&barrier);
        handles.push(thread::spawn(move || {
            let mut sequence = (reader_threads + writer_threads + thread_id) as u64;
            let mut local = thread_id as u64;
            barrier.wait();
            while !stop.load(Ordering::Relaxed) {
                let shard = (sequence as usize * 41 + thread_id) % shards;
                sequence = sequence.wrapping_add(1);
                let start_read = Instant::now();
                let upgradable = locks[shard].upgradable_read();
                Metrics::record_wait(&metrics.max_read_wait_ns, start_read.elapsed());
                local = busy(inner_work / 4, local.wrapping_add(*upgradable));
                let start_upgrade = Instant::now();
                let mut write = parking_lot::RwLockUpgradableReadGuard::upgrade(upgradable);
                Metrics::record_wait(&metrics.max_upgrade_wait_ns, start_upgrade.elapsed());
                *write = busy(inner_work, (*write).wrapping_add(local));
                if hold_us != 0 {
                    thread::sleep(Duration::from_micros(hold_us));
                }
                drop(write);
                let _ = busy(outer_work, local);
                local = local.wrapping_add(1);
                metrics.upgrades.fetch_add(1, Ordering::Relaxed);
                metrics.writes.fetch_add(1, Ordering::Relaxed);
                metrics.shard_ops[shard].fetch_add(1, Ordering::Relaxed);
            }
        }));
    }

    thread::sleep(Duration::from_secs(seconds));
    stop.store(true, Ordering::Relaxed);
    for handle in handles {
        handle.join().map_err(|_| "worker panicked".to_owned())?;
    }

    let reads = metrics.reads.load(Ordering::Relaxed);
    let writes = metrics.writes.load(Ordering::Relaxed);
    let upgrades = metrics.upgrades.load(Ordering::Relaxed);
    let max_read_ms = metrics.max_read_wait_ns.load(Ordering::Relaxed) as f64 / 1_000_000.0;
    let max_write_ms = metrics.max_write_wait_ns.load(Ordering::Relaxed) as f64 / 1_000_000.0;
    let max_upgrade_ms = metrics.max_upgrade_wait_ns.load(Ordering::Relaxed) as f64 / 1_000_000.0;
    let shard17 = metrics
        .shard_ops
        .get(17)
        .map(|count| count.load(Ordering::Relaxed))
        .unwrap_or(0);
    println!(
        "window {window_index} ({seconds:>2}s) shards={shards:>2} threads r{reader_threads}/w{writer_threads}/u{upgrader_threads} work={inner_work}/{outer_work}: \
         reads={reads:>7} ({:>8.0}/s) writes={writes:>7} ({:>8.0}/s) upgrades={upgrades:>6} \
         max_read={max_read_ms:8.3}ms max_write={max_write_ms:8.3}ms max_upgrade={max_upgrade_ms:8.3}ms shard17_ops={shard17}",
        reads as f64 / seconds as f64,
        writes as f64 / seconds as f64,
    );

    if reads < 10_000 * seconds as usize {
        return Err(format!(
            "read throughput below SLO: {reads} < {}",
            10_000 * seconds
        ));
    }
    if writes < 600 * seconds as usize {
        return Err(format!(
            "write throughput below SLO: {writes} < {}",
            600 * seconds
        ));
    }
    if metrics.max_write_wait_ns.load(Ordering::Relaxed) > 20_000_000 {
        return Err(format!(
            "max pure-write wait above 20ms: {max_write_ms:.3}ms"
        ));
    }
    Ok(())
}

fn parse_arg(index: usize, default: usize) -> usize {
    std::env::args()
        .nth(index)
        .and_then(|value| value.parse().ok())
        .unwrap_or(default)
}

fn main() {
    let shards = parse_arg(1, 18);
    let readers = parse_arg(2, 16);
    let writers = parse_arg(3, 4);
    let upgraders = parse_arg(4, 4);
    let seconds = parse_arg(5, 2) as u64;
    let windows = parse_arg(6, 3);
    let inner_work = parse_arg(7, 256);
    let outer_work = parse_arg(8, 256);
    let hold_us = std::env::args()
        .nth(9)
        .and_then(|value| value.parse().ok())
        .unwrap_or(0);

    for window in 1..=windows {
        if let Err(error) = run_window(
            window, shards, readers, writers, upgraders, seconds, inner_work, outer_work, hold_us,
        ) {
            eprintln!("SLO failed in window {window}: {error}");
            std::process::exit(1);
        }
    }
    println!("all {windows} two-second windows passed SLO and all workers joined");
}
