#[cfg(windows)]
use std::os::windows::process::CommandExt;
use std::process::ExitStatus;

use crate::command::Command;
use crate::options::{
    CmdFailureAction, CommandInputPolicy, CommandOutputPolicy, Options, OutputStyleOption, Shell,
};
use crate::output::progress_bar::get_progress_bar;
use crate::timer::{execute_and_measure, TimerResult};
use crate::util::priority::Priority;
use crate::util::randomized_environment_offset;
use crate::util::units::Second;

use super::timing_result::{InstanceTiming, ResourceCounters, TimingResult};

use crate::stats::basic::mean;
use anyhow::{anyhow, bail, Context, Result};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BenchmarkIteration {
    NonBenchmarkRun,
    Warmup(u64),
    Benchmark(u64),
    /// The `--prepare` or `--conclude` command of a run. It sees the same
    /// `PERFRATIO_ITERATION` and per-run parameters as the command of that
    /// run, but it is not measured: no collector, region, counter or
    /// validation of its own, and no `--until`.
    Hook {
        index: u64,
        warmup: bool,
    },
}

impl BenchmarkIteration {
    pub fn to_env_var_value(&self) -> Option<String> {
        match self {
            BenchmarkIteration::NonBenchmarkRun => None,
            BenchmarkIteration::Warmup(i) => Some(format!("warmup-{i}")),
            BenchmarkIteration::Benchmark(i) => Some(format!("{i}")),
            BenchmarkIteration::Hook {
                index,
                warmup: true,
            } => Some(format!("warmup-{index}")),
            BenchmarkIteration::Hook {
                index,
                warmup: false,
            } => Some(format!("{index}")),
        }
    }

    /// The `--prepare`/`--conclude` iteration of this (measured) iteration
    pub fn hook(self) -> BenchmarkIteration {
        match self {
            BenchmarkIteration::Warmup(index) => BenchmarkIteration::Hook {
                index,
                warmup: true,
            },
            BenchmarkIteration::Benchmark(index) => BenchmarkIteration::Hook {
                index,
                warmup: false,
            },
            other => other,
        }
    }

    /// Human-readable position of the run, for messages
    fn describe(self) -> String {
        match self {
            BenchmarkIteration::NonBenchmarkRun => "a non-benchmark run".to_string(),
            BenchmarkIteration::Warmup(0) => "the first warmup run".to_string(),
            BenchmarkIteration::Warmup(i) => format!("warmup iteration {i}"),
            BenchmarkIteration::Benchmark(0) => "the first benchmark run".to_string(),
            BenchmarkIteration::Benchmark(i) => format!("benchmark iteration {i}"),
            BenchmarkIteration::Hook {
                index,
                warmup: true,
            } => format!("the hook of warmup iteration {index}"),
            BenchmarkIteration::Hook {
                index,
                warmup: false,
            } => format!("the hook of benchmark iteration {index}"),
        }
    }
}

pub trait Executor: Sync {
    /// Run the given command and measure the execution time
    fn run_command_and_measure(
        &self,
        command: &Command<'_>,
        iteration: BenchmarkIteration,
        command_failure_action: Option<CmdFailureAction>,
        output_policy: &CommandOutputPolicy,
    ) -> Result<(TimingResult, ExitStatus)>;

    /// Perform a calibration of this executor. For example,
    /// when running commands through a shell, we need to
    /// measure the shell spawning time separately in order
    /// to subtract it from the full runtime later.
    fn calibrate(&mut self) -> Result<()>;

    /// Return the time overhead for this executor when
    /// performing a measurement. This should return the time
    /// that is being used in addition to the actual runtime
    /// of the command.
    fn time_overhead(&self) -> Second;

    /// Whether commands run through an intermediate shell (whose spawning
    /// time is subtracted, which limits the accuracy for very fast commands)
    fn uses_shell(&self) -> bool {
        false
    }

    /// The measured runner floor (`--calibrate`); [`FloorState::Off`] for
    /// executors that have none
    fn floor(&self) -> crate::calibration::FloorState {
        crate::calibration::FloorState::Off
    }

    /// Store the floor measured with this executor
    fn set_floor(&mut self, _floor: crate::calibration::FloorState) {}
}

/// How every benchmarked (and intermediate) process is started
#[derive(Clone, Copy)]
struct ProcessSettings<'a> {
    /// --affinity
    affinity: Option<&'a [usize]>,
    /// --affinity p-cores|e-cores (macOS)
    core_class: Option<crate::util::affinity::CoreClass>,
    /// --priority
    priority: Priority,
    /// --timeout
    timeout: Option<std::time::Duration>,
    /// --until
    until: Option<&'a crate::options::UntilSettings>,
    /// --output-metric
    output_metrics: &'a [crate::output_metric::OutputMetric],
    /// --output-metric-stderr
    output_metrics_stderr: bool,
    /// --region
    regions: &'a [String],
    /// --counters
    counters: Option<&'a crate::perf_counters::CounterConfig>,
    /// --region-scope
    region_scope: Option<crate::region_scope::ScopeSettings<'a>>,
    /// --topdown
    topdown: Option<&'a crate::topdown::TopdownConfig>,
    /// --artifact-dir
    artifact_dir: Option<&'a std::path::Path>,
    /// --expect-output-sha256, --validate
    validation: Option<&'a crate::validation::ValidationConfig>,
    /// --collector
    valgrind: Option<crate::valgrind::Tool>,
}

impl<'a> ProcessSettings<'a> {
    fn from_options(options: &'a Options) -> Self {
        ProcessSettings {
            affinity: options.affinity.as_deref(),
            core_class: options.core_class,
            priority: options.priority,
            timeout: options.timeout,
            until: options.until.as_ref(),
            output_metrics: &options.output_metrics,
            output_metrics_stderr: options.output_metrics_stderr,
            regions: &options.regions,
            counters: options.counters.as_ref(),
            region_scope: options
                .region_scope
                .then(|| crate::region_scope::ScopeSettings {
                    energy: options.measure_energy.then_some(options.energy_backend),
                    counters: options.counters.as_ref(),
                }),
            topdown: options.topdown.as_ref(),
            artifact_dir: options.artifact_dir.as_deref(),
            validation: options.validation.as_ref(),
            valgrind: options.valgrind,
        }
    }
}

fn run_command_and_measure_common(
    mut command: std::process::Command,
    iteration: BenchmarkIteration,
    command_failure_action: CmdFailureAction,
    command_input_policy: &CommandInputPolicy,
    command_output_policy: &CommandOutputPolicy,
    command_name: &str,
    process: ProcessSettings,
) -> Result<TimerResult> {
    let ProcessSettings {
        affinity,
        core_class,
        priority,
        timeout,
        until,
        output_metrics,
        output_metrics_stderr,
        regions,
        counters,
        region_scope,
        topdown,
        artifact_dir,
        validation,
        valgrind,
    } = process;
    let validate_stdout = validation.is_some_and(|v| v.applies_to(iteration));
    let (until, capture_metrics) = match iteration {
        BenchmarkIteration::NonBenchmarkRun | BenchmarkIteration::Hook { .. } => (None, false),
        BenchmarkIteration::Warmup(_) | BenchmarkIteration::Benchmark(_) => {
            (until, !output_metrics.is_empty())
        }
    };

    // `--pin-workers`: a worker's CPUs replace `--affinity`
    let worker_cpus = super::pool::current_cpus();
    let affinity = worker_cpus.as_deref().or(affinity);

    let stdin = command_input_policy.get_stdin()?;
    let (stdout, stderr) = match until {
        Some(u) if !u.match_stderr => (std::process::Stdio::piped(), std::process::Stdio::null()),
        Some(_) => (std::process::Stdio::null(), std::process::Stdio::piped()),
        None => {
            let (mut out, err) = command_output_policy.get_stdout_stderr()?;
            let mut err = err;
            if capture_metrics {
                if output_metrics_stderr {
                    err = std::process::Stdio::piped();
                } else {
                    out = std::process::Stdio::piped();
                }
            }
            if validate_stdout {
                out = std::process::Stdio::piped();
            }
            (out, err)
        }
    };
    command.stdin(stdin).stdout(stdout).stderr(stderr);

    // `--region`: a private file the program's region SDK appends its events to
    let region_file = match iteration {
        BenchmarkIteration::Benchmark(_) if !regions.is_empty() => {
            let file = crate::region::RunFile::create()
                .context("Could not create the temporary file for '--region'")?;
            file.apply(&mut command);
            Some(file)
        }
        _ => None,
    };

    // `--region-scope`: the SDK writes every marker at once and a watcher samples the child
    let scope_watcher = match (&region_file, region_scope) {
        (Some(file), Some(settings)) => {
            command.env(crate::region_scope::ENV_LIVE, "1");
            Some(crate::region_scope::install(
                file.path().to_path_buf(),
                settings,
            ))
        }
        _ => None,
    };

    command.env(
        "PERFRATIO_RANDOMIZED_ENVIRONMENT_OFFSET",
        randomized_environment_offset::value(),
    );

    if let Some(value) = iteration.to_env_var_value() {
        command.env("PERFRATIO_ITERATION", value);
    }

    // Unique run identity (docs/specs/run-identity.md): the prepare, the
    // command and the conclude of one run see the same id
    let identity = crate::run_id::identity();
    command.env("PERFRATIO_RUN_ID", identity.run_id.to_string());
    // `--jobs`: the worker slot of the pool (`docs/specs/worker-pool.md`)
    match identity.worker_id.or_else(super::pool::current_worker) {
        Some(worker) => command.env("PERFRATIO_WORKER_ID", worker.to_string()),
        // not inherited from an outer perfratio
        None => command.env_remove("PERFRATIO_WORKER_ID"),
    };
    if let Some(dir) = artifact_dir {
        let run_dir = dir.join(format!("run-{}", identity.run_id));
        std::fs::create_dir_all(&run_dir)
            .with_context(|| format!("Could not create the run directory {run_dir:?}"))?;
        command.env("PERFRATIO_RUN_DIR", run_dir);
    }

    #[cfg(target_os = "linux")]
    if let Some(cpus) = affinity {
        crate::util::affinity::apply(&mut command, cpus);
    }

    #[cfg(target_os = "macos")]
    if let Some(class) = core_class {
        crate::util::affinity::apply_core_class(&mut command, class);
    }
    #[cfg(not(target_os = "macos"))]
    let _ = core_class;

    #[cfg(unix)]
    crate::util::priority::apply(&mut command, priority);

    let interrupted_before = crate::util::interrupt::interrupted();
    let capture = *command_output_policy == CommandOutputPolicy::CaptureTail;
    let metrics_limit = capture_metrics.then_some(1 << 20);
    let stderr_capture_limit = metrics_limit.filter(|_| output_metrics_stderr);
    let stdout_capture_limit = if validate_stdout {
        Some(crate::validation::OUTPUT_LIMIT)
    } else if capture_metrics && !output_metrics_stderr {
        metrics_limit
    } else if capture {
        Some(crate::timer::CAPTURE_LIMIT)
    } else {
        None
    };
    // `--collector`: the command as it will run, to run once more under Valgrind after the
    // first timed run (the deterministic counts need no repetition)
    let valgrind_command = valgrind
        .filter(|_| matches!(iteration, BenchmarkIteration::Benchmark(0)))
        .map(|tool| (tool, crate::valgrind::replica(&command)));
    // `--collector-plugin`: the plugins bracket every timed run
    let collector_run = match iteration {
        BenchmarkIteration::Benchmark(i) if crate::collector::active() => Some(i),
        _ => None,
    };
    if let Some(run) = collector_run {
        crate::collector::start_run(run)?;
    }
    // Open the counters on this thread, right before the child is spawned
    // here (the children inherit them). Warmup runs and `--prepare`/`--conclude` hooks are
    // not counted. The calibration run (`NonBenchmarkRun`) is: it measures the overhead.
    let counting = matches!(
        iteration,
        BenchmarkIteration::NonBenchmarkRun | BenchmarkIteration::Benchmark(_)
    );
    let open_counters = counting
        .then(|| crate::perf_counters::open_run(counters, topdown))
        .flatten();
    // `--membw`: bandwidth counters around the run, numa_maps sampled while it runs.
    // The one spawn observer slot belongs to `--region-scope` when that is on.
    let membw_on = counting && crate::membw::enabled() && !crate::membw::is_mock();
    let membw_before = membw_on.then(crate::membw::begin).flatten();
    let numa_sampler = (membw_on
        && scope_watcher.is_none()
        && crate::membw::numa_unavailable().is_none())
    .then(|| {
        let slot = std::rc::Rc::new(std::cell::RefCell::new(None));
        let target = std::rc::Rc::clone(&slot);
        crate::timer::observe_spawn(move |child| {
            *target.borrow_mut() = Some(crate::membw::Sampler::spawn(child.pid));
        });
        slot
    });
    let measured = execute_and_measure(
        command,
        affinity,
        priority,
        capture,
        timeout,
        until,
        stdout_capture_limit,
        stderr_capture_limit,
    );
    crate::timer::clear_spawn_observer();
    // The plugins are stopped even if the run failed, to keep the protocol in step
    let collected = collector_run.map(crate::collector::finish_run);
    let scope_outcome = scope_watcher
        .and_then(|slot| slot.borrow_mut().take())
        .map(|watcher| watcher.finish());
    let mut result = measured
        .map_err(|error| {
            // A priority that needs privileges fails in the child: explain how
            // to get them
            let denied = error
                .downcast_ref::<std::io::Error>()
                .is_some_and(|e| e.kind() == std::io::ErrorKind::PermissionDenied);
            match crate::util::priority::permission_hint(priority) {
                Some(hint) if denied => error.context(format!(
                    "could not set '--priority {}': {hint}",
                    priority.as_str()
                )),
                _ => error,
            }
        })
        .with_context(|| format!("Failed to run command '{command_name}'"))?;
    if let Some(collected) = collected {
        result.collector_metrics = collected?;
    }
    // A timed-out run keeps no counters (its time is the timeout, not a run)
    result.hw_counters = open_counters
        .map(|open| open.read())
        .filter(|_| !result.timed_out);
    if membw_on {
        let bytes = crate::membw::end(membw_before);
        let node_bytes = numa_sampler
            .and_then(|slot| slot.borrow_mut().take())
            .and_then(|sampler| sampler.finish());
        result.membw = (!result.timed_out).then_some(crate::membw::Run {
            read_bytes: bytes.map(|b| b.0),
            write_bytes: bytes.map(|b| b.1),
            node_bytes,
        });
    }

    // If an interruption occurred while running the command, discard the run
    // regardless of whether the child exited 0 (e.g. child caught SIGINT and exited gracefully).
    if !interrupted_before && crate::util::interrupt::interrupted() {
        bail!(crate::error::Interrupted);
    }

    if !result.status.success() {
        if crate::util::interrupt::interrupted() {
            bail!(crate::error::Interrupted);
        }

        // If the process was terminated by the timeout watchdog, return Ok(result)
        // so callers can handle the timeout cleanly without failing as an unhandled error.
        if result.timed_out {
            return Ok(result);
        }

        use crate::util::exit_code::extract_exit_code;

        let should_fail = match command_failure_action {
            CmdFailureAction::RaiseError => true,
            CmdFailureAction::IgnoreAllFailures => false,
            CmdFailureAction::IgnoreSpecificFailures(ref codes) => {
                // Only fail if the exit code is not in the list of codes to ignore
                if let Some(exit_code) = extract_exit_code(result.status) {
                    !codes.contains(&exit_code)
                } else {
                    // If we can't extract an exit code, treat it as a failure
                    true
                }
            }
        };

        if should_fail {
            let when = iteration.describe();
            let cause = if result.until_matched == Some(false) {
                "Command exited without matching '--until' pattern".to_string()
            } else {
                result
                    .status
                    .code()
                    .map_or("The process has been terminated by a signal".into(), |c| {
                        format!("Command terminated with non-zero exit code {c}")
                    })
            };
            match &result.captured {
                Some(captured) => bail!(
                    "{cause} in {when}. Use the '-i'/'--ignore-exit-code' option if you want \
                     to ignore this.\n{}",
                    format_captured_output(captured)
                ),
                None => bail!(
                    "{cause} in {when}. Use the '-i'/'--ignore-exit-code' option if you want \
                     to ignore this. Alternatively, use the '--show-output-on-failure' (or \
                     '--show-output') option to debug what went wrong."
                ),
            }
        } else if let Some(captured) = &result.captured {
            warn_failed_run_output(command_name, iteration, captured);
        }
    }

    if validate_stdout && result.status.success() && !result.timed_out {
        result.validation_stdout = result.captured.as_ref().map(|c| c.stdout.clone());
    }

    if capture_metrics {
        let stdout = result
            .captured
            .as_ref()
            .map(|c| {
                if output_metrics_stderr {
                    c.stderr.as_slice()
                } else {
                    c.stdout.as_slice()
                }
            })
            .unwrap_or(&[]);
        for metric in output_metrics {
            if let Some(val) = metric.extract(stdout) {
                result.custom_metrics.insert(metric.name.clone(), val);
            } else {
                let should_fail = match command_failure_action {
                    CmdFailureAction::RaiseError => true,
                    CmdFailureAction::IgnoreAllFailures => false,
                    CmdFailureAction::IgnoreSpecificFailures(_) => true,
                };
                let when = iteration.describe();
                if should_fail {
                    bail!(
                        "Metric '{}' could not be extracted from output in {when}. Use the '-i'/'--ignore-failure' option if you want to ignore this.",
                        metric.name
                    );
                } else {
                    eprintln!(
                        "{} metric '{}' could not be extracted from output in {when} (ignored).",
                        crate::output::colors::yellow("Warning:"),
                        metric.name
                    );
                }
            }
        }
    }

    if let Some((tool, replica)) = valgrind_command {
        let outcome = crate::valgrind::measure(tool, &replica).with_context(|| {
            format!("'--collector {}' failed for '{command_name}'", tool.name())
        })?;
        let failed = !outcome.status.success()
            && match command_failure_action {
                CmdFailureAction::RaiseError => true,
                CmdFailureAction::IgnoreAllFailures => false,
                CmdFailureAction::IgnoreSpecificFailures(ref codes) => {
                    crate::util::exit_code::extract_exit_code(outcome.status)
                        .is_none_or(|code| !codes.contains(&code))
                }
            };
        if failed {
            bail!(
                "'{command_name}' exited with {} under valgrind --tool={}. Use '-i' to ignore \
                 this.",
                outcome.status,
                tool.name()
            );
        }
        result.collector_metrics.extend(outcome.metrics);
    }

    if let Some(file) = &region_file {
        collect_regions(file, regions, &mut result, command_name)?;
        if let Some(outcome) = &scope_outcome {
            let names = crate::region_scope::counter_names(counters);
            for (name, delta) in crate::region_scope::totals(&outcome.markers) {
                if let Some(delta) = delta.filter(|_| regions.contains(&name)) {
                    for (metric, value) in crate::region_scope::series(&delta, &names) {
                        result
                            .custom_metrics
                            .insert(crate::region_scope::key(&name, &metric), value);
                    }
                }
            }
        }
    }

    Ok(result)
}

/// `--region`: read what the run reported and store, for every requested
/// region the program reported, its total time and number of start/stop pairs.
/// A region the run did not report stays out (it becomes `null`, never 0).
fn collect_regions(
    file: &crate::region::RunFile,
    regions: &[String],
    result: &mut TimerResult,
    command_name: &str,
) -> Result<()> {
    let report = file
        .read()
        .with_context(|| format!("Invalid region data from command '{command_name}'"))?;
    let Some(report) = report else {
        // a run that failed (ignored with '-i') may have died before it wrote anything
        if result.status.success() {
            bail!(
                "Command '{command_name}' reported no region. With '--region' the program must \
                 bracket the code to measure with the perfratio region SDK (see sdk/ and \
                 docs/specs/region-protocol.md); the SDK reads {} and {}. A program that is not \
                 instrumented cannot be measured with '--region'.",
                crate::region::ENV_FILE,
                crate::region::ENV_PROTOCOL
            );
        }
        return Ok(());
    };
    for name in regions {
        if let Some(totals) = report.regions.get(name) {
            result
                .custom_metrics
                .insert(crate::region::time_key(name), totals.seconds);
            result
                .custom_metrics
                .insert(crate::region::count_key(name), totals.count as f64);
        }
    }
    result.region_sdk = report.sdk;
    Ok(())
}

/// Number of lines of each stream shown for a failed run
const CAPTURED_LINES: usize = 20;
/// Longer lines (e.g. binary output) are cut to their last this many
/// characters (the end of the output is usually the interesting part)
const CAPTURED_LINE_CHARS: usize = 300;
/// With '-i', the output of at most this many failed runs is shown
const MAX_FAILED_RUN_OUTPUTS: usize = 3;

/// The last lines of a captured stream, with control characters escaped
/// (the output is untrusted and must not control the terminal).
fn tail_lines(bytes: &[u8]) -> Option<(usize, String)> {
    let text = String::from_utf8_lossy(bytes);
    let lines: Vec<&str> = text.lines().collect();
    if lines.iter().all(|line| line.trim().is_empty()) {
        return None;
    }
    let tail = &lines[lines.len().saturating_sub(CAPTURED_LINES)..];
    let shown = tail
        .iter()
        .map(|line| {
            let chars = line.chars().count();
            let cut = chars.saturating_sub(CAPTURED_LINE_CHARS);
            let line: String = line.chars().skip(cut).collect();
            let line = crate::util::sanitize::escape_control_chars(&line).into_owned();
            if cut > 0 {
                format!("({cut} earlier characters) … {line}")
            } else {
                line
            }
        })
        .collect::<Vec<_>>()
        .join("\n");
    Some((tail.len(), shown))
}

/// The captured stderr and stdout of a failed run, for an error or warning.
fn format_captured_output(captured: &crate::timer::CapturedOutput) -> String {
    let mut out = String::new();
    for (name, bytes) in [("stderr", &captured.stderr), ("stdout", &captured.stdout)] {
        if let Some((count, lines)) = tail_lines(bytes) {
            out.push_str(&format!("──── {name} (last {count} lines) ────\n{lines}\n"));
        }
    }
    if out.is_empty() {
        out.push_str("(the command produced no output)\n");
    }
    out
}

/// '-i' with '--show-output-on-failure': show the output of the first failed
/// runs as a warning and continue.
fn warn_failed_run_output(
    command_name: &str,
    iteration: BenchmarkIteration,
    captured: &crate::timer::CapturedOutput,
) {
    use std::sync::atomic::{AtomicUsize, Ordering};
    static SHOWN: AtomicUsize = AtomicUsize::new(0);

    match SHOWN.fetch_add(1, Ordering::Relaxed) {
        shown if shown < MAX_FAILED_RUN_OUTPUTS => {
            let run = iteration.describe();
            eprintln!(
                "{} '{}' failed in {run} (ignored):\n{}",
                crate::output::colors::yellow("Warning:"),
                crate::util::sanitize::escape_control_chars(command_name),
                format_captured_output(captured)
            );
        }
        MAX_FAILED_RUN_OUTPUTS => eprintln!(
            "{} the output of further failed runs is not shown.",
            crate::output::colors::yellow("Warning:")
        ),
        _ => {}
    }
}

/// Number of instances of one execution: `--concurrency` for warmup and
/// benchmark runs, 1 for `--prepare`, `--conclude`, `--setup` and `--cleanup`.
fn batch_size(command: &Command<'_>, options: &Options, iteration: BenchmarkIteration) -> usize {
    batch_size_of(command.concurrency_or(options.concurrency), iteration)
}

fn batch_size_of(concurrency: usize, iteration: BenchmarkIteration) -> usize {
    match iteration {
        BenchmarkIteration::NonBenchmarkRun | BenchmarkIteration::Hook { .. } => 1,
        BenchmarkIteration::Warmup(_) | BenchmarkIteration::Benchmark(_) => concurrency,
    }
}

/// One finished instance of a `--concurrency` batch.
pub struct BatchInstance {
    /// Start of the instance, relative to the start of the batch
    pub offset: Second,
    pub result: TimerResult,
}

/// Start `n` instances at the same time (one thread each, released together by
/// a barrier) and wait for all of them. Every instance is timed by its own
/// timer, so an early finisher is not charged the time of a later one.
fn run_batch(
    n: usize,
    run_one: impl Fn() -> Result<TimerResult> + Sync,
) -> Result<Vec<BatchInstance>> {
    let barrier = std::sync::Barrier::new(n);
    // Every instance is a run of its own: its own id and worker id
    let ids = crate::run_id::batch_ids(n);
    let registry = crate::timer::batch::BatchRegistry::default();
    let base = std::time::Instant::now();
    let outcomes: Vec<Result<BatchInstance>> = std::thread::scope(|scope| {
        let handles: Vec<_> = (0..n)
            .map(|worker| {
                let (registry, barrier, run_one) = (&registry, &barrier, &run_one);
                scope.spawn(move || {
                    let _installed = crate::timer::batch::install(registry);
                    let _identity = crate::run_id::enter_worker(ids, worker);
                    barrier.wait();
                    let offset = base.elapsed().as_secs_f64();
                    run_one().map(|result| BatchInstance { offset, result })
                })
            })
            .collect();
        handles
            .into_iter()
            .map(|handle| {
                handle
                    .join()
                    .unwrap_or_else(|_| Err(anyhow!("a benchmark instance thread panicked")))
            })
            .collect()
    });
    // An instance that failed to start killed the others: report that, not
    // the signals the killed instances died of
    if let Some((reason, killed)) = registry.abort_reason() {
        return Err(anyhow!(
            "--concurrency {n}: an instance failed to start ({reason}); \
             killed the {killed} instance(s) of this run that had already started"
        ));
    }
    // Report an interruption first, otherwise the first failing instance
    let mut instances = Vec::with_capacity(n);
    let mut first_error = None;
    for outcome in outcomes {
        match outcome {
            Ok(instance) => instances.push(instance),
            Err(error) => {
                let interrupted = error.downcast_ref::<crate::error::Interrupted>().is_some();
                if first_error.is_none() || interrupted {
                    first_error = Some(error);
                }
            }
        }
    }
    match first_error {
        Some(error) => Err(error),
        None => Ok(instances),
    }
}

/// Combine the instances of one run into the figures of the run (see
/// `docs/specs/concurrency.md`):
/// - `time_real`: makespan, from the earliest process start to the latest exit;
/// - `time_total`: the same, including the spawn overhead;
/// - `time_user`/`time_system`: sum over the instances;
/// - `memory_usage_byte`: maximum of any instance (the sum would count shared pages twice);
/// - `status`: that of the first failed instance, else of the first instance;
/// - `timed_out`: any instance timed out.
pub fn aggregate_batch(instances: Vec<BatchInstance>) -> (TimerResult, Vec<InstanceTiming>) {
    use crate::util::exit_code::extract_exit_code;
    let end = |i: &BatchInstance| i.offset + i.result.time_total;
    let start_total = instances.iter().map(|i| i.offset).fold(f64::MAX, f64::min);
    let start_real = instances
        .iter()
        .map(|i| i.offset + (i.result.time_total - i.result.time_real).max(0.0))
        .fold(f64::MAX, f64::min);
    let last_end = instances.iter().map(end).fold(0.0, f64::max);

    let timings = instances
        .iter()
        .map(|i| InstanceTiming {
            time_real: i.result.time_real,
            exit_code: extract_exit_code(i.result.status),
        })
        .collect();

    // A column is only known if every instance reports it
    let add = |a: Option<u64>, b: Option<u64>| a.zip(b).map(|(a, b)| a + b);
    let counters = instances
        .iter()
        .filter_map(|i| i.result.counters)
        .reduce(|a, b| ResourceCounters {
            voluntary_ctx_switches: add(a.voluntary_ctx_switches, b.voluntary_ctx_switches),
            involuntary_ctx_switches: add(a.involuntary_ctx_switches, b.involuntary_ctx_switches),
            minor_faults: add(a.minor_faults, b.minor_faults),
            major_faults: add(a.major_faults, b.major_faults),
            block_input_ops: add(a.block_input_ops, b.block_input_ops),
            block_output_ops: add(a.block_output_ops, b.block_output_ops),
        });

    let status = instances
        .iter()
        .find(|i| !i.result.status.success())
        .unwrap_or(&instances[0])
        .result
        .status;
    let aggregate = TimerResult {
        time_real: (last_end - start_real).max(0.0),
        time_total: (last_end - start_total).max(0.0),
        time_user: instances.iter().map(|i| i.result.time_user).sum(),
        time_system: instances.iter().map(|i| i.result.time_system).sum(),
        memory_usage_byte: instances
            .iter()
            .map(|i| i.result.memory_usage_byte)
            .max()
            .unwrap_or(0),
        counters,
        hw_counters: sum_hw_counters(&instances),
        // system-wide counters of overlapping instances cannot be told apart
        membw: None,
        status,
        captured: None,
        timed_out: instances.iter().any(|i| i.result.timed_out),
        until_matched: None,
        custom_metrics: std::collections::BTreeMap::new(),
        collector_metrics: std::collections::BTreeMap::new(),
        region_sdk: None,
        leftover_processes: instances.iter().any(|i| i.result.leftover_processes),
        validation_stdout: None,
    };
    (aggregate, timings)
}

/// `--counters` with `--concurrency`: the counts of the whole batch, summed per
/// event over the instances (each instance has its own counters on its own
/// thread). An event is `None` if any instance could not read it.
fn sum_hw_counters(instances: &[BatchInstance]) -> Option<crate::perf_counters::HwReading> {
    instances
        .iter()
        .map(|i| i.result.hw_counters.clone())
        .reduce(|a, b| {
            let (a, b) = (a?, b?);
            Some(
                a.into_iter()
                    .zip(b)
                    .map(|(x, y)| {
                        let (x, y) = (x?, y?);
                        Some(crate::pmu_scaling::ScaledCounter {
                            value: x.value.saturating_add(y.value),
                            raw: x.raw.saturating_add(y.raw),
                            time_enabled: x.time_enabled.max(y.time_enabled),
                            time_running: if x.scaled() || y.scaled() {
                                x.time_running.min(y.time_running)
                            } else {
                                x.time_enabled.max(y.time_enabled)
                            },
                        })
                    })
                    .collect(),
            )
        })
        .flatten()
}

pub struct RawExecutor<'a> {
    options: &'a Options,
    /// Median fork/exec counter overhead per active event (`--counters`)
    counter_overhead: Vec<u64>,
    floor: crate::calibration::FloorState,
}

impl<'a> RawExecutor<'a> {
    pub fn new(options: &'a Options) -> Self {
        RawExecutor {
            options,
            counter_overhead: vec![],
            floor: Default::default(),
        }
    }
}

/// Number of calibration runs for the hardware counter overhead
const COUNTER_CALIBRATION_RUNS: usize = 20;

impl Executor for RawExecutor<'_> {
    fn run_command_and_measure(
        &self,
        command: &Command<'_>,
        iteration: BenchmarkIteration,
        command_failure_action: Option<CmdFailureAction>,
        output_policy: &CommandOutputPolicy,
    ) -> Result<(TimingResult, ExitStatus)> {
        let command = command.for_iteration(&iteration);
        let action =
            command_failure_action.unwrap_or_else(|| self.options.command_failure_action.clone());
        let run_one = || {
            run_command_and_measure_common(
                command.get_command()?,
                iteration,
                action.clone(),
                &self.options.command_input_policy,
                output_policy,
                &command.get_command_line(),
                ProcessSettings::from_options(self.options),
            )
        };
        let batch = batch_size(&command, self.options, iteration);
        let (mut result, instances) = if batch > 1 {
            aggregate_batch(run_batch(batch, run_one)?)
        } else {
            (run_one()?, Vec::new())
        };
        if let Some(hw) = result.hw_counters.as_mut() {
            crate::perf_counters::subtract_overhead(hw, &self.counter_overhead);
        }
        let status = result.status;

        Ok((
            TimingResult {
                time_real: result.time_real,
                time_total: result.time_total,
                time_user: result.time_user,
                time_system: result.time_system,
                memory_usage_byte: result.memory_usage_byte,
                energy_joules: None,
                counters: result.counters,
                hw_counters: result.hw_counters,
                membw: result.membw,
                timed_out: result.timed_out,
                custom_metrics: result.custom_metrics,
                collector_metrics: result.collector_metrics,
                region_sdk: result.region_sdk,
                stdout: result.validation_stdout,
                instances,
                leftover_processes: result.leftover_processes,
            },
            status,
        ))
    }

    /// Without a shell only the fork/exec work between enabling the counters
    /// and the `exec` of the command remains: measure it with `true`.
    fn calibrate(&mut self) -> Result<()> {
        let _calibration = crate::run_id::enter_calibration();
        if !crate::perf_counters::needs_calibration(
            self.options.counters.as_ref(),
            self.options.topdown.as_ref(),
        ) {
            return Ok(());
        }
        let mut samples = vec![];
        for _ in 0..COUNTER_CALIBRATION_RUNS {
            // A missing `true` only means no calibration: counts stay gross
            let Ok((r, _)) = self.run_command_and_measure(
                &Command::new(None, "true"),
                BenchmarkIteration::NonBenchmarkRun,
                None,
                &CommandOutputPolicy::Null,
            ) else {
                return Ok(());
            };
            samples.extend(r.hw_counters);
        }
        self.counter_overhead = crate::perf_counters::calibrated_overhead(
            &samples,
            self.options.counters.as_ref(),
            self.options.topdown.as_ref(),
        );
        Ok(())
    }

    fn time_overhead(&self) -> Second {
        0.0
    }

    fn floor(&self) -> crate::calibration::FloorState {
        self.floor
    }

    fn set_floor(&mut self, floor: crate::calibration::FloorState) {
        self.floor = floor;
    }
}

pub struct ShellExecutor<'a> {
    options: &'a Options,
    shell: &'a Shell,
    shell_spawning_time: Option<TimingResult>,
    /// Median shell spawn counter overhead per active event (`--counters`)
    counter_overhead: Vec<u64>,
    floor: crate::calibration::FloorState,
}

impl<'a> ShellExecutor<'a> {
    pub fn new(shell: &'a Shell, options: &'a Options) -> Self {
        ShellExecutor {
            shell,
            options,
            shell_spawning_time: None,
            counter_overhead: vec![],
            floor: Default::default(),
        }
    }
}

/// `cmd.exe /C ./app.exe` fails ("'.' is not recognized as an internal or
/// external command"): cmd only understands backslashes in the program path.
/// Rewrite the forward slashes of a relative program path (`./…`, `../…`) to
/// backslashes. The arguments are left untouched.
#[cfg(any(windows, test))]
fn normalize_relative_command_path_for_cmd(command_line: &str) -> String {
    if !(command_line.starts_with("./") || command_line.starts_with("../")) {
        return command_line.to_string();
    }
    let end = command_line
        .find(char::is_whitespace)
        .unwrap_or(command_line.len());
    format!(
        "{}{}",
        command_line[..end].replace('/', "\\"),
        &command_line[end..]
    )
}

impl Executor for ShellExecutor<'_> {
    fn run_command_and_measure(
        &self,
        command: &Command<'_>,
        iteration: BenchmarkIteration,
        command_failure_action: Option<CmdFailureAction>,
        output_policy: &CommandOutputPolicy,
    ) -> Result<(TimingResult, ExitStatus)> {
        let command = command.for_iteration(&iteration);
        let on_windows_cmd = cfg!(windows) && *self.shell == Shell::Default("cmd.exe");
        let build = || {
            let mut command_builder = self.shell.command();
            command_builder.arg(if on_windows_cmd { "/C" } else { "-c" });

            // Windows needs special treatment for its behavior on parsing cmd arguments
            if on_windows_cmd {
                #[cfg(windows)]
                command_builder.raw_arg(normalize_relative_command_path_for_cmd(
                    &command.get_command_line(),
                ));
            } else {
                command_builder.arg(command.get_command_line());
            }
            command_builder
        };
        let action =
            command_failure_action.unwrap_or_else(|| self.options.command_failure_action.clone());
        let run_one = || {
            run_command_and_measure_common(
                build(),
                iteration,
                action.clone(),
                &self.options.command_input_policy,
                output_policy,
                &command.get_command_line(),
                ProcessSettings::from_options(self.options),
            )
        };
        let batch = batch_size(&command, self.options, iteration);
        let (mut result, mut instances) = if batch > 1 {
            aggregate_batch(run_batch(batch, run_one)?)
        } else {
            (run_one()?, Vec::new())
        };

        // Subtract shell spawning time. The spawns of a batch overlap, so the
        // makespan loses it once; CPU time and each instance lose it per instance.
        if let Some(ref spawning_time) = self.shell_spawning_time {
            let copies = batch.max(1) as f64;
            result.time_real = (result.time_real - spawning_time.time_real).max(0.0);
            result.time_total = (result.time_total - spawning_time.time_total).max(0.0);
            result.time_user = (result.time_user - spawning_time.time_user * copies).max(0.0);
            result.time_system = (result.time_system - spawning_time.time_system * copies).max(0.0);
            for instance in &mut instances {
                instance.time_real = (instance.time_real - spawning_time.time_real).max(0.0);
            }
        }
        if let Some(hw) = result.hw_counters.as_mut() {
            crate::perf_counters::subtract_overhead(hw, &self.counter_overhead);
        }
        let status = result.status;

        Ok((
            TimingResult {
                time_real: result.time_real,
                time_total: result.time_total,
                time_user: result.time_user,
                time_system: result.time_system,
                memory_usage_byte: result.memory_usage_byte,
                energy_joules: None,
                counters: result.counters,
                hw_counters: result.hw_counters,
                membw: result.membw,
                timed_out: result.timed_out,
                custom_metrics: result.custom_metrics,
                collector_metrics: result.collector_metrics,
                region_sdk: result.region_sdk,
                stdout: result.validation_stdout,
                instances,
                leftover_processes: result.leftover_processes,
            },
            status,
        ))
    }

    /// Measure the average shell spawning time
    fn calibrate(&mut self) -> Result<()> {
        let _calibration = crate::run_id::enter_calibration();
        const COUNT: u64 = 50;
        let progress_bar = if self.options.output_style != OutputStyleOption::Disabled {
            Some(get_progress_bar(
                COUNT,
                "Measuring shell spawning time",
                self.options.output_style,
            ))
        } else {
            None
        };

        let mut times_real: Vec<Second> = vec![];
        let mut times_user: Vec<Second> = vec![];
        let mut times_system: Vec<Second> = vec![];
        let mut hw_samples = vec![];

        for _ in 0..COUNT {
            // Just run the shell without any command
            let res = self.run_command_and_measure(
                &Command::new(None, ""),
                BenchmarkIteration::NonBenchmarkRun,
                None,
                &CommandOutputPolicy::Null,
            );

            match res {
                Err(error) => {
                    let shell_cmd = if cfg!(windows) {
                        format!("{} /C \"\"", self.shell)
                    } else {
                        format!("{} -c \"\"", self.shell)
                    };

                    // Keep the cause (e.g. a '--priority' permission error)
                    return Err(error.context(format!(
                        "Could not measure the shell execution time (make sure you can run '{shell_cmd}')"
                    )));
                }
                Ok((r, _)) => {
                    times_real.push(r.time_real);
                    times_user.push(r.time_user);
                    times_system.push(r.time_system);
                    hw_samples.extend(r.hw_counters);
                }
            }

            if let Some(bar) = progress_bar.as_ref() {
                bar.inc(1)
            }
        }

        if let Some(bar) = progress_bar.as_ref() {
            bar.finish_and_clear()
        }

        if crate::perf_counters::needs_calibration(
            self.options.counters.as_ref(),
            self.options.topdown.as_ref(),
        ) {
            self.counter_overhead = crate::perf_counters::calibrated_overhead(
                &hw_samples,
                self.options.counters.as_ref(),
                self.options.topdown.as_ref(),
            );
        }

        self.shell_spawning_time = Some(TimingResult {
            time_real: mean(&times_real),
            time_total: mean(&times_real),
            time_user: mean(&times_user),
            time_system: mean(&times_system),
            memory_usage_byte: 0,
            energy_joules: None,
            counters: None,
            hw_counters: None,
            membw: None,
            timed_out: false,
            custom_metrics: std::collections::BTreeMap::new(),
            collector_metrics: std::collections::BTreeMap::new(),
            region_sdk: None,
            instances: Vec::new(),
            leftover_processes: false,
            stdout: None,
        });

        Ok(())
    }

    fn uses_shell(&self) -> bool {
        true
    }

    fn time_overhead(&self) -> Second {
        // Zero before `calibrate()` has measured the shell spawning time
        self.shell_spawning_time
            .as_ref()
            .map_or(0.0, |t| t.time_real)
    }

    fn floor(&self) -> crate::calibration::FloorState {
        self.floor
    }

    fn set_floor(&mut self, floor: crate::calibration::FloorState) {
        self.floor = floor;
    }
}

#[derive(Clone)]
pub struct MockExecutor {
    shell: Option<String>,
    timeout: Option<std::time::Duration>,
    counters: Option<crate::perf_counters::CounterConfig>,
    topdown: Option<crate::topdown::TopdownConfig>,
    concurrency: usize,
    regions: Vec<String>,
    /// `--region-scope`: metrics simulated inside each region
    scoped: Vec<String>,
    validation: Option<crate::validation::ValidationConfig>,
    /// `--persistent`: simulate a program that warms up over its first iterations
    persistent: bool,
}

impl MockExecutor {
    pub fn new(shell: Option<String>, timeout: Option<std::time::Duration>) -> Self {
        MockExecutor {
            shell,
            timeout,
            counters: None,
            topdown: None,
            concurrency: 1,
            regions: Vec::new(),
            scoped: Vec::new(),
            validation: None,
            persistent: false,
        }
    }

    /// Simulate `--persistent`: the first measured iterations take 4, 2 and 1.5 times as long
    /// (every `--warmup` iteration 4 times), so the warm-up detection has a known answer.
    pub fn with_persistent(mut self, persistent: bool) -> Self {
        self.persistent = persistent;
        self
    }

    /// Simulate `--region-scope`: inside a region the CPU time is 60% user and 20% system
    /// of the region time, energy is 10 J/s and a counter counts 1e9 per second.
    pub fn with_region_scope(mut self, metrics: Vec<String>) -> Self {
        self.scoped = metrics;
        self
    }

    /// Simulate `--region`: every region takes half of the run time, in one
    /// start/stop pair.
    pub fn with_regions(mut self, regions: &[String]) -> Self {
        self.regions = regions.to_vec();
        self
    }

    /// Simulate the stdout of validated runs (`--expect-output-sha256`,
    /// `--validate`): the words after the fifth of `sleep <s> <user> <system>
    /// <memory> <words…>`, else empty output.
    pub fn with_validation(
        mut self,
        validation: Option<crate::validation::ValidationConfig>,
    ) -> Self {
        self.validation = validation;
        self
    }

    /// Simulate `--topdown` with deterministic values.
    pub fn with_topdown(mut self, topdown: Option<crate::topdown::TopdownConfig>) -> Self {
        self.topdown = topdown.filter(|t| t.is_active());
        self
    }

    /// Simulate `--counters` with deterministic values.
    pub fn with_counters(mut self, counters: Option<crate::perf_counters::CounterConfig>) -> Self {
        self.counters = counters.filter(|c| c.is_active());
        self
    }

    /// `--concurrency N`: simulate N instances per run. Instance `i` takes
    /// `(1 + 0.01 * i)` times the requested time, so the makespan is that of
    /// the last instance and the instance times are distinct but deterministic.
    pub fn with_concurrency(mut self, concurrency: usize) -> Self {
        self.concurrency = concurrency.max(1);
        self
    }

    /// `--debug-mode` doesn't run anything: it only understands commands of
    /// the form `sleep <seconds> [user] [system] [memory]` and reports those measurements.
    fn extract_measurements<S: AsRef<str>>(
        sleep_command: S,
    ) -> Result<(Second, Second, Second, u64)> {
        let command = sleep_command.as_ref();
        let parts: Vec<&str> = command.split_whitespace().collect();
        if parts.is_empty() || parts[0] != "sleep" {
            bail!(
                "'--debug-mode' only simulates commands of the form 'sleep <seconds>', \
                 got '{command}'"
            );
        }
        if parts.len() < 2 {
            bail!("'--debug-mode' requires sleep duration, got '{command}'");
        }
        let requested = parts[1]
            .parse::<Second>()
            .ok()
            .filter(|s| s.is_finite() && *s >= 0.0)
            .ok_or_else(|| {
                anyhow!(
                    "'--debug-mode' only simulates commands of the form 'sleep <seconds>', \
                     got '{command}'"
                )
            })?;

        let time_user = if parts.len() > 2 {
            parts[2]
                .parse::<Second>()
                .ok()
                .filter(|s| s.is_finite() && *s >= 0.0)
                .ok_or_else(|| anyhow!("Invalid user time in '{command}'"))?
        } else {
            0.0
        };

        let time_system = if parts.len() > 3 {
            parts[3]
                .parse::<Second>()
                .ok()
                .filter(|s| s.is_finite() && *s >= 0.0)
                .ok_or_else(|| anyhow!("Invalid system time in '{command}'"))?
        } else {
            0.0
        };

        let memory_usage_byte = if parts.len() > 4 {
            parts[4]
                .parse::<u64>()
                .map_err(|_| anyhow!("Invalid memory bytes in '{command}'"))?
        } else {
            0
        };

        Ok((requested, time_user, time_system, memory_usage_byte))
    }

    fn extract_time<S: AsRef<str>>(sleep_command: S) -> Result<Second> {
        Self::extract_measurements(sleep_command).map(|m| m.0)
    }
}

/// Simulated stdout of a `--debug-mode` command: see `MockExecutor::with_validation`
fn mock_stdout(command_line: &str) -> Vec<u8> {
    let words: Vec<&str> = command_line.split_whitespace().skip(5).collect();
    if words.is_empty() {
        Vec::new()
    } else {
        format!("{}\n", words.join(" ")).into_bytes()
    }
}

impl Executor for MockExecutor {
    fn run_command_and_measure(
        &self,
        command: &Command<'_>,
        iteration: BenchmarkIteration,
        _command_failure_action: Option<CmdFailureAction>,
        _output_policy: &CommandOutputPolicy,
    ) -> Result<(TimingResult, ExitStatus)> {
        let command = command.for_iteration(&iteration);
        #[cfg(unix)]
        let status = {
            use std::os::unix::process::ExitStatusExt;
            ExitStatus::from_raw(0)
        };

        #[cfg(windows)]
        let status = {
            use std::os::windows::process::ExitStatusExt;
            ExitStatus::from_raw(0)
        };

        let (requested, time_user, time_system, memory_usage_byte) =
            Self::extract_measurements(command.get_command_line())?;
        let timed_out = self.timeout.is_some_and(|t| requested > t.as_secs_f64());
        let time_real = if timed_out {
            self.timeout.unwrap().as_secs_f64()
        } else if self.persistent {
            requested
                * match iteration {
                    BenchmarkIteration::Warmup(_) => 4.0,
                    BenchmarkIteration::Benchmark(0) => 4.0,
                    BenchmarkIteration::Benchmark(1) => 2.0,
                    BenchmarkIteration::Benchmark(2) => 1.5,
                    _ => 1.0,
                }
        } else {
            requested
        };

        let n = batch_size_of(command.concurrency_or(self.concurrency), iteration);
        let instances: Vec<InstanceTiming> = if n > 1 {
            (0..n)
                .map(|i| InstanceTiming {
                    time_real: time_real * (1.0 + 0.01 * i as f64),
                    exit_code: Some(0),
                })
                .collect()
        } else {
            Vec::new()
        };
        let copies = n as f64;
        let time_real = instances.last().map_or(time_real, |i| i.time_real);

        Ok((
            TimingResult {
                time_real,
                time_total: time_real,
                time_user: time_user * copies,
                time_system: time_system * copies,
                memory_usage_byte,
                energy_joules: None,
                counters: None,
                hw_counters: (self.counters.is_some() || self.topdown.is_some())
                    .then(|| {
                        let mut reading = self
                            .counters
                            .as_ref()
                            .map(|c| crate::perf_counters::mock_reading(c, time_real))
                            .unwrap_or_default();
                        if let Some(plan) = self.topdown.as_ref().and_then(|t| t.plan.as_ref()) {
                            reading.extend(crate::topdown::mock_reading(plan, time_real));
                        }
                        reading
                    })
                    .filter(|_| !timed_out),
                membw: (crate::membw::enabled() && !timed_out)
                    .then(|| crate::membw::mock_run(time_real)),
                timed_out,
                collector_metrics: std::collections::BTreeMap::new(),
                custom_metrics: self
                    .regions
                    .iter()
                    .filter(|_| !timed_out)
                    .flat_map(|name| {
                        let region = time_real / 2.0;
                        let scoped = self.scoped.iter().map(move |metric| {
                            let value = match metric.as_str() {
                                crate::region_scope::CPU_USER => region * 0.6,
                                crate::region_scope::CPU_SYSTEM => region * 0.2,
                                crate::region_scope::ENERGY => region * 10.0,
                                _ => (region * 1e9).round(),
                            };
                            (crate::region_scope::key(name, metric), value)
                        });
                        [
                            (crate::region::time_key(name), region),
                            (crate::region::count_key(name), 1.0),
                        ]
                        .into_iter()
                        .chain(scoped)
                    })
                    .collect(),
                region_sdk: self.persistent.then(|| "mock/1.0.0".to_string()),
                instances,
                leftover_processes: false,
                stdout: self
                    .validation
                    .as_ref()
                    .is_some_and(|v| v.applies_to(iteration))
                    .then(|| mock_stdout(&command.get_command_line())),
            },
            status,
        ))
    }

    fn calibrate(&mut self) -> Result<()> {
        // Validate the simulated shell (`--debug-mode --shell 'sleep …'`), so
        // that `time_overhead` can't fail later
        if let Some(shell) = &self.shell {
            Self::extract_time(shell)?;
        }
        Ok(())
    }

    fn time_overhead(&self) -> Second {
        self.shell
            .as_ref()
            .and_then(|shell| Self::extract_time(shell).ok())
            .unwrap_or(0.0)
    }
}

#[test]
fn test_mock_executor_extract_time() {
    assert_eq!(MockExecutor::extract_time("sleep 0.1").unwrap(), 0.1);
    for invalid in ["echo hi", "sleep", "sleep abc", "sleep -1", "sleep inf"] {
        assert!(MockExecutor::extract_time(invalid).is_err(), "{invalid}");
    }
}

#[test]
fn test_normalize_relative_command_path_for_cmd() {
    for (input, expected) in [
        ("./app.exe", ".\\app.exe"),
        (
            "./target/release/app.exe --x a/b",
            ".\\target\\release\\app.exe --x a/b",
        ),
        ("../bin/app.exe\t./x", "..\\bin\\app.exe\t./x"),
        ("app.exe ./x", "app.exe ./x"),
        ("C:/tools/app.exe", "C:/tools/app.exe"),
        (".hidden/app", ".hidden/app"),
        ("", ""),
    ] {
        assert_eq!(normalize_relative_command_path_for_cmd(input), expected);
    }
}

#[test]
fn captured_output_is_tailed_escaped_and_cut() {
    let many_lines: String = (1..=30).map(|i| format!("line {i}\n")).collect();
    let (count, text) = tail_lines(many_lines.as_bytes()).unwrap();
    assert_eq!(count, CAPTURED_LINES);
    assert!(text.starts_with("line 11\n") && text.ends_with("line 30"));

    let (_, text) = tail_lines(b"\x1b[31mred\x07").unwrap();
    assert_eq!(text, "\\u{1b}[31mred\\u{7}");

    let (_, text) = tail_lines(&[b'x'; 1000]).unwrap();
    assert!(text.starts_with("(700 earlier characters) … x"), "{text}");
    let mut long_line = vec![0u8; 1000];
    long_line.extend_from_slice(b"the error");
    let (_, text) = tail_lines(&long_line).unwrap();
    assert!(text.ends_with("the error"), "{text}");

    assert!(tail_lines(b"").is_none());
    assert!(tail_lines(b"\n  \n").is_none());
    assert_eq!(
        format_captured_output(&crate::timer::CapturedOutput::default()),
        "(the command produced no output)\n"
    );
}

#[cfg(test)]
mod batch_tests {
    use super::*;

    fn status(code: i32) -> ExitStatus {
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

    fn instance(offset: f64, real: f64, user: f64, memory: u64, code: i32) -> BatchInstance {
        BatchInstance {
            offset,
            result: TimerResult {
                time_real: real,
                time_total: real,
                time_user: user,
                time_system: user / 2.0,
                memory_usage_byte: memory,
                counters: None,
                hw_counters: None,
                membw: None,
                status: status(code),
                captured: None,
                timed_out: false,
                until_matched: None,
                custom_metrics: Default::default(),
                collector_metrics: Default::default(),
                region_sdk: None,
                leftover_processes: false,
                validation_stdout: None,
            },
        }
    }

    #[test]
    fn hardware_counters_of_a_batch_are_summed() {
        use crate::pmu_scaling::ScaledCounter;
        let c = |value, enabled, running| {
            Some(ScaledCounter {
                value,
                raw: value,
                time_enabled: enabled,
                time_running: running,
            })
        };
        let mut a = instance(0.0, 0.1, 0.1, 1, 0);
        let mut b = instance(0.0, 0.1, 0.1, 1, 0);
        a.result.hw_counters = Some(vec![c(100, 10, 10), c(5, 10, 10)]);
        b.result.hw_counters = Some(vec![c(200, 20, 10), None]);
        let (aggregate, _) = aggregate_batch(vec![a, b]);
        let hw = aggregate.hw_counters.unwrap();
        assert_eq!(hw[0].unwrap().value, 300);
        assert!(hw[0].unwrap().scaled());
        assert!(hw[1].is_none());
        let (none, _) = aggregate_batch(vec![instance(0.0, 0.1, 0.1, 1, 0)]);
        assert!(none.hw_counters.is_none());
    }

    #[test]
    fn early_finisher_is_not_charged_the_later_finishers_time() {
        // instance 0 starts at 0 and runs 0.1 s, instance 1 starts at 0.01 and runs 0.3 s
        let (aggregate, timings) = aggregate_batch(vec![
            instance(0.0, 0.1, 0.1, 10, 0),
            instance(0.01, 0.3, 0.2, 30, 0),
        ]);
        assert_eq!(timings[0].time_real, 0.1);
        assert_eq!(timings[1].time_real, 0.3);
        // makespan: from the first start (0) to the last exit (0.01 + 0.3)
        assert!((aggregate.time_real - 0.31).abs() < 1e-12);
        assert!((aggregate.time_user - 0.3).abs() < 1e-12);
        assert!((aggregate.time_system - 0.15).abs() < 1e-12);
        assert_eq!(aggregate.memory_usage_byte, 30);
        assert!(aggregate.status.success());
    }

    #[test]
    fn one_failing_instance_fails_the_run() {
        let (aggregate, timings) = aggregate_batch(vec![
            instance(0.0, 0.1, 0.0, 1, 0),
            instance(0.0, 0.1, 0.0, 1, 3),
        ]);
        assert!(!aggregate.status.success());
        assert_eq!(timings[0].exit_code, Some(0));
        assert_eq!(timings[1].exit_code, Some(3));
    }

    #[test]
    fn batch_runs_every_instance() {
        let counter = std::sync::atomic::AtomicUsize::new(0);
        let instances = run_batch(5, || {
            counter.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            Ok(instance(0.0, 0.0, 0.0, 0, 0).result)
        })
        .unwrap();
        assert_eq!(instances.len(), 5);
        assert_eq!(counter.load(std::sync::atomic::Ordering::SeqCst), 5);
        assert!(run_batch(3, || Err(anyhow!("boom"))).is_err());
    }

    #[test]
    fn only_warmup_and_benchmark_runs_use_the_concurrency() {
        let hook = BenchmarkIteration::Benchmark(1).hook();
        assert_eq!(batch_size_of(4, hook), 1);
        assert_eq!(batch_size_of(4, BenchmarkIteration::Warmup(0).hook()), 1);
        assert_eq!(batch_size_of(4, BenchmarkIteration::NonBenchmarkRun), 1);
        assert_eq!(batch_size_of(4, BenchmarkIteration::Warmup(0)), 4);
        assert_eq!(batch_size_of(4, BenchmarkIteration::Benchmark(0)), 4);
    }

    #[test]
    fn a_hook_keeps_the_iteration_value_of_its_run() {
        let run = BenchmarkIteration::Benchmark(3);
        assert_eq!(run.hook().to_env_var_value(), run.to_env_var_value());
        let warmup = BenchmarkIteration::Warmup(2);
        assert_eq!(warmup.hook().to_env_var_value(), warmup.to_env_var_value());
        // setup and cleanup have no run
        let none = BenchmarkIteration::NonBenchmarkRun;
        assert_eq!(none.hook(), none);
    }
}
