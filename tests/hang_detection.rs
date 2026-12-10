//! End-to-end coverage for the optional `hang_detection` watchdog.
//!
//! The scenarios run the `hang_watch_demo` binary as a separate process so the
//! signal-based stack sampling and the leaked blocked threads stay isolated
//! from the test harness.

#![cfg(feature = "hang_detection")]

use std::process::Command;
use std::time::{Duration, Instant};

const DEMO_BIN: &str = env!("CARGO_BIN_EXE_hang_watch_demo");

fn run_demo(scenario: &str, observe_secs: u64) -> (bool, String) {
    let output = Command::new(DEMO_BIN)
        .args([scenario, &observe_secs.to_string()])
        .output()
        .expect("failed to run hang_watch_demo");
    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    let combined = format!("{stdout}\n{stderr}");
    let passed = output.status.success()
        && combined
            .lines()
            .any(|line| line.contains("HANG_DEMO_RESULT") && line.contains("status=PASS"));
    (passed, combined)
}

fn parse_field_u64(line: &str, field: &str) -> Option<u64> {
    let token = line
        .split_whitespace()
        .find(|token| token.starts_with(&format!("{field}=")))?;
    token[field.len() + 1..].parse().ok()
}

fn result_line(log: &str, scenario: &str) -> String {
    log.lines()
        .filter(|line| line.contains("HANG_DEMO_RESULT"))
        .find(|line| line.contains(&format!("scenario={scenario}")))
        .unwrap_or("")
        .to_owned()
}

#[test]
fn three_hang_forms_are_detected_fast_and_repeatedly() {
    for scenario in ["parking-cycle", "mixed-std", "timed-30s"] {
        let wall_started = Instant::now();
        let (passed, log) = run_demo(scenario, 3);
        let wall = wall_started.elapsed();

        assert!(
            passed,
            "scenario `{scenario}` did not pass its acceptance checks:\n{log}"
        );

        let result = result_line(&log, scenario);
        assert!(
            !result.is_empty(),
            "missing result line for {scenario}: {log}"
        );

        let first_report_ms =
            parse_field_u64(&result, "first_report_ms").expect("first_report_ms present");
        let reports = parse_field_u64(&result, "reports").expect("reports present");

        assert!(
            Duration::from_millis(first_report_ms) <= Duration::from_secs(5),
            "{scenario}: first report took {first_report_ms}ms (limit 5000ms); wall={wall:?}"
        );
        assert!(
            reports >= 2,
            "{scenario}: expected repeated reports, got {reports}"
        );
        assert!(
            result.contains("latency_ok=true")
                && result.contains("repeat_ok=true")
                && result.contains("functions_ok=true")
                && result.contains("tids_ok=true"),
            "{scenario}: a boolean acceptance gate failed: {result}"
        );

        // The evidence log must name real thread IDs and blocking functions.
        assert!(
            log.contains("HANG_DEMO tid="),
            "{scenario}: missing per-thread frames:\n{log}"
        );
        assert!(
            log.to_lowercase().contains("parking_lot"),
            "{scenario}: resolved frames do not mention parking_lot:\n{log}"
        );
        if scenario == "mixed-std" {
            let lower = log.to_lowercase();
            assert!(
                lower.contains("std::sync::mutex")
                    || lower.contains("std4sync5mutex")
                    || lower.contains("sync::mutex"),
                "mixed-std: std::sync::Mutex frame missing:\n{log}"
            );
        }
        if scenario == "timed-30s" {
            let lower = log.to_lowercase();
            assert!(
                lower.contains("try_lock_for")
                    || lower.contains("lock_until")
                    || lower.contains("park_until"),
                "timed-30s: timed wait frame missing:\n{log}"
            );
        }
    }
}

#[test]
fn parking_cycle_reproduces_three_times() {
    for reproduction in 0..3 {
        let (passed, log) = run_demo("parking-cycle", 2);
        assert!(
            passed,
            "parking-cycle reproduction #{reproduction} failed:\n{log}"
        );
        let result = result_line(&log, "parking-cycle");
        let reports = parse_field_u64(&result, "reports").unwrap_or(0);
        assert!(
            reports >= 2,
            "reproduction #{reproduction}: only {reports} reports"
        );
    }
}
