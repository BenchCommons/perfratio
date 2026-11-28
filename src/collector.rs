//! Collector plugin protocol (#384). See `docs/specs/collector-plugins.md`.
//!
//! A collector is an external program (`--collector-plugin PATH`) that measures something
//! perfratio cannot, such as a GPU power sensor. perfratio starts it once, speaks JSON lines to
//! it over stdin/stdout, and brackets every timed run with `start` / `stop` / `read`:
//!
//! ```text
//! perfratio -> {"type":"hello","protocol":1}
//! plugin    -> {"type":"hello","protocol":1,"name":"gpu","metrics":[{"id":"energy","unit":"J"}]}
//! perfratio -> {"type":"start","run":0}          plugin -> {"type":"ok"}
//!              (the command runs)
//! perfratio -> {"type":"stop","run":0}           plugin -> {"type":"ok"}
//! perfratio -> {"type":"read","run":0}           plugin -> {"type":"metrics","values":{"energy":1.5}}
//! perfratio -> {"type":"shutdown"}               (stdin is closed, the plugin exits)
//! ```
//!
//! The plugin is trusted code: it runs with the user's privileges and is started without a
//! shell. Everything it sends is untrusted data: names, units and values are validated here
//! and a violation aborts the benchmark.
//!
//! The metrics of every collector (plugin or built-in adapter, see `crate::valgrind`) are
//! exported in `results[].collector_metrics` and described by `collector.<name>.<id>`
//! descriptors in `perfratio.metrics[]`.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::io::{BufRead, BufReader, Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError};
use std::sync::{Mutex, MutexGuard};
use std::time::Duration;

use anyhow::{anyhow, bail, ensure, Context, Result};
use serde::Deserialize;
use serde_json::{json, Value};

use crate::metric_registry::{Direction, Kind, Scope};

/// Version of the collector protocol spoken by this perfratio.
pub const PROTOCOL_VERSION: u32 = 1;
/// Longest accepted reply line, in bytes.
pub const MAX_LINE: usize = 64 * 1024;
/// Most metrics one plugin may declare.
pub const MAX_METRICS: usize = 64;
/// Time a plugin has to answer `hello`.
pub const HELLO_TIMEOUT: Duration = Duration::from_secs(10);
/// Time a plugin has to answer any other request.
pub const REPLY_TIMEOUT: Duration = Duration::from_secs(5);
/// How long perfratio waits for a second line after a reply, and before `shutdown`. Anything
/// that arrives in this window answers no request. The wait is outside the timed interval,
/// except after `start`, where there is none (the window of the plugin is open).
pub const DRAIN_TIMEOUT: Duration = Duration::from_millis(10);

/// What the descriptor of a collector metric says.
#[derive(Debug, Clone, PartialEq)]
pub struct Meta {
    pub unit: String,
    pub direction: Direction,
    pub kind: Kind,
    pub scope: Scope,
    pub source: String,
}

fn meta_table() -> MutexGuard<'static, HashMap<String, Meta>> {
    static TABLE: std::sync::OnceLock<Mutex<HashMap<String, Meta>>> = std::sync::OnceLock::new();
    TABLE
        .get_or_init(Default::default)
        .lock()
        .unwrap_or_else(|e| e.into_inner())
}

/// Declares the descriptor data of the exported key `<collector>.<metric>`.
pub fn declare(key: &str, meta: Meta) {
    meta_table().insert(key.to_string(), meta);
}

/// Descriptor data declared for the exported key `<collector>.<metric>`.
pub fn meta(key: &str) -> Option<Meta> {
    meta_table().get(key).cloned()
}

/// `true` for names that are safe as one segment of an exported key: `[a-z][a-z0-9_]{0,31}`.
pub fn valid_segment(name: &str) -> bool {
    let mut chars = name.chars();
    name.len() <= 32
        && chars.next().is_some_and(|c| c.is_ascii_lowercase())
        && chars.all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '_')
}

/// Units are 1 to 16 characters without whitespace, control characters, `[`, `]`, `,` or `=`
/// (the rule of `--output-metric`).
pub fn valid_unit(unit: &str) -> bool {
    !unit.is_empty()
        && unit.chars().count() <= 16
        && unit
            .chars()
            .all(|c| !c.is_control() && !c.is_whitespace() && !"[]=,".contains(c))
}

/// One metric a plugin declared in its `hello` reply.
#[derive(Debug, Clone, PartialEq)]
pub struct MetricDecl {
    pub id: String,
    pub meta: Meta,
}

#[derive(Debug, Deserialize)]
struct RawMetric {
    id: String,
    unit: String,
    #[serde(default)]
    direction: Option<String>,
    #[serde(default)]
    kind: Option<String>,
    #[serde(default)]
    scope: Option<String>,
}

#[derive(Debug, Deserialize)]
struct RawHello {
    name: String,
    metrics: Vec<RawMetric>,
}

fn parse_direction(value: Option<&str>) -> Result<Direction> {
    Ok(match value.unwrap_or("lower_is_better") {
        "lower_is_better" => Direction::LowerIsBetter,
        "higher_is_better" => Direction::HigherIsBetter,
        "neutral" => Direction::Neutral,
        other => bail!("unknown direction '{other}'"),
    })
}

fn parse_kind(value: Option<&str>) -> Result<Kind> {
    Ok(match value.unwrap_or("measured") {
        "measured" => Kind::Measured,
        "estimated" => Kind::Estimated,
        "simulated" => Kind::Simulated,
        "derived" => Kind::Derived,
        other => bail!("unknown kind '{other}'"),
    })
}

fn parse_scope(value: Option<&str>) -> Result<Scope> {
    Ok(match value.unwrap_or("system") {
        "process" => Scope::Process,
        "process_tree" => Scope::ProcessTree,
        "batch" => Scope::Batch,
        "package" => Scope::Package,
        "system" => Scope::System,
        other => bail!("unknown scope '{other}'"),
    })
}

/// Validates the `hello` reply of a plugin: protocol version, name and metric declarations.
pub fn parse_hello(line: &str) -> Result<(String, Vec<MetricDecl>)> {
    let value: Value = serde_json::from_str(line).context("malformed 'hello' reply")?;
    check_reply_type(&value, "hello")?;
    // Checked first: a plugin of another protocol version may be shaped differently
    let protocol = value.get("protocol").and_then(Value::as_u64);
    ensure!(
        protocol == Some(u64::from(PROTOCOL_VERSION)),
        "the plugin speaks protocol {}, this perfratio speaks {PROTOCOL_VERSION}",
        protocol.map_or("none".to_string(), |p| p.to_string())
    );
    let hello: RawHello = serde_json::from_value(value).context("malformed 'hello' reply")?;
    ensure!(
        valid_segment(&hello.name),
        "invalid plugin name '{}': use 1 to 32 characters of [a-z0-9_], starting with a letter",
        hello.name.escape_debug()
    );
    ensure!(
        !crate::valgrind::TOOL_NAMES.contains(&hello.name.as_str()),
        "the plugin name '{}' is reserved for a built-in collector",
        hello.name
    );
    ensure!(
        !hello.metrics.is_empty() && hello.metrics.len() <= MAX_METRICS,
        "a plugin must declare between 1 and {MAX_METRICS} metrics"
    );
    let source = format!("plugin:{}", hello.name);
    let mut seen = BTreeSet::new();
    let mut metrics = Vec::new();
    for raw in hello.metrics {
        let context = || format!("metric '{}'", raw.id.escape_debug());
        ensure!(valid_segment(&raw.id), "{}: invalid id", context());
        ensure!(seen.insert(raw.id.clone()), "{}: declared twice", context());
        ensure!(
            valid_unit(&raw.unit),
            "{}: invalid unit '{}'",
            context(),
            raw.unit.escape_debug()
        );
        let meta = Meta {
            unit: raw.unit.clone(),
            direction: parse_direction(raw.direction.as_deref()).with_context(context)?,
            kind: parse_kind(raw.kind.as_deref()).with_context(context)?,
            scope: parse_scope(raw.scope.as_deref()).with_context(context)?,
            source: source.clone(),
        };
        metrics.push(MetricDecl { id: raw.id, meta });
    }
    Ok((hello.name, metrics))
}

/// Validates a `metrics` reply: only declared ids, finite numbers or `null`.
pub fn parse_metrics(line: &str, declared: &[MetricDecl]) -> Result<BTreeMap<String, f64>> {
    let value: Value = serde_json::from_str(line).context("malformed 'metrics' reply")?;
    check_reply_type(&value, "metrics")?;
    let values = value
        .get("values")
        .and_then(Value::as_object)
        .ok_or_else(|| anyhow!("the 'metrics' reply has no 'values' object"))?;
    let mut out = BTreeMap::new();
    for (id, value) in values {
        ensure!(
            declared.iter().any(|m| &m.id == id),
            "the plugin reported the undeclared metric '{}'",
            id.escape_debug()
        );
        match value {
            Value::Null => {}
            Value::Number(n) => {
                let v = n.as_f64().filter(|v| v.is_finite());
                out.insert(
                    id.clone(),
                    v.ok_or_else(|| anyhow!("metric '{id}': the value is not a finite number"))?,
                );
            }
            _ => bail!("metric '{id}': the value must be a number or null"),
        }
    }
    Ok(out)
}

/// An `error` reply fails with the plugin's message; any other type than `expected` is a
/// protocol violation.
fn check_reply_type(value: &Value, expected: &str) -> Result<()> {
    match value.get("type").and_then(Value::as_str) {
        Some(t) if t == expected => Ok(()),
        Some("error") => {
            let message = value
                .get("message")
                .and_then(Value::as_str)
                .unwrap_or("no message");
            // The message is untrusted text: keep it short and printable
            let message: String = message
                .chars()
                .filter(|c| !c.is_control())
                .take(200)
                .collect();
            bail!("the plugin reported an error: {message}")
        }
        other => bail!("expected a '{expected}' reply, got {other:?}"),
    }
}

type Line = std::io::Result<Option<String>>;

/// Reads one line of at most [`MAX_LINE`] bytes; `None` at end of stream.
#[doc(hidden)]
pub fn read_line_limited<R: BufRead>(reader: &mut R) -> Line {
    let mut buffer = Vec::new();
    let read = reader
        .take(MAX_LINE as u64 + 1)
        .read_until(b'\n', &mut buffer)?;
    if read == 0 {
        return Ok(None);
    }
    if buffer.len() > MAX_LINE {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            format!("reply longer than {MAX_LINE} bytes"),
        ));
    }
    String::from_utf8(buffer)
        .map(|line| Some(line.trim_end().to_string()))
        .map_err(|_| std::io::Error::new(std::io::ErrorKind::InvalidData, "reply is not UTF-8"))
}

/// Replies the reader thread may queue. The protocol is strict request and reply, so more than
/// a few unread lines mean a plugin that talks unprompted: the thread then blocks instead of
/// growing memory, and ends when the `Session` (the receiver) is dropped.
const REPLY_QUEUE: usize = 8;

fn spawn_reader<R: BufRead + Send + 'static>(mut input: R) -> Receiver<Line> {
    let (sender, replies) = mpsc::sync_channel(REPLY_QUEUE);
    std::thread::spawn(move || loop {
        let line = read_line_limited(&mut input);
        let done = !matches!(line, Ok(Some(_)));
        if sender.send(line).is_err() || done {
            break;
        }
    });
    replies
}

/// Where a session is in the strict request and reply exchange. One request is in flight at a
/// time; every line read outside `Awaiting` is a protocol error.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum State {
    /// No request is in flight: the plugin must be silent.
    Idle,
    /// A request of this kind (`hello`, `start`, `stop`, `read`) was sent and exactly one
    /// reply is due.
    Awaiting(&'static str),
    /// The session ended after a protocol error or `shutdown`; nothing more is sent.
    Closed,
}

/// A running plugin.
pub struct Session {
    path: PathBuf,
    name: String,
    metrics: Vec<MetricDecl>,
    child: Child,
    stdin: Option<ChildStdin>,
    replies: Receiver<Line>,
    state: State,
    /// How long to wait for a stray line after a reply and before `shutdown`.
    drain: Duration,
}

impl Session {
    /// Starts the plugin at `path` (no shell, no arguments) and performs the handshake.
    pub fn start(path: &Path) -> Result<Session> {
        // A bare name would be searched on PATH: the contract is an explicit path
        if path.parent().is_none_or(|p| p.as_os_str().is_empty()) {
            bail!(
                "the collector plugin {path:?} is not a path: give an explicit path such as ./{}",
                path.display()
            );
        }
        let mut child = Command::new(path)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::inherit())
            .spawn()
            .with_context(|| format!("could not start the collector plugin {path:?}"))?;
        let stdin = child.stdin.take();
        let stdout = BufReader::new(child.stdout.take().expect("stdout is piped"));
        let replies = spawn_reader(stdout);
        let mut session = Session {
            path: path.to_path_buf(),
            name: String::new(),
            metrics: Vec::new(),
            child,
            stdin,
            replies,
            state: State::Idle,
            drain: DRAIN_TIMEOUT,
        };
        session.send(&json!({"type": "hello", "protocol": PROTOCOL_VERSION}))?;
        let line = session.receive(HELLO_TIMEOUT, true)?;
        let (name, metrics) =
            parse_hello(&line).with_context(|| format!("collector plugin {path:?}"))?;
        session.name = name;
        session.metrics = metrics;
        Ok(session)
    }

    pub fn name(&self) -> &str {
        &self.name
    }

    pub fn metrics(&self) -> &[MetricDecl] {
        &self.metrics
    }

    /// Ends the session with a protocol error for `line` (an unsolicited line).
    fn protocol_error(&mut self, line: Line, context: &str) -> anyhow::Error {
        let text = match line {
            Ok(Some(line)) => line,
            Ok(None) => String::from("(end of output)"),
            Err(e) => format!("(unreadable: {e})"),
        };
        let shown: String = text.chars().take(80).collect();
        let _ = self.child.kill();
        self.stdin = None;
        self.state = State::Closed;
        anyhow!(
            "the collector plugin {:?} sent a line that answers no request {context}: {}",
            self.path,
            shown.escape_debug()
        )
    }

    /// In `Idle`, a line that is waiting (waiting up to `wait` for one) answers no request: the
    /// protocol is strict request and reply, so the session is ended instead of reading the
    /// replies out of order.
    fn reject_unsolicited(&mut self, wait: Duration, context: &str) -> Result<()> {
        let line = if wait.is_zero() {
            self.replies.try_recv().ok()
        } else {
            self.replies.recv_timeout(wait).ok()
        };
        match line {
            None => Ok(()),
            Some(line) => Err(self.protocol_error(line, context)),
        }
    }

    fn send(&mut self, message: &Value) -> Result<()> {
        let kind = match message["type"].as_str() {
            Some("hello") => "hello",
            Some("start") => "start",
            Some("stop") => "stop",
            Some("read") => "read",
            _ => "shutdown",
        };
        ensure!(
            self.state != State::Closed && self.stdin.is_some(),
            "the plugin is shut down"
        );
        if kind != "shutdown" {
            ensure!(
                self.state == State::Idle,
                "a request is already in flight to the collector plugin {:?}",
                self.path
            );
            if kind != "hello" {
                self.reject_unsolicited(Duration::ZERO, &format!("before '{kind}'"))?;
            }
        }
        let stdin = self.stdin.as_mut().expect("checked above");
        let mut line = serde_json::to_vec(message)?;
        line.push(b'\n');
        stdin
            .write_all(&line)
            .and_then(|()| stdin.flush())
            .with_context(|| format!("could not write to the collector plugin {:?}", self.path))?;
        if kind != "shutdown" {
            self.state = State::Awaiting(kind);
        }
        Ok(())
    }

    /// Reads the one reply of the request in flight, then checks that nothing follows it.
    fn receive(&mut self, timeout: Duration, drain: bool) -> Result<String> {
        let State::Awaiting(kind) = self.state else {
            bail!(
                "no request is in flight to the collector plugin {:?}",
                self.path
            )
        };
        let line = match self.replies.recv_timeout(timeout) {
            Ok(Ok(Some(line))) => line,
            Ok(Ok(None)) | Err(RecvTimeoutError::Disconnected) => {
                self.state = State::Closed;
                bail!(
                    "the collector plugin {:?} closed its output unexpectedly",
                    self.path
                )
            }
            Ok(Err(e)) => {
                self.state = State::Closed;
                return Err(e)
                    .with_context(|| format!("collector plugin {:?} sent bad data", self.path));
            }
            Err(RecvTimeoutError::Timeout) => {
                // A stuck plugin must not hang the benchmark
                let _ = self.child.kill();
                self.state = State::Closed;
                bail!(
                    "the collector plugin {:?} did not answer within {} s",
                    self.path,
                    timeout.as_secs()
                )
            }
        };
        self.state = State::Idle;
        // A second line is a duplicate reply. It also exposes a stray line that was read as the
        // reply of this request: the real reply then follows it.
        // `start` skips it: the plugin is measuring from the moment it replies, so the wait
        // would fall inside the measured interval. The check before the next request covers it.
        if drain {
            self.reject_unsolicited(self.drain, &format!("after the '{kind}' reply"))?;
        }
        Ok(line)
    }

    fn request_ok(&mut self, kind: &str, run: u64) -> Result<()> {
        self.send(&json!({"type": kind, "run": run}))?;
        let line = self.receive(REPLY_TIMEOUT, kind != "start")?;
        let value: Value = serde_json::from_str(&line)
            .with_context(|| format!("malformed '{kind}' reply from '{}'", self.name))?;
        check_reply_type(&value, "ok").with_context(|| format!("collector '{}'", self.name))
    }

    pub fn start_run(&mut self, run: u64) -> Result<()> {
        self.request_ok("start", run)
    }

    pub fn stop_run(&mut self, run: u64) -> Result<()> {
        self.request_ok("stop", run)
    }

    /// Reads the metrics of the run that was stopped.
    pub fn read_run(&mut self, run: u64) -> Result<BTreeMap<String, f64>> {
        self.send(&json!({"type": "read", "run": run}))?;
        let line = self.receive(REPLY_TIMEOUT, true)?;
        parse_metrics(&line, &self.metrics).with_context(|| format!("collector '{}'", self.name))
    }
}

impl Session {
    /// Ends the session: a plugin that sent a line after its last reply is a protocol error.
    /// Never waits more than about [`DRAIN_TIMEOUT`] + 0.5 s.
    fn close(&mut self) -> Result<()> {
        let verdict = if self.state == State::Idle {
            self.reject_unsolicited(self.drain, "before 'shutdown'")
        } else {
            Ok(())
        };
        // Ask politely, then close stdin; do not wait for a stuck plugin
        let _ = self.send(&json!({"type": "shutdown"}));
        self.state = State::Closed;
        self.stdin = None;
        let deadline = std::time::Instant::now() + Duration::from_millis(500);
        while std::time::Instant::now() < deadline {
            if matches!(self.child.try_wait(), Ok(Some(_))) {
                return verdict;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        let _ = self.child.kill();
        let _ = self.child.wait();
        verdict
    }
}

impl Drop for Session {
    fn drop(&mut self) {
        // `shutdown()` reports the verdict; here only the process is cleaned up
        if self.state != State::Closed || self.stdin.is_some() {
            let _ = self.close();
        } else {
            let _ = self.child.kill();
            let _ = self.child.wait();
        }
    }
}

static ACTIVE: AtomicBool = AtomicBool::new(false);

fn sessions() -> MutexGuard<'static, Vec<Session>> {
    static SESSIONS: Mutex<Vec<Session>> = Mutex::new(Vec::new());
    SESSIONS.lock().unwrap_or_else(|e| e.into_inner())
}

/// Starts the plugins of `--collector-plugin` and declares their metrics. Called once, before
/// the first benchmark.
pub fn init(paths: &[PathBuf]) -> Result<()> {
    let mut started = Vec::new();
    for path in paths {
        let session = Session::start(path)?;
        ensure!(
            !started.iter().any(|s: &Session| s.name() == session.name()),
            "two collector plugins are named '{}'",
            session.name()
        );
        for metric in session.metrics() {
            declare(
                &format!("{}.{}", session.name(), metric.id),
                metric.meta.clone(),
            );
        }
        started.push(session);
    }
    ACTIVE.store(!started.is_empty(), Ordering::SeqCst);
    *sessions() = started;
    Ok(())
}

/// Stops the plugins (they receive `shutdown`). A plugin that sent a line after its last
/// reply is a protocol error, reported after every plugin was stopped.
pub fn shutdown() -> Result<()> {
    ACTIVE.store(false, Ordering::SeqCst);
    let mut first_error = None;
    for mut session in std::mem::take(&mut *sessions()) {
        if let Err(e) = session.close() {
            first_error.get_or_insert(e);
        }
    }
    first_error.map_or(Ok(()), Err)
}

/// `true` if plugins are running.
pub fn active() -> bool {
    ACTIVE.load(Ordering::SeqCst)
}

/// Exported keys (`<name>.<id>`) of the running plugins' metrics.
pub fn plugin_keys() -> BTreeSet<String> {
    sessions()
        .iter()
        .flat_map(|s| {
            s.metrics()
                .iter()
                .map(|m| format!("{}.{}", s.name(), m.id))
                .collect::<Vec<_>>()
        })
        .collect()
}

/// Tells every plugin that run `run` starts. Call right before the command is spawned.
pub fn start_run(run: u64) -> Result<()> {
    let mut guard = sessions();
    for (i, session) in guard.iter_mut().enumerate() {
        if let Err(e) = session.start_run(run) {
            // Plugins that already started are stopped, so the protocol state stays clean
            for started in guard.iter_mut().take(i) {
                let _ = started.stop_run(run);
            }
            return Err(e);
        }
    }
    Ok(())
}

/// Stops every plugin and reads its metrics: the map of exported keys to values.
pub fn finish_run(run: u64) -> Result<BTreeMap<String, f64>> {
    let mut guard = sessions();
    let mut first_error = None;
    for session in guard.iter_mut() {
        if let Err(e) = session.stop_run(run) {
            first_error.get_or_insert(e);
        }
    }
    if let Some(e) = first_error {
        return Err(e);
    }
    let mut out = BTreeMap::new();
    for session in guard.iter_mut() {
        for (id, value) in session.read_run(run)? {
            out.insert(format!("{}.{id}", session.name()), value);
        }
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Cursor;

    const HELLO: &str = r#"{"type":"hello","protocol":1,"name":"gpu","metrics":[
        {"id":"energy","unit":"J"},
        {"id":"util","unit":"percent","direction":"neutral","kind":"estimated","scope":"package"}]}"#;

    #[test]
    fn unsolicited_lines_do_not_queue_without_bound() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        use std::sync::Arc;
        struct Endless(Arc<AtomicUsize>, &'static [u8]);
        impl Read for Endless {
            fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
                let n = self.1.len().min(buf.len());
                buf[..n].copy_from_slice(&self.1[..n]);
                Ok(n)
            }
        }
        impl BufRead for Endless {
            fn fill_buf(&mut self) -> std::io::Result<&[u8]> {
                self.0.fetch_add(1, Ordering::SeqCst);
                Ok(self.1)
            }
            fn consume(&mut self, _: usize) {}
        }
        let lines = Arc::new(AtomicUsize::new(0));
        let replies = spawn_reader(Endless(lines.clone(), b"{\"type\":\"x\"}\n"));
        std::thread::sleep(Duration::from_millis(300));
        // queue + the line being sent; not the millions an unbounded channel would hold
        assert!(lines.load(Ordering::SeqCst) <= REPLY_QUEUE + 2);
        assert!(matches!(replies.recv(), Ok(Ok(Some(_)))));
    }

    #[test]
    fn a_waiting_line_is_a_protocol_error_with_an_escaped_message() {
        let mut child = Command::new("cat")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .expect("cat");
        let stdin = child.stdin.take();
        let replies = spawn_reader(Cursor::new(b"{\"x\":\"\\u001b[31m\"}\n".to_vec()));
        let mut session = Session {
            path: PathBuf::from("./p"),
            name: "p".into(),
            metrics: Vec::new(),
            child,
            stdin,
            replies,
            state: State::Idle,
            drain: DRAIN_TIMEOUT,
        };
        std::thread::sleep(Duration::from_millis(200));
        let error = session.start_run(0).unwrap_err().to_string();
        assert!(error.contains("answers no request"), "{error}");
        assert!(!error.contains('\u{1b}'), "{error:?}");
        // the session is over
        assert!(session.start_run(1).is_err());
    }

    /// A session over `cat` whose replies the test feeds by hand.
    fn manual_session() -> (Session, mpsc::SyncSender<Line>) {
        let mut child = Command::new("cat")
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .spawn()
            .expect("cat");
        let stdin = child.stdin.take();
        let (sender, replies) = mpsc::sync_channel(REPLY_QUEUE);
        let session = Session {
            path: PathBuf::from("./p"),
            name: "p".into(),
            metrics: Vec::new(),
            child,
            stdin,
            replies,
            state: State::Idle,
            // far wider than any scheduling delay in the tests; they never wait it out
            drain: Duration::from_secs(2),
        };
        (session, sender)
    }

    fn line(text: &str) -> Line {
        Ok(Some(text.to_string()))
    }

    /// Sends `lines` from another thread after the request was written.
    fn answer_later(sender: mpsc::SyncSender<Line>, lines: Vec<&'static str>) {
        std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(30));
            for text in lines {
                let _ = sender.send(line(text));
            }
        });
    }

    #[test]
    fn a_valid_exchange_keeps_the_session_idle_and_shuts_down_cleanly() {
        let (mut session, sender) = manual_session();
        for run in 0..2 {
            answer_later(sender.clone(), vec![r#"{"type":"ok"}"#]);
            session.start_run(run).unwrap();
            assert_eq!(session.state, State::Idle);
        }
        assert!(session.close().is_ok());
        assert_eq!(session.state, State::Closed);
        assert!(session.start_run(2).is_err());
    }

    #[test]
    fn a_line_between_the_check_and_the_reply_is_detected() {
        let (mut session, sender) = manual_session();
        // the stray line is read as the reply; the real reply behind it exposes it
        answer_later(sender, vec![r#"{"type":"ok"}"#, r#"{"type":"ok"}"#]);
        let error = session.stop_run(0).unwrap_err().to_string();
        assert!(error.contains("answers no request"), "{error}");
        assert!(error.contains("after the 'stop' reply"), "{error}");
        assert_eq!(session.state, State::Closed);
        assert!(session.stop_run(1).is_err());
    }

    #[test]
    fn start_does_not_wait_after_its_reply() {
        let (mut session, sender) = manual_session();
        // the drain is 2 s: a wait after `start` would show in the elapsed time
        answer_later(sender, vec![r#"{"type":"ok"}"#, r#"{"type":"ok"}"#]);
        let started = std::time::Instant::now();
        session.start_run(0).unwrap();
        assert!(started.elapsed() < Duration::from_secs(1));
        // the extra line is caught by the check before the next request
        let error = session.stop_run(0).unwrap_err().to_string();
        assert!(error.contains("answers no request"), "{error}");
    }

    #[test]
    fn a_duplicate_reply_is_detected_right_after_the_reply() {
        let (mut session, sender) = manual_session();
        answer_later(
            sender,
            vec![
                r#"{"type":"metrics","values":{}}"#,
                r#"{"type":"metrics","values":{}}"#,
            ],
        );
        let error = session.read_run(0).unwrap_err().to_string();
        assert!(error.contains("after the 'read' reply"), "{error}");
    }

    #[test]
    fn a_line_after_the_last_reply_fails_the_shutdown() {
        let (mut session, sender) = manual_session();
        answer_later(sender.clone(), vec![r#"{"type":"ok"}"#]);
        session.stop_run(0).unwrap();
        // arrives after the drain of the reply, before `shutdown`
        sender.send(line(r#"{"type":"ok"}"#)).unwrap();
        let error = session.close().unwrap_err().to_string();
        assert!(error.contains("before 'shutdown'"), "{error}");
        assert_eq!(session.state, State::Closed);
    }

    #[test]
    fn a_mismatched_reply_type_fails() {
        let (mut session, sender) = manual_session();
        answer_later(sender, vec![r#"{"type":"metrics","values":{}}"#]);
        let error = format!("{:#}", session.start_run(0).unwrap_err());
        assert!(error.contains("expected a 'ok' reply"), "{error}");
    }

    #[test]
    fn shutdown_does_not_hang_on_a_silent_or_noisy_plugin() {
        let (mut session, sender) = manual_session();
        // a full queue of noise: the session reports it and returns promptly
        for _ in 0..REPLY_QUEUE {
            sender.send(line("{}")).unwrap();
        }
        let started = std::time::Instant::now();
        assert!(session.close().is_err());
        assert!(started.elapsed() < Duration::from_secs(2));
    }

    #[test]
    fn plugin_without_a_directory_part_is_rejected() {
        let err = Session::start(Path::new("gpu-plugin")).err().unwrap();
        assert!(err.to_string().contains("explicit path"), "{err}");
    }

    #[test]
    fn hello_declares_metrics_with_defaults() {
        let (name, metrics) = parse_hello(HELLO).unwrap();
        assert_eq!(name, "gpu");
        assert_eq!(metrics[0].meta.direction, Direction::LowerIsBetter);
        assert_eq!(metrics[0].meta.kind, Kind::Measured);
        assert_eq!(metrics[0].meta.scope, Scope::System);
        assert_eq!(metrics[0].meta.source, "plugin:gpu");
        assert_eq!(metrics[1].meta.direction, Direction::Neutral);
        assert_eq!(metrics[1].meta.kind, Kind::Estimated);
    }

    #[test]
    fn hello_is_validated() {
        for (bad, why) in [
            (
                r#"{"type":"hello","protocol":2,"name":"g","metrics":[{"id":"a","unit":"J"}]}"#,
                "protocol",
            ),
            (
                r#"{"type":"hello","protocol":1,"name":"G!","metrics":[{"id":"a","unit":"J"}]}"#,
                "name",
            ),
            (
                r#"{"type":"hello","protocol":1,"name":"cachegrind","metrics":[{"id":"a","unit":"J"}]}"#,
                "reserved",
            ),
            (
                r#"{"type":"hello","protocol":1,"name":"g","metrics":[]}"#,
                "between",
            ),
            (
                r#"{"type":"hello","protocol":1,"name":"g","metrics":[{"id":"a.b","unit":"J"}]}"#,
                "invalid id",
            ),
            (
                r#"{"type":"hello","protocol":1,"name":"g","metrics":[{"id":"a","unit":"J"},{"id":"a","unit":"J"}]}"#,
                "twice",
            ),
            (
                r#"{"type":"hello","protocol":1,"name":"g","metrics":[{"id":"a","unit":"a b"}]}"#,
                "unit",
            ),
            (
                r#"{"type":"hello","protocol":1,"name":"g","metrics":[{"id":"a","unit":"J","kind":"magic"}]}"#,
                "kind",
            ),
            (r#"{"type":"ok"}"#, "hello"),
            ("not json", "malformed"),
        ] {
            let error = format!("{:#}", parse_hello(bad).unwrap_err());
            assert!(error.contains(why), "{bad}: {error}");
        }
    }

    #[test]
    fn metrics_reply_is_validated() {
        let (_, declared) = parse_hello(HELLO).unwrap();
        let ok = parse_metrics(
            r#"{"type":"metrics","values":{"energy":1.5,"util":null}}"#,
            &declared,
        )
        .unwrap();
        assert_eq!(ok.get("energy"), Some(&1.5));
        assert!(!ok.contains_key("util"), "null means no value");
        for bad in [
            r#"{"type":"metrics","values":{"other":1}}"#,
            r#"{"type":"metrics","values":{"energy":"1"}}"#,
            r#"{"type":"metrics","values":{"energy":1e999}}"#,
            r#"{"type":"metrics"}"#,
            r#"{"type":"error","message":"sensor lost\u0007"}"#,
        ] {
            assert!(parse_metrics(bad, &declared).is_err(), "{bad}");
        }
        let error = parse_metrics(
            r#"{"type":"error","message":"sensor lost\u0007"}"#,
            &declared,
        )
        .unwrap_err()
        .to_string();
        assert!(error.contains("sensor lost") && !error.contains('\u{7}'));
    }

    #[test]
    fn lines_are_bounded() {
        let long = format!("{}\n", "x".repeat(MAX_LINE + 10));
        assert!(read_line_limited(&mut long.as_bytes()).is_err());
        let mut short = "ok\nnext\n".as_bytes();
        assert_eq!(
            read_line_limited(&mut short).unwrap().as_deref(),
            Some("ok")
        );
        assert_eq!(read_line_limited(&mut "".as_bytes()).unwrap(), None);
    }
}
