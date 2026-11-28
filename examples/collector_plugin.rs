//! Example collector plugin for `perfratio --collector-plugin` (protocol 1,
//! `docs/specs/collector-plugins.md`).
//!
//! It measures the time between `start` and `stop` as `elapsed` and counts runs as `runs`.
//! A real collector would read a sensor in the same places.
//!
//! The variable `EXAMPLE_COLLECTOR_MODE` makes it misbehave, so that the tests can check how
//! perfratio reacts: `bad_hello`, `undeclared`, `error`, `exit_at_start`, `nan`, `unsolicited`,
//! `unsolicited_read` (a second line with the `read` reply), `late_line` (a second line sent
//! after the `read` reply, once the file named by `EXAMPLE_COLLECTOR_LATE_AFTER` exists, which is
//! after perfratio stopped waiting for one; without the variable, 100 ms after the reply).
//!
//! ```text
//! cargo build --example collector_plugin
//! perfratio --collector-plugin target/debug/examples/collector_plugin 'sleep 0.1'
//! ```

use std::io::{BufRead, Write};
use std::time::Instant;

use serde_json::{json, Value};

fn main() {
    // `collector_plugin signal`: used as `--cleanup` by the tests. Creates the file named by
    // `EXAMPLE_COLLECTOR_LATE_AFTER`, then stays busy for 0.3 s, on every platform.
    if std::env::args().nth(1).as_deref() == Some("signal") {
        if let Some(path) = std::env::var_os("EXAMPLE_COLLECTOR_LATE_AFTER") {
            let _ = std::fs::write(path, b"");
        }
        std::thread::sleep(std::time::Duration::from_millis(300));
        return;
    }
    let mode = std::env::var("EXAMPLE_COLLECTOR_MODE").unwrap_or_default();
    let stdin = std::io::stdin();
    let mut stdout = std::io::stdout().lock();
    let mut started: Option<Instant> = None;
    let mut elapsed: Option<f64> = None;
    let mut runs = 0u64;

    for line in stdin.lock().lines() {
        let Ok(line) = line else { return };
        let Ok(request) = serde_json::from_str::<Value>(&line) else {
            return;
        };
        let reply = match request["type"].as_str() {
            Some("hello") if mode == "bad_hello" => json!({"type": "hello", "protocol": 99}),
            Some("hello") => json!({
                "type": "hello",
                "protocol": 1,
                "name": "example",
                "metrics": [
                    {"id": "elapsed", "unit": "s", "direction": "lower_is_better",
                     "kind": "measured", "scope": "process"},
                    {"id": "runs", "unit": "count", "direction": "neutral"}
                ]
            }),
            Some("start") if mode == "exit_at_start" => return,
            Some("start") => {
                started = Some(Instant::now());
                runs += 1;
                if mode == "unsolicited" {
                    // a second line that answers no request
                    let _ = writeln!(stdout, "{}", json!({"type": "ok"}));
                }
                json!({"type": "ok"})
            }
            Some("stop") => {
                elapsed = started.take().map(|s| s.elapsed().as_secs_f64());
                json!({"type": "ok"})
            }
            Some("read") if mode == "error" => {
                json!({"type": "error", "message": "sensor offline"})
            }
            Some("read") if mode == "undeclared" => {
                json!({"type": "metrics", "values": {"surprise": 1}})
            }
            Some("read") if mode == "nan" => {
                json!({"type": "metrics", "values": {"elapsed": "NaN"}})
            }
            Some("read") => {
                let reply =
                    json!({"type": "metrics", "values": {"elapsed": elapsed, "runs": runs}});
                if mode == "unsolicited_read" {
                    // a second line, sent with the reply
                    let _ = writeln!(stdout, "{reply}");
                }
                reply
            }
            Some("shutdown") => return,
            _ => json!({"type": "error", "message": "unknown request"}),
        };
        if writeln!(stdout, "{reply}")
            .and_then(|()| stdout.flush())
            .is_err()
        {
            return;
        }
        if mode == "late_line" && request["type"] == "read" {
            match std::env::var_os("EXAMPLE_COLLECTOR_LATE_AFTER") {
                // wait for the signal file (at most 10 s) instead of guessing a delay
                Some(signal) => {
                    let give_up = Instant::now() + std::time::Duration::from_secs(10);
                    while !std::path::Path::new(&signal).exists() && Instant::now() < give_up {
                        std::thread::sleep(std::time::Duration::from_millis(5));
                    }
                }
                None => std::thread::sleep(std::time::Duration::from_millis(100)),
            }
            let _ = writeln!(stdout, "{}", json!({"type": "ok"}));
            let _ = stdout.flush();
        }
    }
}
