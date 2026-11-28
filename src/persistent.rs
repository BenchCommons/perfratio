//! Persistent process mode (`--persistent`), see `docs/specs/persistent-mode.md`.
//!
//! perfratio starts the command once and drives every iteration through a
//! versioned line protocol on the child's stdin and stdout. Time stamps and the
//! `hello` line are the wire format of the region protocol (`region.rs`): an
//! iteration is the region `iteration`, so [`crate::region::parse`] reads it.
//!
//! ```text
//! perfratio -> program (stdin)       run <n>   |   quit
//! program -> perfratio (stdout)      @perfratio hello 1 [<sdk-id>]      once, when ready
//!                                    @perfratio start iteration <t_ns>
//!                                    @perfratio stop iteration <t_ns>
//!                                    @perfratio done <n>   |   @perfratio fail <n> <message>
//! ```
//!
//! Stdout lines without the `@perfratio ` prefix are the program's own output
//! and are discarded.

use std::io::{BufRead, BufReader, Read, Write};
use std::process::{Child, ChildStdin, ExitStatus, Stdio};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError};
use std::sync::Mutex;
use std::time::{Duration, Instant};

use anyhow::{anyhow, bail, Context, Result};
use serde::{Deserialize, Serialize};

use crate::benchmark::executor::{BenchmarkIteration, Executor};
use crate::benchmark::timing_result::TimingResult;
use crate::command::Command;
use crate::options::{CmdFailureAction, CommandOutputPolicy, Options};
use crate::util::units::Second;

/// The protocol version this perfratio speaks (the same number as the region protocol).
pub const PROTOCOL_VERSION: u32 = crate::region::PROTOCOL_VERSION;
/// Environment variable that tells the program it runs in persistent mode.
pub const ENV_PROTOCOL: &str = "PERFRATIO_PERSISTENT_PROTOCOL";
/// Prefix of every protocol line the program writes to stdout.
pub const LINE_PREFIX: &str = "@perfratio ";
/// Region whose interval is the time of one iteration.
pub const ITERATION_REGION: &str = "iteration";
/// How long the program may take to say `hello`.
const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(60);
/// How long the program may take to exit after `quit`.
const QUIT_GRACE: Duration = Duration::from_secs(2);
/// Fewer iterations cannot tell warm-up from noise.
pub const MIN_ITERATIONS: usize = 10;
/// Width of the rolling median.
const WINDOW: usize = 5;
/// Relative band around the steady-state median that counts as steady.
const RELATIVE_BAND: f64 = 0.10;

/// Outcome of the warm-up analysis of one benchmark.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SteadyStatus {
    /// The series reaches a steady state in its first half.
    SteadyState,
    /// The second half is still drifting or the series settles too late.
    NoSteadyState,
    /// Fewer than [`MIN_ITERATIONS`] iterations.
    TooFewIterations,
}

/// Statistics of the iterations after the warm-up phase, in seconds.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SteadyState {
    /// Index of the first steady iteration (0-based, among the measured iterations).
    pub first_iteration: usize,
    pub count: usize,
    pub mean: Second,
    pub stddev: Option<Second>,
    pub min: Second,
    pub max: Second,
}

/// Result of [`analyze`].
#[derive(Debug, Clone, PartialEq)]
pub struct Analysis {
    pub status: SteadyStatus,
    /// Iterations before the steady state; `None` unless the status is `steady_state`.
    pub warmup_iterations: Option<usize>,
    pub steady_state: Option<SteadyState>,
}

fn median(values: &[f64]) -> f64 {
    let mut sorted = values.to_vec();
    sorted.sort_by(|a, b| a.total_cmp(b));
    let n = sorted.len();
    if n % 2 == 1 {
        sorted[n / 2]
    } else {
        (sorted[n / 2 - 1] + sorted[n / 2]) / 2.0
    }
}

/// Detect the warm-up phase of a series of iteration times.
///
/// The steady-state level is the median of the second half. An iteration belongs to the
/// warm-up when the rolling median (window 5) around it lies outside the band
/// `max(10% of the level, 3 sigma)`. The warm-up ends after the
/// last such window. A second half whose own halves differ by more than the drift band is still
/// drifting, and a warm-up that reaches into the second half never settles: both give
/// `no_steady_state`.
pub fn analyze(times: &[Second]) -> Analysis {
    let n = times.len();
    if n < MIN_ITERATIONS {
        return Analysis {
            status: SteadyStatus::TooFewIterations,
            warmup_iterations: None,
            steady_state: None,
        };
    }
    let none = Analysis {
        status: SteadyStatus::NoSteadyState,
        warmup_iterations: None,
        steady_state: None,
    };
    let tail = &times[n / 2..];
    let level = median(tail);
    // noise of the steady phase from consecutive differences: a drift or a step moves the
    // differences by a constant, so unlike the spread of the values they do not inflate it
    let steps: Vec<f64> = tail.windows(2).map(|w| w[1] - w[0]).collect();
    let step_median = median(&steps);
    let step_deviations: Vec<f64> = steps.iter().map(|d| (d - step_median).abs()).collect();
    let sigma = 1.4826 * median(&step_deviations) / std::f64::consts::SQRT_2;
    let floor = RELATIVE_BAND * level.abs();
    let band = floor.max(3.0 * sigma);
    let half = tail.len() / 2;
    let drift_band = floor.max(3.0 * 1.77 * sigma / (half as f64).sqrt());
    if (median(&tail[..half]) - median(&tail[half..])).abs() > drift_band {
        return none;
    }
    let last_bad = (0..=n - WINDOW)
        .rev()
        .find(|&j| (median(&times[j..j + WINDOW]) - level).abs() > band);
    let first = last_bad.map_or(0, |j| j + WINDOW / 2 + 1);
    if first >= n / 2 {
        return none;
    }
    let steady = &times[first..];
    let count = steady.len();
    let mean = steady.iter().sum::<f64>() / count as f64;
    let stddev = (count > 1).then(|| {
        (steady.iter().map(|t| (t - mean).powi(2)).sum::<f64>() / (count - 1) as f64).sqrt()
    });
    Analysis {
        status: SteadyStatus::SteadyState,
        warmup_iterations: Some(first),
        steady_state: Some(SteadyState {
            first_iteration: first,
            count,
            mean,
            stddev,
            min: steady.iter().copied().fold(f64::INFINITY, f64::min),
            max: steady.iter().copied().fold(f64::NEG_INFINITY, f64::max),
        }),
    }
}

/// `results[].iterations`: the persistent-mode summary of a benchmark.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct IterationsReport {
    /// Persistent protocol version spoken.
    pub protocol: u32,
    /// Identifier the SDK sent in its `hello`, if any.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sdk: Option<String>,
    /// Number of measured iterations (the length of `times`).
    pub count: usize,
    pub status: SteadyStatus,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub warmup_iterations: Option<usize>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub steady_state: Option<SteadyState>,
}

impl IterationsReport {
    pub fn from_times(times: &[Second], sdk: Option<String>) -> Self {
        let analysis = analyze(times);
        IterationsReport {
            protocol: PROTOCOL_VERSION,
            sdk,
            count: times.len(),
            status: analysis.status,
            warmup_iterations: analysis.warmup_iterations,
            steady_state: analysis.steady_state,
        }
    }
}

/// What one iteration reported.
#[derive(Debug, Clone, PartialEq)]
pub enum Outcome {
    Done(Second),
    /// The message and the interval the program reported before failing, if any.
    Failed(String, Option<Second>),
}

/// Turn the lines of one response (prefix removed, `done`/`fail` last) into an outcome.
/// Pure so the protocol is testable without a process.
pub fn parse_response(lines: &[String], expected: u64) -> Result<Outcome> {
    let (last, events) = lines
        .split_last()
        .ok_or_else(|| anyhow!("persistent protocol: empty response"))?;
    let mut parts = last.splitn(3, ' ');
    let kind = parts.next().unwrap_or_default();
    let number: u64 = parts.next().and_then(|n| n.parse().ok()).ok_or_else(|| {
        anyhow!(
            "persistent protocol: '{}' needs the iteration number",
            crate::region::shorten(last)
        )
    })?;
    if number != expected {
        bail!("persistent protocol: the program answered iteration {number}, expected {expected}");
    }
    let text = || {
        let mut text = format!("hello {PROTOCOL_VERSION}\n");
        for line in events {
            text.push_str(line);
            text.push('\n');
        }
        text
    };
    let seconds = || -> Result<Second> {
        let report = crate::region::parse(&text())?.expect("a hello line is present");
        report
            .regions
            .get(ITERATION_REGION)
            .map(|t| t.seconds)
            .ok_or_else(|| {
                anyhow!(
                    "iteration {expected} reported no '{ITERATION_REGION}' interval: send \
                     'start {ITERATION_REGION} <t_ns>' and 'stop {ITERATION_REGION} <t_ns>' \
                     before 'done'"
                )
            })
    };
    match kind {
        "done" => Ok(Outcome::Done(seconds()?)),
        "fail" => Ok(Outcome::Failed(
            parts.next().unwrap_or("").to_string(),
            seconds().ok(),
        )),
        other => bail!(
            "persistent protocol: unexpected '{}' instead of done/fail",
            crate::region::shorten(other)
        ),
    }
}

/// Longest protocol line accepted from the program (bytes, newline included).
pub const MAX_LINE: usize = 64 * 1024;

/// Converts `bytes[..max]` to text, backing the cut up to a UTF-8 boundary so a multibyte
/// character split by the limit is dropped instead of turned into U+FFFD. The result is at most
/// `max` bytes: invalid bytes inside the text are replaced, then the text is cut again if needed.
fn lossy_cut(bytes: &[u8], max: usize) -> String {
    let mut end = max.min(bytes.len());
    if let Err(e) = std::str::from_utf8(&bytes[..end]) {
        if e.error_len().is_none() {
            end = e.valid_up_to();
        }
    }
    let mut text = String::from_utf8_lossy(&bytes[..end]).into_owned();
    if text.len() > max {
        let mut cut = max;
        while !text.is_char_boundary(cut) {
            cut -= 1;
        }
        text.truncate(cut);
    }
    text
}

/// Reads the lines of the program's stdout and sends the protocol messages (the lines with
/// [`LINE_PREFIX`]). Memory stays bounded: a `fail` line longer than [`MAX_LINE`] is
/// cut to [`MAX_LINE`] bytes and accepted, any other protocol line that long is reported as an
/// error and ends the reading, and any other long line (ordinary program
/// output) is skipped without being kept.
fn read_protocol_lines<R: BufRead>(mut reader: R, tx: &mpsc::Sender<Result<String, String>>) {
    let mut buffer = Vec::new();
    loop {
        buffer.clear();
        let Ok(read) = (&mut reader)
            .take(MAX_LINE as u64 + 1)
            .read_until(b'\n', &mut buffer)
        else {
            return;
        };
        if read == 0 {
            return;
        }
        if buffer.len() > MAX_LINE && buffer.last() != Some(&b'\n') {
            let fail = format!("{LINE_PREFIX}fail ");
            if buffer.starts_with(fail.as_bytes()) {
                // a failure message is only text: keep the cut start, drop the rest
                let text = lossy_cut(&buffer, MAX_LINE);
                let message = text.strip_prefix(LINE_PREFIX).unwrap_or(&text).trim_end();
                if tx.send(Ok(message.to_string())).is_err() {
                    return;
                }
            } else if buffer.starts_with(LINE_PREFIX.as_bytes()) {
                let _ = tx.send(Err(format!("a line is longer than {MAX_LINE} bytes")));
                return;
            }
            // not ours: drop the rest of the line
            loop {
                let (skip, found) = match reader.fill_buf() {
                    Ok([]) | Err(_) => return,
                    Ok(chunk) => match chunk.iter().position(|&b| b == b'\n') {
                        Some(i) => (i + 1, true),
                        None => (chunk.len(), false),
                    },
                };
                reader.consume(skip);
                if found {
                    break;
                }
            }
            continue;
        }
        let line = String::from_utf8_lossy(&buffer);
        if let Some(message) = line.trim_end().strip_prefix(LINE_PREFIX) {
            if tx.send(Ok(message.to_string())).is_err() {
                return;
            }
        }
    }
}

/// The started program.
struct Process {
    child: Child,
    stdin: Option<ChildStdin>,
    /// Registered while the process lives, so that the sweep for orphans that runs after
    /// every hook (prepare, conclude) does not take it for a leftover and kill it.
    /// `shutdown` finishes it, which also sweeps the orphans the hooks left behind.
    #[cfg(unix)]
    tracked: Option<crate::timer::tree::Tracked>,
    lines: Receiver<Result<String, String>>,
    sdk: Option<String>,
    next: u64,
}

impl Process {
    fn start(mut command: std::process::Command, stderr: Stdio) -> Result<Self> {
        command
            .env(ENV_PROTOCOL, PROTOCOL_VERSION.to_string())
            .env(crate::region::ENV_PROTOCOL, PROTOCOL_VERSION.to_string())
            .env_remove(crate::region::ENV_FILE)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(stderr);
        #[cfg(unix)]
        {
            use std::os::unix::process::CommandExt;
            // own process group, so a kill also reaches the children of the program
            command.process_group(0);
        }
        #[cfg(unix)]
        let spawning = crate::timer::tree::before_spawn();
        let mut child = command
            .spawn()
            .context("Could not start the persistent process")?;
        #[cfg(unix)]
        let tracked = spawning.spawned(child.id() as usize);
        let stdin = child.stdin.take();
        let stdout = child.stdout.take().expect("stdout is piped");
        let (tx, lines) = mpsc::channel();
        std::thread::spawn(move || read_protocol_lines(BufReader::new(stdout), &tx));
        let mut process = Process {
            child,
            stdin,
            #[cfg(unix)]
            tracked: Some(tracked),
            lines,
            sdk: None,
            next: 0,
        };
        let hello = process
            .next_line(Some(Instant::now() + HANDSHAKE_TIMEOUT))
            .context("The persistent process did not say 'hello'. Does it use the perfratio persistent SDK (see docs/specs/persistent-mode.md)?")?;
        if !hello.starts_with("hello ") {
            bail!(
                "persistent protocol: expected 'hello {PROTOCOL_VERSION}' first, got '{}'",
                crate::region::shorten(&hello)
            );
        }
        let report = crate::region::parse(&format!("{hello}\n"))?.expect("hello was parsed");
        process.sdk = report.sdk;
        Ok(process)
    }

    fn next_line(&mut self, deadline: Option<Instant>) -> Result<String> {
        loop {
            match self.lines.recv_timeout(Duration::from_millis(50)) {
                Ok(Ok(line)) => return Ok(line),
                Ok(Err(reason)) => {
                    self.kill();
                    bail!("persistent protocol: {reason}");
                }
                Err(RecvTimeoutError::Timeout) => {
                    if deadline.is_some_and(|d| Instant::now() >= d) {
                        self.kill();
                        bail!("the persistent process did not answer in time");
                    }
                }
                Err(RecvTimeoutError::Disconnected) => {
                    let status = self.child.wait().ok();
                    bail!(
                        "the persistent process exited{} before it answered",
                        status.map_or(String::new(), |s| format!(" ({s})"))
                    );
                }
            }
        }
    }

    fn iterate(&mut self, timeout: Option<Duration>) -> Result<Outcome> {
        let number = self.next;
        self.next += 1;
        let deadline = timeout.map(|t| Instant::now() + t);
        let stdin = self.stdin.as_mut().expect("stdin is open while running");
        writeln!(stdin, "run {number}")
            .and_then(|_| stdin.flush())
            .map_err(|e| anyhow!("could not send iteration {number}: {e}"))?;
        let mut lines = Vec::new();
        loop {
            let line = self.next_line(deadline)?;
            let terminal = line.starts_with("done ") || line.starts_with("fail ");
            lines.push(line);
            if terminal {
                return parse_response(&lines, number);
            }
        }
    }

    /// SIGKILL to the process group created by `process_group(0)` (unix only).
    fn kill_group(&self) {
        #[cfg(unix)]
        // SAFETY: signals the group created by process_group(0); no memory is touched.
        unsafe {
            libc::kill(-(self.child.id() as libc::pid_t), libc::SIGKILL);
        }
    }

    fn kill(&mut self) {
        self.kill_group();
        let _ = self.child.kill();
    }

    fn shutdown(&mut self) {
        self.stop();
        // Unregister, then sweep the orphans left by the hooks, now that nothing else is active
        #[cfg(unix)]
        if let Some(tracked) = self.tracked.take() {
            tracked.finish(None);
        }
    }

    fn stop(&mut self) {
        if let Some(mut stdin) = self.stdin.take() {
            let _ = writeln!(stdin, "quit");
        }
        let deadline = Instant::now() + QUIT_GRACE;
        while Instant::now() < deadline {
            if matches!(self.child.try_wait(), Ok(Some(_))) {
                // the program left by itself: its children may still be running
                self.kill_group();
                return;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        self.kill();
        let _ = self.child.wait();
    }
}

impl Drop for Process {
    fn drop(&mut self) {
        self.shutdown();
    }
}

fn exit_status(code: i32) -> ExitStatus {
    #[cfg(unix)]
    {
        use std::os::unix::process::ExitStatusExt;
        ExitStatus::from_raw(code << 8)
    }
    #[cfg(windows)]
    {
        use std::os::windows::process::ExitStatusExt;
        ExitStatus::from_raw(code as u32)
    }
}

/// Runs warm-up and benchmark iterations in one long-lived process per command and leaves
/// every other run (setup, prepare, conclude, cleanup) to `inner`.
pub struct PersistentExecutor<'a> {
    inner: Box<dyn Executor + 'a>,
    options: &'a Options,
    /// The process of the benchmark that is running: command line and process
    current: Mutex<Option<(String, Process)>>,
}

impl<'a> PersistentExecutor<'a> {
    pub fn new(inner: Box<dyn Executor + 'a>, options: &'a Options) -> Self {
        PersistentExecutor {
            inner,
            options,
            current: Mutex::new(None),
        }
    }
}

impl Executor for PersistentExecutor<'_> {
    fn run_command_and_measure(
        &self,
        command: &Command<'_>,
        iteration: BenchmarkIteration,
        command_failure_action: Option<CmdFailureAction>,
        output_policy: &CommandOutputPolicy,
    ) -> Result<(TimingResult, ExitStatus)> {
        if matches!(
            iteration,
            BenchmarkIteration::NonBenchmarkRun | BenchmarkIteration::Hook { .. }
        ) {
            return self.inner.run_command_and_measure(
                command,
                iteration,
                command_failure_action,
                output_policy,
            );
        }
        let key = command.get_command_line();
        let mut current = self.current.lock().unwrap_or_else(|e| e.into_inner());
        if current.as_ref().is_none_or(|(k, _)| *k != key) {
            // the previous benchmark is over: stop its process before the next one starts
            *current = None;
            let stderr = match output_policy {
                CommandOutputPolicy::Inherit => Stdio::inherit(),
                _ => Stdio::null(),
            };
            *current = Some((key, Process::start(command.get_command()?, stderr)?));
        }
        let (_, process) = current.as_mut().expect("process was started");
        let started = Instant::now();
        let outcome = process.iterate(self.options.timeout)?;
        let round_trip = started.elapsed().as_secs_f64();
        let sdk = process.sdk.clone();
        let (seconds, status) = match outcome {
            Outcome::Done(seconds) => (seconds, exit_status(0)),
            Outcome::Failed(message, reported) => {
                let action = command_failure_action
                    .unwrap_or_else(|| self.options.command_failure_action.clone());
                let ignored = match action {
                    CmdFailureAction::RaiseError => false,
                    CmdFailureAction::IgnoreAllFailures => true,
                    CmdFailureAction::IgnoreSpecificFailures(codes) => codes.contains(&1),
                };
                if !ignored {
                    bail!(
                        "The persistent process reported a failed iteration: {}. Use \
                         '-i' to ignore failures.",
                        crate::region::shorten(&message)
                    );
                }
                // A failed iteration was still measured: use the interval the program
                // reported, else the wall time of the round trip (never a made-up 0.0).
                (reported.unwrap_or(round_trip), exit_status(1))
            }
        };
        Ok((
            TimingResult {
                time_real: seconds,
                time_total: seconds,
                region_sdk: sdk,
                ..Default::default()
            },
            status,
        ))
    }

    fn calibrate(&mut self) -> Result<()> {
        self.inner.calibrate()
    }

    fn time_overhead(&self) -> Second {
        // the program times the iteration itself: no shell and no spawn is involved
        0.0
    }

    fn uses_shell(&self) -> bool {
        false
    }

    fn floor(&self) -> crate::calibration::FloorState {
        self.inner.floor()
    }

    fn set_floor(&mut self, floor: crate::calibration::FloorState) {
        self.inner.set_floor(floor)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn lines(items: &[&str]) -> Vec<String> {
        items.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn program_text_in_protocol_errors_is_escaped_and_cut() {
        let long = "x".repeat(500);
        let e = parse_response(&lines(&[&format!("bad\x1b[31m {long}")]), 1)
            .unwrap_err()
            .to_string();
        assert!(!e.contains('\x1b') && e.len() < 200, "{e}");
        let e = parse_response(&lines(&["\x1b]0;pwned\x07 1"]), 1)
            .unwrap_err()
            .to_string();
        assert!(!e.contains('\x1b') && !e.contains('\x07'), "{e}");
        let e = parse_response(&lines(&[&format!("{long} 1")]), 1)
            .unwrap_err()
            .to_string();
        assert!(e.contains("...") && e.len() < 200, "{e}");
    }

    fn read_all(input: &[u8]) -> Vec<Result<String, String>> {
        let (tx, rx) = mpsc::channel();
        read_protocol_lines(std::io::Cursor::new(input.to_vec()), &tx);
        drop(tx);
        rx.iter().collect()
    }

    #[test]
    fn an_oversized_protocol_line_is_an_error() {
        let mut input = format!("{LINE_PREFIX}hello 1\n").into_bytes();
        input.extend(LINE_PREFIX.bytes());
        input.extend(std::iter::repeat_n(b'a', MAX_LINE * 3));
        input.extend(b"\n");
        let got = read_all(&input);
        assert_eq!(got.len(), 2);
        assert!(got[0].is_ok());
        assert!(got[1].as_ref().unwrap_err().contains("longer than"));
    }

    #[test]
    fn an_oversized_fail_line_is_truncated_not_fatal() {
        let mut input = format!("{LINE_PREFIX}fail 3 ").into_bytes();
        input.extend(std::iter::repeat_n(b'a', MAX_LINE * 3));
        input.extend(format!("\n{LINE_PREFIX}done 4\n").bytes());
        let got = read_all(&input);
        assert_eq!(got.len(), 2);
        let message = got[0].as_ref().unwrap();
        assert!(message.starts_with("fail 3 aaa"));
        assert!(message.len() <= MAX_LINE);
        assert_eq!(got[1].as_ref().unwrap(), "done 4");
    }

    #[test]
    fn a_fail_cut_inside_a_multibyte_char_backs_up() {
        for ch in ["é", "😀"] {
            for back in 1..ch.len() {
                let head = format!("{LINE_PREFIX}fail 3 ");
                let mut input = head.clone().into_bytes();
                // place the char so the limit falls inside it
                let pad = MAX_LINE - head.len() - back;
                input.extend(std::iter::repeat_n(b'a', pad));
                input.extend(ch.bytes());
                input.extend(std::iter::repeat_n(b'b', 10));
                input.extend(b"\n");
                let got = read_all(&input);
                let message = got[0].as_ref().unwrap();
                assert!(message.len() <= MAX_LINE, "{}", message.len());
                assert!(!message.contains('\u{FFFD}'));
                assert!(!message.contains(ch));
                assert!(message.ends_with('a'));
            }
        }
    }

    #[test]
    fn an_oversized_foreign_line_is_skipped() {
        let mut input = Vec::new();
        input.extend(std::iter::repeat_n(b'x', MAX_LINE * 3 + 5));
        input.extend(format!("\n{LINE_PREFIX}hello 1\n").bytes());
        let got = read_all(&input);
        assert_eq!(got.len(), 1);
        assert!(got[0].is_ok());
    }

    #[test]
    fn a_line_of_exactly_the_limit_is_accepted() {
        let mut line = LINE_PREFIX.as_bytes().to_vec();
        line.resize(MAX_LINE - 1, b'a');
        line.push(b'\n');
        assert_eq!(line.len(), MAX_LINE);
        assert!(read_all(&line)[0].is_ok());
    }

    #[test]
    fn too_few_iterations_are_not_analyzed() {
        let a = analyze(&[1.0; 9]);
        assert_eq!(a.status, SteadyStatus::TooFewIterations);
        assert_eq!(a.steady_state, None);
    }

    #[test]
    fn flat_series_has_no_warmup() {
        let a = analyze(&[1.0; 20]);
        assert_eq!(a.status, SteadyStatus::SteadyState);
        assert_eq!(a.warmup_iterations, Some(0));
        assert_eq!(a.steady_state.unwrap().count, 20);
    }

    #[test]
    fn step_warmup_is_detected() {
        let mut series = vec![10.0, 10.0, 10.0];
        series.extend([1.0; 17]);
        let a = analyze(&series);
        assert_eq!(a.warmup_iterations, Some(3));
        let steady = a.steady_state.unwrap();
        assert_eq!((steady.first_iteration, steady.count), (3, 17));
        assert_eq!((steady.mean, steady.min, steady.max), (1.0, 1.0, 1.0));
    }

    #[test]
    fn a_single_outlier_in_the_steady_phase_is_not_warmup() {
        let mut series = vec![5.0, 4.0, 3.0];
        series.extend([1.0; 20]);
        series[15] = 9.0;
        let a = analyze(&series);
        assert_eq!(a.status, SteadyStatus::SteadyState);
        assert_eq!(a.warmup_iterations, Some(3));
    }

    #[test]
    fn a_drifting_series_never_settles() {
        let series: Vec<f64> = (1..=40).map(|i| 100.0 - i as f64).collect();
        assert_eq!(analyze(&series).status, SteadyStatus::NoSteadyState);
    }

    #[test]
    fn a_late_settling_series_never_settles() {
        let mut series = vec![10.0; 15];
        series.extend([1.0; 5]);
        assert_eq!(analyze(&series).status, SteadyStatus::NoSteadyState);
    }

    #[test]
    fn response_time_comes_from_the_iteration_region() {
        let ok = parse_response(
            &lines(&["start iteration 1000", "stop iteration 3500", "done 4"]),
            4,
        )
        .unwrap();
        assert_eq!(ok, Outcome::Done(2.5e-6));
    }

    #[test]
    fn response_errors_are_specific() {
        let err = |l: &[&str], n| parse_response(&lines(l), n).unwrap_err().to_string();
        assert!(err(&["done 1"], 1).contains("no 'iteration' interval"));
        assert!(err(&["done 2"], 1).contains("expected 1"));
        assert!(err(&["start iteration 5", "done 1"], 1).contains("never stopped"));
        assert!(err(&["stop iteration 5", "done 1"], 1).contains("without a start"));
        assert_eq!(
            parse_response(&lines(&["fail 3 boom now"]), 3).unwrap(),
            Outcome::Failed("boom now".into(), None)
        );
        assert_eq!(
            parse_response(
                &lines(&["start iteration 1000", "stop iteration 3500", "fail 3 boom"]),
                3
            )
            .unwrap(),
            Outcome::Failed("boom".into(), Some(2.5e-6))
        );
    }
}
