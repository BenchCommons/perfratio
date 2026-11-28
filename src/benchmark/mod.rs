pub mod benchmark_result;
pub mod executor;
pub mod order;
pub mod pool;
pub mod relative_speed;
pub mod scheduler;
pub mod timing_result;

use std::cmp;

use crate::benchmark::executor::BenchmarkIteration;
use crate::command::Command;
use crate::energy::{
    align_to_child, get_energy_sampler, idle_power, net_energy, EnergySampler, SHORT_RUN_SECONDS,
};
use crate::metric::Metric;
use crate::options::{
    CmdFailureAction, CommandOutputPolicy, ExecutorKind, FirstRunPolicy, Options,
    OutputStyleOption, PrecisionMetric, RunBounds,
};
use crate::outlier_detection::{
    detect_outliers, modified_zscores, outlier_indices, OutlierReport, MAX_DISCARD_FRACTION,
    OUTLIER_THRESHOLD,
};
use crate::output::format::{format_duration, format_duration_unit};
use crate::output::progress_bar::{
    format_progress_estimate, get_progress_bar, reset_progress_template,
    set_initial_measurement_template,
};
use crate::output::warnings::{OutlierWarningOptions, Warnings};
use crate::stats::deep::compute_deep_stats;
use crate::stats::diagnostics::Diagnostics;
use crate::util::exit_code::extract_exit_code;
use crate::util::min_max::{max, min};
use crate::util::units::{format_bytes, Second};
use benchmark_result::{BenchmarkResult, FirstRun, OmittedRun};
use timing_result::TimingResult;

use crate::output::colors;
use crate::stats::basic::{mean, median, standard_deviation};
use anyhow::{anyhow, bail, Context, Result};
use colored::Colorize as _;

use self::executor::Executor;

/// The `--energy-attribution` tracker, or `None` (with one warning) when the host counters
/// the model needs cannot be read on this machine. `--debug-mode` uses a simulated host.
fn make_attribution_tracker(options: &Options) -> Option<crate::energy::attribution::Tracker> {
    use crate::energy::attribution::{LinuxHostCpu, MockHostCpu, Tracker};
    let model = options
        .energy_attribution
        .filter(|_| options.measure_energy)?;
    let source: Box<dyn crate::energy::attribution::HostCpu> =
        if matches!(options.executor_kind, ExecutorKind::Mock(_)) {
            Box::new(MockHostCpu::default())
        } else {
            Box::new(LinuxHostCpu::new())
        };
    let tracker = Tracker::new(model, source);
    if matches!(options.executor_kind, ExecutorKind::Mock(_)) || tracker.is_supported() {
        return Some(tracker);
    }
    static ONCE: std::sync::Once = std::sync::Once::new();
    ONCE.call_once(|| {
        eprintln!(
            "Warning: '--energy-attribution {}' needs /proc/stat{} (Linux); it is unavailable \
             here, so no estimated energy is reported. The measured energy is unaffected.",
            match model {
                crate::energy::attribution::Model::CpuTime => "cpu-time",
                crate::energy::attribution::Model::Cgroup => "cgroup",
            },
            if model == crate::energy::attribution::Model::Cgroup {
                " and a readable cgroup cpu.stat / cpuacct.usage"
            } else {
                ""
            }
        )
    });
    None
}

/// Threshold for warning about fast execution time
/// Per-domain series for the export: only when every run has a reading of the same domains.
fn domains_series(
    runs: &[Option<Vec<(String, f64)>>],
    total_runs: usize,
) -> Option<std::collections::BTreeMap<String, Vec<f64>>> {
    if runs.is_empty() || runs.len() != total_runs {
        return None;
    }
    let first = runs[0].as_ref()?;
    let mut series: std::collections::BTreeMap<String, Vec<f64>> =
        first.iter().map(|(n, _)| (n.clone(), Vec::new())).collect();
    for run in runs {
        let run = run.as_ref()?;
        if run.len() != series.len() {
            return None;
        }
        for (name, joules) in run {
            series.get_mut(name)?.push(*joules);
        }
    }
    (!series.is_empty()).then_some(series)
}

pub const MIN_EXECUTION_TIME: Second = 5e-3;

/// Manages the state, execution steps, and metric collection for a single benchmark command.
pub struct BenchmarkRunner<'a> {
    pub number: usize,
    pub display_number: usize,
    pub command: &'a Command<'a>,
    pub options: &'a Options,
    pub executor: &'a dyn Executor,
    pub output_policy: &'a CommandOutputPolicy,
    pub preparation_command: Option<Command<'a>>,
    pub conclusion_command: Option<Command<'a>>,
    pub energy_sampler: Option<Box<dyn EnergySampler>>,
    /// Idle power from `--energy-baseline`, for net energy
    pub idle_watts: Option<f64>,
    pub times_real: Vec<Second>,
    pub times_user: Vec<Second>,
    pub times_system: Vec<Second>,
    pub memory_usage_byte: Vec<u64>,
    pub energy_measurements: Vec<Option<f64>>,
    /// Per-domain energy of each run (`--energy-domains`), aligned with `energy_measurements`
    pub domain_measurements: Vec<Option<Vec<(String, f64)>>>,
    /// Breakdown of the run being recorded, moved to `domain_measurements` with its time
    pending_domains: Option<Vec<(String, f64)>>,
    /// `--energy-attribution`: host CPU counters around each energy window
    attribution: Option<crate::energy::attribution::Tracker>,
    /// Estimated energy of each run, aligned with `energy_measurements`
    attribution_runs: Vec<Option<crate::energy::attribution::Estimate>>,
    /// Estimate of the run being recorded, moved to `attribution_runs` with its time
    pending_attribution: Option<crate::energy::attribution::Estimate>,
    /// Energy of the whole window of the last `stop_energy`, before the child-time alignment
    last_window_energy: Option<f64>,
    /// GPU utilization of each run (`--gpu`), aligned with `energy_measurements`
    pub gpu_util_measurements: Vec<Option<Vec<(String, f64)>>>,
    pending_gpu_util: Option<Vec<(String, f64)>>,
    pub exit_codes: Vec<Option<i32>>,
    /// `--concurrency N` (N > 1): instance wall times of every run, in spawn order
    pub instance_times: Vec<Vec<Second>>,
    /// `--concurrency N` (N > 1): instance exit codes of every run
    pub instance_exit_codes: Vec<Vec<Option<i32>>>,
    /// `PERFRATIO_RUN_ID` of every timed run, aligned with the times (with
    /// `--concurrency`: the id of instance 0, which `--prepare` and
    /// `--conclude` also see)
    pub run_ids: Vec<u64>,
    /// `--concurrency N` (N > 1): `PERFRATIO_RUN_ID` of every instance of every
    /// run; the position in the row is its `PERFRATIO_WORKER_ID`
    pub instance_run_ids: Vec<Vec<u64>>,
    /// A command, its `--prepare` or `--conclude` left processes behind
    leftover_processes: std::cell::Cell<bool>,
    /// OS resource counters per run (`None` where unavailable, e.g. Windows)
    pub resource_counters: Vec<Option<timing_result::ResourceCounters>>,
    /// Hardware counter totals per run (`--counters`), aligned with the times
    pub hw_counters: Vec<Option<crate::perf_counters::HwReading>>,
    /// Memory bandwidth and NUMA placement per run (`--membw`), aligned with the times
    pub membw_runs: Vec<Option<crate::membw::Run>>,
    /// Per-run parameter values of each run, as (name, value) pairs
    pub per_run_values: Vec<Vec<(String, String)>>,
    pub all_succeeded: bool,
    pub count: u64,
    /// Number of warmup runs performed and, for `--warmup auto`, whether the
    /// timings stabilized
    pub warmup: Option<WarmupSummary>,
    pub initial_total_time: f64,
    /// `--first-run=separate` with warmup: wall-clock time of the first warmup run
    pub cold_warmup_time: Option<Second>,
    /// `--subtract`: the baseline subtracted from every run
    pub baseline: Option<benchmark_result::Baseline>,
    /// Whether this runner timed out (`--timeout <DURATION>`)
    pub timed_out: bool,
    /// `--jobs`: the worker slots that executed at least one run
    pub workers_seen: std::collections::BTreeSet<usize>,
    /// `--jobs`: the worker slot of every run, aligned with the times (`None`:
    /// ran on the main thread)
    pub run_workers: Vec<Option<usize>>,
    /// Worker slot of the run being recorded (set by the pool)
    pub pending_worker: Option<usize>,
    /// Extracted custom metrics per run
    pub custom_metrics: std::collections::BTreeMap<String, Vec<Option<f64>>>,
    /// Collector metrics (`<collector>.<id>`) per run
    pub collector_metrics: std::collections::BTreeMap<String, Vec<Option<f64>>>,
    /// `--region`: SDK identifier the program reported
    pub region_sdk: Option<String>,
    /// Output validation of each run (`--expect-output-sha256`, `--validate`):
    /// `None` where the run was not checked, aligned with the times
    validity: Vec<Option<bool>>,
    /// Runs checked and runs found invalid so far
    validated_runs: u64,
    invalid_runs: u64,
    /// SHA-256 of the stdout of the first checked run
    first_output_sha256: Option<String>,
    /// cgroup throttling and temperature during the runs
    watch: crate::environment_watch::Watch,
}

const PREPARATION_ERROR: &str = "The preparation command terminated with a non-zero exit code. \
                                 Append ' || true' to the command if you are sure that this can be ignored.";
const CONCLUSION_ERROR: &str = "The conclusion command terminated with a non-zero exit code. \
                                Append ' || true' to the command if you are sure that this can be ignored.";

/// Run a `--prepare`, `--conclude`, `--setup` or `--cleanup` command.
fn run_intermediate(
    executor: &dyn Executor,
    output_policy: &CommandOutputPolicy,
    options: &Options,
    command: &Command<'_>,
    iteration: executor::BenchmarkIteration,
    kind: &'static str,
    error_output: &'static str,
) -> Result<TimingResult> {
    let (result, _) = executor
        .run_command_and_measure(
            command,
            iteration,
            Some(CmdFailureAction::RaiseError),
            output_policy,
        )
        .map_err(|_| anyhow!(error_output))?;

    if result.timed_out {
        let timeout_str = options
            .timeout
            .map(|t| format_duration(t.as_secs_f64(), options.time_unit).to_string())
            .unwrap_or_default();
        bail!("The {kind} command timed out (> {timeout_str}).");
    }
    Ok(result)
}

/// "1%", "0.5%"
fn format_percent(fraction: f64) -> String {
    let pct = fraction * 100.0;
    if pct == pct.round() {
        format!("{pct:.0}%")
    } else {
        format!("{pct}%")
    }
}

impl<'a> BenchmarkRunner<'a> {
    pub fn new(
        number: usize,
        display_number: usize,
        command: &'a Command<'a>,
        options: &'a Options,
        executor: &'a dyn Executor,
    ) -> Self {
        let output_policy = &options.command_output_policies[number];

        let preparation_command = options.preparation_command.as_ref().map(|values| {
            let preparation_command = if values.len() == 1 {
                &values[0]
            } else {
                &values[number]
            };
            Command::new_parametrized(
                None,
                preparation_command,
                command.get_parameters().iter().cloned(),
            )
            .with_per_run_parameters_of(command)
        });

        let conclusion_command = options.conclusion_command.as_ref().map(|values| {
            let conclusion_command = if values.len() == 1 {
                &values[0]
            } else {
                &values[number]
            };
            Command::new_parametrized(
                None,
                conclusion_command,
                command.get_parameters().iter().cloned(),
            )
            .with_per_run_parameters_of(command)
        });

        let energy_sampler = if options.measure_energy {
            if matches!(options.executor_kind, ExecutorKind::Mock(_)) {
                Some(Box::new(crate::energy::MockEnergySampler::new()) as Box<dyn EnergySampler>)
            } else {
                Some(get_energy_sampler(options.energy_backend))
            }
        } else {
            None
        };

        let attribution = make_attribution_tracker(options);
        let energy_sampler = match energy_sampler {
            Some(inner) if options.energy_gpu => {
                Some(if matches!(options.executor_kind, ExecutorKind::Mock(_)) {
                    // deterministic stand-in for the vendor libraries
                    Box::new(crate::energy::gpu::GpuSampler::new(
                        inner,
                        vec![Box::new(crate::energy::gpu::SimulatedGpu::new(
                            "nvml", 2, 2.0, 60.0,
                        ))],
                    )) as Box<dyn EnergySampler>
                } else {
                    crate::energy::gpu::with_gpu(inner)
                })
            }
            other => other,
        };

        let mut energy_sampler = energy_sampler;
        if options.energy_domains {
            if let Some(s) = energy_sampler.as_mut() {
                s.enable_domains();
            }
        }

        let idle_watts = match options.energy_baseline {
            Some(d) if options.measure_energy => idle_power(d, options.energy_backend),
            _ => None,
        };

        BenchmarkRunner {
            number,
            display_number,
            command,
            options,
            executor,
            output_policy,
            preparation_command,
            conclusion_command,
            energy_sampler,
            idle_watts,
            times_real: vec![],
            times_user: vec![],
            times_system: vec![],
            memory_usage_byte: vec![],
            energy_measurements: vec![],
            domain_measurements: vec![],
            pending_domains: None,
            attribution,
            attribution_runs: vec![],
            pending_attribution: None,
            last_window_energy: None,
            gpu_util_measurements: vec![],
            pending_gpu_util: None,
            exit_codes: vec![],
            instance_times: vec![],
            instance_exit_codes: vec![],
            run_ids: vec![],
            instance_run_ids: vec![],
            leftover_processes: std::cell::Cell::new(false),
            resource_counters: vec![],
            hw_counters: vec![],
            membw_runs: vec![],
            per_run_values: vec![],
            validity: vec![],
            validated_runs: 0,
            invalid_runs: 0,
            first_output_sha256: None,
            watch: if !matches!(options.executor_kind, ExecutorKind::Mock(_))
                || crate::system_check::fake_root().is_some()
            {
                crate::environment_watch::Watch::new(
                    &crate::thermal::default_root(),
                    options.thermal,
                )
            } else {
                crate::environment_watch::Watch::disabled()
            },
            all_succeeded: true,
            count: 0,
            warmup: None,
            initial_total_time: 0.0,
            cold_warmup_time: None,
            baseline: None,
            timed_out: false,
            workers_seen: std::collections::BTreeSet::new(),
            run_workers: vec![],
            pending_worker: None,
            custom_metrics: std::collections::BTreeMap::new(),
            collector_metrics: std::collections::BTreeMap::new(),
            region_sdk: None,
        }
    }

    fn run_intermediate_command(
        &self,
        command: &Command<'_>,
        iteration: executor::BenchmarkIteration,
        kind: &'static str,
        error_output: &'static str,
    ) -> Result<TimingResult> {
        let result = run_intermediate(
            self.executor,
            self.output_policy,
            self.options,
            command,
            iteration,
            kind,
            error_output,
        )?;
        self.note_leftovers(&result);
        Ok(result)
    }

    pub(crate) fn note_leftovers(&self, result: &TimingResult) {
        if result.leftover_processes {
            self.leftover_processes.set(true);
        }
    }

    pub fn run_setup(&self) -> Result<TimingResult> {
        let command = self.options.setup_command.as_ref().map(|values| {
            Command::new_parametrized(
                None,
                per_command(values, self.number),
                self.command.get_parameters().iter().cloned(),
            )
        });

        let error_output = "The setup command terminated with a non-zero exit code. \
                            Append ' || true' to the command if you are sure that this can be ignored.";

        Ok(command
            .map(|cmd| {
                self.run_intermediate_command(
                    &cmd,
                    executor::BenchmarkIteration::NonBenchmarkRun,
                    "setup",
                    error_output,
                )
            })
            .transpose()?
            .unwrap_or_default())
    }

    pub fn run_cleanup(&self) -> Result<TimingResult> {
        let command = self.options.cleanup_command.as_ref().map(|values| {
            Command::new_parametrized(
                None,
                per_command(values, self.number),
                self.command.get_parameters().iter().cloned(),
            )
        });

        let error_output = "The cleanup command terminated with a non-zero exit code. \
                            Append ' || true' to the command if you are sure that this can be ignored.";

        Ok(command
            .map(|cmd| {
                self.run_intermediate_command(
                    &cmd,
                    executor::BenchmarkIteration::NonBenchmarkRun,
                    "cleanup",
                    error_output,
                )
            })
            .transpose()?
            .unwrap_or_default())
    }

    pub fn run_preparation(&self, iteration: BenchmarkIteration) -> Result<Option<TimingResult>> {
        self.preparation_command
            .as_ref()
            .map(|cmd| {
                self.run_intermediate_command(cmd, iteration, "preparation", PREPARATION_ERROR)
            })
            .transpose()
    }

    pub fn run_conclusion(&self, iteration: BenchmarkIteration) -> Result<Option<TimingResult>> {
        self.conclusion_command
            .as_ref()
            .map(|cmd| {
                self.run_intermediate_command(cmd, iteration, "conclusion", CONCLUSION_ERROR)
            })
            .transpose()
    }

    /// Perform one warmup run and return its wall-clock time.
    /// `--cooldown`: wait before a run (outside every timed window)
    fn cool_down(&self) {
        if let Some(cooldown) = self.options.cooldown {
            crate::cooldown::before_run(cooldown, self.options.cooldown_timeout);
        }
    }

    pub fn run_warmup_iteration(&mut self, iteration: u64) -> Result<Second> {
        self.cool_down();
        // Prepare, command and conclude of the run share one run id
        let _run = crate::run_id::enter(self.concurrency());
        let _ = self.run_preparation(BenchmarkIteration::Warmup(iteration).hook())?;
        let (result, _) = self.executor.run_command_and_measure(
            self.command,
            BenchmarkIteration::Warmup(iteration),
            None,
            self.output_policy,
        )?;
        self.note_leftovers(&result);
        if result.timed_out {
            self.timed_out = true;
            return Ok(result.time_real);
        }
        let _ = self.run_conclusion(BenchmarkIteration::Warmup(iteration).hook())?;
        if iteration == 0 && self.options.first_run == FirstRunPolicy::Separate {
            self.cold_warmup_time = Some(result.time_real);
        }
        Ok(result.time_real)
    }

    /// `--warmup auto`: perform warmup runs until the last
    /// `AUTO_WARMUP_WINDOW` timings are stable (relative spread at most
    /// `AUTO_WARMUP_THRESHOLD`), at most `AUTO_WARMUP_MAX_RUNS` times.
    pub fn run_auto_warmup(&mut self, mut on_run: impl FnMut()) -> Result<WarmupSummary> {
        let mut times = Vec::new();
        for iteration in 0..AUTO_WARMUP_MAX_RUNS {
            if crate::util::interrupt::interrupted() {
                anyhow::bail!(crate::error::Interrupted);
            }
            times.push(self.run_warmup_iteration(iteration)?);
            on_run();
            if self.timed_out {
                return Ok(WarmupSummary {
                    runs: times.len() as u64,
                    auto: true,
                    stable: false,
                    spread: 0.0,
                });
            }
            if times.len() >= AUTO_WARMUP_WINDOW {
                let spread = relative_spread(&times[times.len() - AUTO_WARMUP_WINDOW..]);
                if spread <= AUTO_WARMUP_THRESHOLD {
                    return Ok(WarmupSummary {
                        runs: times.len() as u64,
                        auto: true,
                        stable: true,
                        spread,
                    });
                }
            }
        }
        let window = &times[times.len().saturating_sub(AUTO_WARMUP_WINDOW)..];
        Ok(WarmupSummary {
            runs: times.len() as u64,
            auto: true,
            stable: false,
            spread: relative_spread(window),
        })
    }

    fn has_warmup(&self) -> bool {
        self.options.warmup_auto || self.options.warmup_count > 0
    }

    /// Whether the first timing run is excluded from the statistics
    /// (`--first-run=separate|discard`). With warmup, `separate` reports the
    /// first warmup run instead, so no timing run is excluded.
    fn excludes_first_timing_run(&self) -> bool {
        match self.options.first_run {
            FirstRunPolicy::Include => false,
            FirstRunPolicy::Separate => !self.has_warmup(),
            FirstRunPolicy::Discard => true,
        }
    }

    /// `--subtract`: subtract the baseline's mean from a run (clamped to 0).
    fn subtract_baseline(&mut self, mut res: TimingResult) -> TimingResult {
        if let Some(baseline) = self.baseline.as_mut() {
            if res.time_real < baseline.mean {
                baseline.clamped_runs += 1;
            }
            res.time_real = (res.time_real - baseline.mean).max(0.0);
            res.time_user = (res.time_user - baseline.user).max(0.0);
            res.time_system = (res.time_system - baseline.system).max(0.0);
        }
        res
    }

    /// Stops the sampler and returns the energy of the child's lifetime. `window` is the
    /// wall time from `start()` to the end of the run, `time_real` the child's own time.
    /// The per-domain breakdown is scaled the same way and stored for the export.
    fn stop_energy(&mut self, time_real: f64, window: f64) -> Option<f64> {
        let sampler = self.energy_sampler.as_mut()?;
        let energy = sampler.stop();
        self.last_window_energy = energy;
        let domains = sampler.domain_energy().map(|d| {
            d.into_iter()
                .map(|(n, j)| (n, align_to_child(j, time_real, window)))
                .collect::<Vec<_>>()
        });
        if self.options.energy_domains || self.options.energy_gpu {
            self.pending_domains = domains;
        }
        if self.options.energy_gpu {
            self.pending_gpu_util = sampler.gpu_utilization();
        }
        energy.map(|e| align_to_child(e, time_real, window))
    }

    /// `--energy-attribution`: estimate the share of the window energy that belongs to the
    /// command. Call right after `stop_energy`, with the run's CPU time before `--subtract`.
    fn attribute(&mut self, res: &TimingResult) {
        let window_energy = self.last_window_energy.take();
        self.pending_attribution = self
            .attribution
            .as_mut()
            .and_then(|t| t.end(window_energy, res.time_user + res.time_system));
    }

    fn begin_attribution(&mut self) {
        if let Some(tracker) = self.attribution.as_mut() {
            tracker.begin();
        }
    }

    /// `--subtract`: subtract the baseline's mean energy from a run (clamped to 0).
    fn subtract_baseline_energy(&self, energy: Option<f64>) -> Option<f64> {
        match (energy, self.baseline.as_ref().and_then(|b| b.energy_joules)) {
            (Some(e), Some(base_e)) => Some((e - base_e).max(0.0)),
            (e, _) => e,
        }
    }

    /// Mean net energy over the runs that have a sample, if idle power is known.
    fn net_energy_mean(&self) -> Option<f64> {
        let idle = self.idle_watts?;
        let nets: Vec<f64> = self
            .energy_measurements
            .iter()
            .zip(&self.times_real)
            .filter_map(|(e, &t)| e.map(|e| net_energy(e, idle, t)))
            .collect();
        (!nets.is_empty()).then(|| mean(&nets))
    }

    /// (runs whose net energy was clamped to 0, runs with a net energy), if idle power is known.
    fn net_energy_clamped(&self) -> Option<(usize, usize)> {
        let idle = self.idle_watts?;
        let pairs = self
            .energy_measurements
            .iter()
            .zip(&self.times_real)
            .filter_map(|(e, &t)| e.map(|e| (e, t)));
        let (mut clamped, mut total) = (0, 0);
        for (e, t) in pairs {
            total += 1;
            if e - idle * t < 0.0 {
                clamped += 1;
            }
        }
        Some((clamped, total))
    }

    /// Real times of the runs that succeeded. In persistent mode with `-i`, a failed
    /// iteration is recorded as 0 s and must not enter the warm-up analysis.
    fn successful_times_real(&self) -> Vec<Second> {
        self.times_real
            .iter()
            .zip(&self.exit_codes)
            .filter(|(_, code)| **code == Some(0))
            .map(|(&t, _)| t)
            .collect()
    }

    /// The run times that count for `--target-precision`: without a first run
    /// that `--first-run` excludes.
    fn measured_times(&self) -> &[Second] {
        if self.excludes_first_timing_run() && self.times_real.len() > 1 {
            &self.times_real[1..]
        } else {
            &self.times_real
        }
    }

    /// `--target-precision`: whether another run is needed. The runs stop
    /// once the 95% CI of the mean is narrow enough, but never before
    /// `--min-runs` (at least 2) or in the middle of a cycle of
    /// `--aggregate-parameter-runs`, and never after `--max-runs` or when
    /// `budget` seconds have passed since `started`.
    pub fn needs_more_runs(&self, started: std::time::Instant, budget: Second) -> bool {
        if let Some(duration) = self.options.duration {
            // `--duration`: the budget is the summed run time, not the wall
            // clock, so that it is reproducible with `--debug-mode`.
            let runs = self.times_real.len() as u64;
            if self.options.run_bounds.max.is_some_and(|max| runs >= max) {
                return false;
            }
            let whole_cycles = runs.is_multiple_of(self.command.runs_multiple());
            return runs < self.options.run_bounds.min
                || !whole_cycles
                || self.times_real.iter().sum::<Second>() < duration - 1e-9; // float sum slack
        }
        let precision_target = self.options.target_precision;
        if precision_target.is_none() && !self.options.target_effect_stops {
            return false;
        }
        let runs = self.measured_times().len() as u64;
        if self.options.run_bounds.max.is_some_and(|max| runs >= max) {
            return false;
        }
        let whole_cycles = runs.is_multiple_of(self.command.runs_multiple());
        if runs < self.options.run_bounds.min.max(2) || !whole_cycles {
            return true;
        }
        if started.elapsed().as_secs_f64() >= budget {
            return false;
        }
        if let Some(target) = precision_target {
            if self.options.target_precision_metrics.is_empty() {
                if self
                    .precision_half_width(self.measured_times())
                    .is_none_or(|width| width > target)
                {
                    return true;
                }
            } else if self.options.target_precision_metrics.iter().any(|&metric| {
                // a metric without samples (no energy sensor) or without a positive
                // mean (nothing to be relative to) cannot be waited for
                self.metric_precision(metric)
                    .is_some_and(|(n, width)| width.map_or(n < 2, |w| w > target))
            }) {
                return true;
            }
        }
        self.options.target_effect_stops && !self.effect_runs_enough()
    }

    /// `--target-effect`: whether the runs made so far are enough to detect the
    /// effect with `--power`, for the standard deviation seen so far.
    fn effect_runs_enough(&self) -> bool {
        let Some(effect) = self.options.target_effect else {
            return true;
        };
        let times = self.measured_times();
        let Some((mean, sd)) = mean_and_sd(times) else {
            return false;
        };
        if mean <= 0.0 {
            return false;
        }
        if sd == 0.0 {
            return true;
        }
        crate::stats::power::enough_runs(
            effect * mean / sd,
            times.len() as f64,
            crate::stats::settings::current().significance_level,
            self.options.power_level(),
        )
    }

    /// `--power` / `--target-effect`: the power analysis of the runs made.
    fn power_analysis(&self) -> Option<benchmark_result::PowerAnalysis> {
        if !self.options.reports_power() {
            return None;
        }
        let times = self.measured_times();
        let alpha = crate::stats::settings::current().significance_level;
        let power = self.options.power_level();
        let (mean, sd) = mean_and_sd(times).unwrap_or((f64::NAN, f64::NAN));
        let usable = mean > 0.0 && sd.is_finite();
        let minimum_detectable_effect = if usable && sd == 0.0 {
            Some(0.0)
        } else if usable {
            crate::stats::power::minimum_detectable_d(times.len() as f64, alpha, power)
                .map(|d| d * sd / mean)
        } else {
            None
        };
        let runs_needed = self.options.target_effect.and_then(|effect| {
            if !usable {
                None
            } else if sd == 0.0 {
                Some(2)
            } else {
                crate::stats::power::runs_needed(effect * mean / sd, alpha, power)
            }
        });
        Some(benchmark_result::PowerAnalysis {
            significance_level: alpha,
            power,
            runs: times.len(),
            minimum_detectable_effect,
            target_effect: self.options.target_effect,
            runs_needed,
            met: runs_needed.map(|needed| times.len() as u64 >= needed),
            stopping_rule: self.options.target_effect_stops,
        })
    }

    /// `--target-precision-metrics`: the values of `metric` that count (without
    /// an excluded first run) and the half-width of the interval of their mean,
    /// relative to the mean. `None` if the metric has no sample at all.
    fn metric_precision(&self, metric: PrecisionMetric) -> Option<(usize, Option<f64>)> {
        let skip = self.times_real.len() - self.measured_times().len();
        let values: Vec<f64> = match metric {
            PrecisionMetric::Wall => {
                return Some((
                    self.measured_times().len(),
                    self.precision_half_width(self.measured_times()),
                ))
            }
            PrecisionMetric::Memory => self
                .memory_usage_byte
                .iter()
                .skip(skip)
                .map(|&b| b as f64)
                .collect(),
            PrecisionMetric::Energy => self
                .energy_measurements
                .iter()
                .skip(skip)
                .flatten()
                .copied()
                .collect(),
        };
        if values.is_empty() {
            return None;
        }
        let width = match self.options.target_precision_method {
            crate::stats::sequential::StoppingRule::FixedCi => {
                crate::stats::precision::relative_ci_half_width_with_baseline(&values, None, 0)
            }
            crate::stats::sequential::StoppingRule::ConfidenceSequence => {
                crate::stats::sequential::relative_half_width(
                    &values,
                    crate::stats::settings::current().confidence_level,
                )
            }
        };
        Some((values.len(), width))
    }

    /// `--target-precision-metrics`: the precision reached by each listed metric
    fn precision_metrics(&self) -> Option<Vec<benchmark_result::MetricPrecision>> {
        let target = self.options.target_precision?;
        if self.options.target_precision_metrics.is_empty() {
            return None;
        }
        Some(
            self.options
                .target_precision_metrics
                .iter()
                .map(|&metric| {
                    let (runs, reached) = match metric {
                        PrecisionMetric::Wall => (
                            self.times_real.len(),
                            self.precision_half_width(&self.times_real),
                        ),
                        _ => self.metric_precision(metric).unwrap_or((0, None)),
                    };
                    benchmark_result::MetricPrecision {
                        metric,
                        target,
                        reached,
                        runs,
                        met: reached.is_some_and(|r| r <= target),
                    }
                })
                .collect(),
        )
    }

    /// Relative half-width of the interval that `--target-precision-method` stops on:
    /// the fixed Student-t interval of the mean (with the uncertainty of a subtracted
    /// baseline), or the confidence sequence of the mean.
    fn precision_half_width(&self, times: &[Second]) -> Option<f64> {
        use crate::stats::sequential::StoppingRule;
        match self.options.target_precision_method {
            StoppingRule::FixedCi => {
                let (base_sd, base_runs) = self
                    .baseline
                    .as_ref()
                    .map(|b| (b.stddev, b.runs))
                    .unwrap_or((None, 0));
                crate::stats::precision::relative_ci_half_width_with_baseline(
                    times, base_sd, base_runs,
                )
            }
            StoppingRule::ConfidenceSequence => crate::stats::sequential::relative_half_width(
                times,
                crate::stats::settings::current().confidence_level,
            ),
        }
    }

    /// `--aggregate-parameter-runs`: round the run count up to whole cycles
    /// through the parameter values, so that every value is used equally often.
    pub fn whole_cycles(&self, runs: u64) -> u64 {
        runs.div_ceil(self.command.runs_multiple()) * self.command.runs_multiple()
    }

    /// Number of runs to perform in addition to the requested ones, so that
    /// the requested number is still measured when the first one is excluded.
    pub fn extra_runs(&self) -> u64 {
        u64::from(self.excludes_first_timing_run())
    }

    /// `--first-run`: remove the first timing run from the per-run vectors and
    /// return it (or, with warmup, the first warmup run) for `separate`.
    /// A benchmark with a single run keeps it (e.g. after a Ctrl-C).
    fn take_first_run(&mut self) -> Option<FirstRun> {
        if self.excludes_first_timing_run() && self.times_real.len() > 1 {
            let run = FirstRun {
                time: self.times_real[0],
                user: Some(self.times_user[0]),
                system: Some(self.times_system[0]),
                memory_usage_byte: Some(self.memory_usage_byte[0]),
                energy_joules: self.energy_measurements.first().copied().flatten(),
                exit_code: self.exit_codes[0],
                warmup: false,
            };
            let keep: Vec<usize> = (1..self.times_real.len()).collect();
            self.retain_runs(&keep);
            (self.options.first_run == FirstRunPolicy::Separate).then_some(run)
        } else {
            self.cold_warmup_time.map(|time| FirstRun {
                time,
                warmup: true,
                ..Default::default()
            })
        }
    }

    pub fn run_initial_measurement(&mut self) -> Result<()> {
        self.cool_down();
        let run = crate::run_id::enter(self.concurrency());
        let preparation_result = self.run_preparation(BenchmarkIteration::Benchmark(0).hook())?;
        let preparation_overhead =
            preparation_result.map_or(0.0, |res| res.time_total + self.executor.time_overhead());

        self.begin_attribution();
        if let Some(sampler) = self.energy_sampler.as_mut() {
            sampler.start();
        }
        let watch_before = self.watch.begin();
        let window_start = std::time::Instant::now();
        let (mut res, status) = self.executor.run_command_and_measure(
            self.command,
            BenchmarkIteration::Benchmark(0),
            None,
            self.output_policy,
        )?;
        let window = window_start.elapsed().as_secs_f64();
        self.watch.end(watch_before);
        let energy_initial = self.stop_energy(res.time_real, window);
        self.attribute(&res);
        let success = status.success();
        self.note_leftovers(&res);

        if res.timed_out {
            self.timed_out = true;
            self.count = 1;
            return Ok(());
        }

        let conclusion_result = self.run_conclusion(BenchmarkIteration::Benchmark(0).hook())?;
        let conclusion_overhead =
            conclusion_result.map_or(0.0, |res| res.time_total + self.executor.time_overhead());

        let total_time = res.time_total
            + self.executor.time_overhead()
            + preparation_overhead
            + conclusion_overhead;
        self.initial_total_time = total_time;

        let runs_in_min_time = (self
            .options
            .duration
            .unwrap_or(self.options.min_benchmarking_time)
            / total_time) as u64;

        let count = {
            let min = cmp::max(runs_in_min_time, self.options.run_bounds.min);

            let count = self
                .options
                .run_bounds
                .max
                .as_ref()
                .map(|max| cmp::min(min, *max))
                .unwrap_or(min);

            cmp::max(count, 1)
        };

        self.count = self.whole_cycles(count) + self.extra_runs();

        // The run count above is estimated from the gross time
        let validity = self.validate_run(0, res.stdout.take(), success)?;
        let res = self.subtract_baseline(res);
        self.validity.push(validity);
        self.times_real.push(res.time_real);
        self.times_user.push(res.time_user);
        self.times_system.push(res.time_system);
        self.memory_usage_byte.push(res.memory_usage_byte);
        self.energy_measurements
            .push(self.subtract_baseline_energy(energy_initial));
        self.domain_measurements.push(self.pending_domains.take());
        self.attribution_runs.push(self.pending_attribution.take());
        self.gpu_util_measurements
            .push(self.pending_gpu_util.take());
        self.exit_codes.push(extract_exit_code(status));
        self.push_instances(&res, run.ids());
        self.resource_counters.push(res.counters);
        self.hw_counters.push(res.hw_counters);
        self.membw_runs.push(res.membw);
        self.per_run_values.push(
            self.command
                .per_run_values(&BenchmarkIteration::Benchmark(0)),
        );
        self.push_custom_metrics(&res.custom_metrics);
        self.push_collector_metrics(&res.collector_metrics);
        if res.region_sdk.is_some() {
            self.region_sdk.clone_from(&res.region_sdk);
        }
        self.all_succeeded = self.all_succeeded && success;

        Ok(())
    }

    pub fn run_timed_iteration(&mut self, iteration: u64) -> Result<()> {
        self.cool_down();
        let run = crate::run_id::enter(self.concurrency());
        self.run_preparation(BenchmarkIteration::Benchmark(iteration).hook())?;

        self.begin_attribution();
        if let Some(sampler) = self.energy_sampler.as_mut() {
            sampler.start();
        }
        let watch_before = self.watch.begin();
        let window_start = std::time::Instant::now();
        let (res, status) = self.executor.run_command_and_measure(
            self.command,
            BenchmarkIteration::Benchmark(iteration),
            None,
            self.output_policy,
        )?;
        let window = window_start.elapsed().as_secs_f64();
        self.watch.end(watch_before);
        let energy = self.stop_energy(res.time_real, window);
        self.attribute(&res);
        self.note_leftovers(&res);

        if res.timed_out {
            self.timed_out = true;
            return Ok(());
        }

        self.record_run(res, status, energy, iteration, run.ids())?;

        self.run_conclusion(BenchmarkIteration::Benchmark(iteration).hook())?;

        Ok(())
    }

    /// Store one measured (not timed out) benchmark run.
    fn record_run(
        &mut self,
        mut res: TimingResult,
        status: std::process::ExitStatus,
        energy: Option<f64>,
        iteration: u64,
        ids: crate::run_id::RunIds,
    ) -> Result<()> {
        let success = status.success();
        let validity = self.validate_run(iteration, res.stdout.take(), success)?;
        let res = self.subtract_baseline(res);
        self.validity.push(validity);

        self.times_real.push(res.time_real);
        self.times_user.push(res.time_user);
        self.times_system.push(res.time_system);
        self.memory_usage_byte.push(res.memory_usage_byte);
        self.energy_measurements
            .push(self.subtract_baseline_energy(energy));
        self.domain_measurements.push(self.pending_domains.take());
        self.attribution_runs.push(self.pending_attribution.take());
        self.gpu_util_measurements
            .push(self.pending_gpu_util.take());
        self.exit_codes.push(extract_exit_code(status));
        self.push_instances(&res, ids);
        self.resource_counters.push(res.counters);
        self.hw_counters.push(res.hw_counters);
        self.membw_runs.push(res.membw);
        self.per_run_values.push(
            self.command
                .per_run_values(&BenchmarkIteration::Benchmark(iteration)),
        );
        self.push_custom_metrics(&res.custom_metrics);
        self.push_collector_metrics(&res.collector_metrics);
        if res.region_sdk.is_some() {
            self.region_sdk.clone_from(&res.region_sdk);
        }
        self.all_succeeded = self.all_succeeded && success;
        Ok(())
    }

    /// `--expect-output-sha256` / `--validate`: check the stdout of run `run`.
    /// Runs outside the timed window. `None` when the run is not checked (no
    /// validation, a failed command, or a run skipped by `--validate-first-only`).
    fn validate_run(
        &mut self,
        run: u64,
        stdout: Option<Vec<u8>>,
        success: bool,
    ) -> Result<Option<bool>> {
        let (Some(config), Some(stdout), true) =
            (self.options.validation.as_ref(), stdout, success)
        else {
            return Ok(None);
        };
        let outcome = config.check(run, &stdout).with_context(|| {
            format!(
                "Output validation of benchmark iteration {run} of '{}' could not run",
                self.command.get_command_line()
            )
        })?;
        self.validated_runs += 1;
        self.first_output_sha256
            .get_or_insert_with(|| outcome.sha256.clone());
        if outcome.is_valid() {
            return Ok(Some(true));
        }
        self.invalid_runs += 1;
        if config.on_invalid == crate::validation::OnInvalid::Fail {
            bail!(
                "Output validation failed in benchmark iteration {run} of '{}': {}. Use \
                 '--on-invalid omit' to drop such runs from the statistics or '--on-invalid \
                 keep' to keep them flagged.",
                self.command.get_command_line(),
                outcome.failures.join("; ")
            );
        }
        Ok(Some(false))
    }

    /// The sample hierarchy of this benchmark and the variance at its levels
    /// (#368): `--jobs` workers hold runs, a `--concurrency` run holds
    /// instances, a `--region` run holds repetitions. `None` for a plain
    /// sequence of runs.
    pub fn hierarchy_report(
        &self,
        regions: &[benchmark_result::RegionResult],
    ) -> Option<crate::stats::hierarchical::HierarchyReport> {
        use crate::stats::hierarchical::{group_by_key, HierarchyReport};
        let concurrency = self.concurrency();
        let jobs = self.options.jobs > 1 && self.run_workers.len() == self.times_real.len();
        let repetitions: std::collections::BTreeMap<_, _> = regions
            .iter()
            .filter(|r| r.count_per_run.iter().flatten().any(|&c| c > 1))
            .map(|r| (r.name.clone(), r.count_per_run.clone()))
            .collect();
        if concurrency <= 1 && !jobs && repetitions.is_empty() {
            return None;
        }
        let mut levels = Vec::new();
        if jobs {
            levels.push("worker".to_string());
        }
        levels.push("run".to_string());
        if concurrency > 1 {
            levels.push("instance".to_string());
        }
        if !repetitions.is_empty() {
            levels.push("repetition".to_string());
        }
        let mut report = HierarchyReport {
            levels,
            workers: jobs.then(|| self.run_workers.clone()),
            repetitions,
            ..Default::default()
        };
        let settings = crate::stats::settings::current();
        let analysis = |level: &str, groups: &[Vec<f64>], report: &mut HierarchyReport| {
            report.analyze(
                level,
                groups,
                settings.ci_method,
                settings.confidence_level,
                settings.bootstrap_resamples,
                settings.seed,
            );
        };
        if concurrency > 1 && self.instance_times.len() == self.times_real.len() {
            analysis("run", &self.instance_times, &mut report);
        } else if jobs {
            let groups = group_by_key(&self.times_real, &self.run_workers);
            analysis("worker", &groups, &mut report);
        }
        Some(report)
    }

    /// Instances per run of this benchmark (`--concurrency`, possibly `{param}`)
    fn concurrency(&self) -> usize {
        self.command.concurrency_or(self.options.concurrency)
    }

    /// `--concurrency`: remember the instances of the run just measured.
    fn push_instances(&mut self, res: &TimingResult, ids: crate::run_id::RunIds) {
        self.run_ids.push(ids.first);
        self.run_workers.push(self.pending_worker.take());
        if self.concurrency() > 1 {
            self.instance_run_ids.push(ids.all());
            self.instance_times
                .push(res.instances.iter().map(|i| i.time_real).collect());
            self.instance_exit_codes
                .push(res.instances.iter().map(|i| i.exit_code).collect());
        }
    }

    /// Resource counters of all runs, if every run has them.
    fn all_resource_counters(&self) -> Option<Vec<timing_result::ResourceCounters>> {
        if self.resource_counters.is_empty() {
            return None;
        }
        self.resource_counters.iter().copied().collect()
    }

    /// "ctx-sw 3 vol / 12 invol · faults 1.2k minor / 0 major · I/O 0 in / 0 out blocks".
    /// Counters the platform cannot report are shown as "n/a".
    fn resource_summary(&self) -> Option<String> {
        let counters = self.all_resource_counters()?;
        let mean_of = |f: fn(&timing_result::ResourceCounters) -> Option<u64>| {
            let values: Option<Vec<f64>> =
                counters.iter().map(|c| f(c).map(|v| v as f64)).collect();
            values.map_or_else(|| "n/a".to_string(), |v| format_count(mean(&v)))
        };
        Some(format!(
            "ctx-sw {} vol / {} invol · faults {} minor / {} major · I/O {} in / {} out blocks",
            mean_of(|c| c.voluntary_ctx_switches),
            mean_of(|c| c.involuntary_ctx_switches),
            mean_of(|c| c.minor_faults),
            mean_of(|c| c.major_faults),
            mean_of(|c| c.block_input_ops),
            mean_of(|c| c.block_output_ops),
        ))
    }

    /// Record one entry per configured `--output-metric` for this run: the
    /// extracted value, or `None` (JSON `null`) if an ignored failure left it
    /// out, so that every list stays aligned with `times`.
    fn push_custom_metrics(&mut self, extracted: &std::collections::BTreeMap<String, f64>) {
        for metric in &self.options.output_metrics {
            self.custom_metrics
                .entry(metric.name.clone())
                .or_default()
                .push(extracted.get(&metric.name).copied());
        }
        // `--region`: the time and the pair count of every requested region
        for name in &self.options.regions {
            for key in [
                crate::region::time_key(name),
                crate::region::count_key(name),
            ] {
                let value = extracted.get(&key).copied();
                self.custom_metrics.entry(key).or_default().push(value);
            }
            // `--region-scope`: CPU time, energy and counters inside the region
            for metric in self.scoped_metric_names() {
                let key = crate::region_scope::key(name, &metric);
                let value = extracted.get(&key).copied();
                self.custom_metrics.entry(key).or_default().push(value);
            }
        }
        self.push_derived_metrics();
    }

    /// Records the collector metrics of the run that was just recorded. A series is aligned
    /// with `times` (gaps are `null`); the Valgrind run happens once, so its series has one
    /// entry.
    fn push_collector_metrics(&mut self, extracted: &std::collections::BTreeMap<String, f64>) {
        let runs = self.times_real.len();
        for (key, value) in extracted {
            let series = self.collector_metrics.entry(key.clone()).or_default();
            if crate::valgrind::is_key(key) {
                series.push(Some(*value));
            } else {
                series.resize(runs - 1, None);
                series.push(Some(*value));
            }
        }
        // A plugin that had no value this run leaves a gap
        for key in crate::collector::plugin_keys() {
            if let Some(series) = self.collector_metrics.get_mut(&key) {
                series.resize(runs, None);
            }
        }
    }

    /// Efficiency metrics (#373) of the run that was just recorded
    fn push_derived_metrics(&mut self) {
        let Some(&time) = self.times_real.last() else {
            return;
        };
        let counter = |metric: crate::metric::Metric| -> Option<f64> {
            let i = self.counter_index(metric)?;
            let reading = self.hw_counters.last()?.as_ref()?;
            reading.get(i).copied().flatten().map(|c| c.value as f64)
        };
        let run = crate::efficiency::RunInputs {
            time,
            energy: self.energy_measurements.last().copied().flatten(),
            instructions: counter(crate::metric::Metric::Instructions),
            cycles: counter(crate::metric::Metric::Cycles),
        };
        crate::efficiency::declare_all(self.options.work.as_ref());
        let runs = self.times_real.len();
        for (name, value) in crate::efficiency::derive_run(&run, self.options.work.as_ref()) {
            let series = self.custom_metrics.entry(name.to_string()).or_default();
            // a run lacking inputs of an earlier one keeps the series aligned with `times`
            series.resize(runs - 1, None);
            series.push(value);
        }
    }

    /// Names of the region-scoped metrics collected under `--region-scope`.
    fn scoped_metric_names(&self) -> Vec<String> {
        if !self.options.region_scope {
            return Vec::new();
        }
        crate::region_scope::metric_names(
            self.options.measure_energy,
            self.options.counters.as_ref(),
        )
    }

    /// Keep only the runs at `keep` (ascending indices) in every per-run vector.
    fn retain_runs(&mut self, keep: &[usize]) {
        fn select<T: Copy>(values: &[T], keep: &[usize]) -> Vec<T> {
            keep.iter().map(|&index| values[index]).collect()
        }
        let run_count = self.times_real.len();
        self.times_real = select(&self.times_real, keep);
        self.times_user = select(&self.times_user, keep);
        self.times_system = select(&self.times_system, keep);
        self.memory_usage_byte = select(&self.memory_usage_byte, keep);
        if self.energy_measurements.len() == run_count {
            self.energy_measurements = select(&self.energy_measurements, keep);
        }
        if self.attribution_runs.len() == run_count {
            self.attribution_runs = select(&self.attribution_runs, keep);
        }
        if self.gpu_util_measurements.len() == run_count {
            self.gpu_util_measurements = keep
                .iter()
                .map(|&index| self.gpu_util_measurements[index].clone())
                .collect();
        }
        if self.domain_measurements.len() == run_count {
            self.domain_measurements = keep
                .iter()
                .map(|&index| self.domain_measurements[index].clone())
                .collect();
        }
        self.exit_codes = select(&self.exit_codes, keep);
        if self.run_ids.len() == run_count {
            self.run_ids = select(&self.run_ids, keep);
        }
        if self.run_workers.len() == run_count {
            self.run_workers = select(&self.run_workers, keep);
        }
        if self.instance_run_ids.len() == run_count {
            self.instance_run_ids = keep
                .iter()
                .map(|&index| self.instance_run_ids[index].clone())
                .collect();
        }
        if self.validity.len() == run_count {
            self.validity = select(&self.validity, keep);
        }
        if self.instance_times.len() == run_count {
            self.instance_times = keep
                .iter()
                .map(|&index| self.instance_times[index].clone())
                .collect();
            self.instance_exit_codes = keep
                .iter()
                .map(|&index| self.instance_exit_codes[index].clone())
                .collect();
        }
        self.resource_counters = select(&self.resource_counters, keep);
        if self.hw_counters.len() == run_count {
            self.hw_counters = keep
                .iter()
                .map(|&index| self.hw_counters[index].clone())
                .collect();
        }
        if self.membw_runs.len() == run_count {
            self.membw_runs = keep
                .iter()
                .map(|&index| self.membw_runs[index].clone())
                .collect();
        }
        if self.per_run_values.len() == run_count {
            self.per_run_values = keep
                .iter()
                .map(|&index| self.per_run_values[index].clone())
                .collect();
        }
        for values in self.custom_metrics.values_mut() {
            if values.len() == run_count {
                *values = select(values, keep);
            }
        }
    }

    /// Position of the counter behind `--metric instructions|cycles` in each reading.
    fn counter_index(&self, metric: crate::metric::Metric) -> Option<usize> {
        let kind = metric.counter_kind()?;
        let counters = self.options.counters.as_ref()?;
        counters
            .active
            .iter()
            .position(|spec| spec.kind == kind && spec.scope == counters.scope)
    }

    fn metric_samples(&self) -> Vec<f64> {
        match self.options.metric {
            crate::metric::Metric::Wall => self.times_real.clone(),
            crate::metric::Metric::User => self.times_user.clone(),
            crate::metric::Metric::System => self.times_system.clone(),
            crate::metric::Metric::Cpu => self
                .times_user
                .iter()
                .zip(&self.times_system)
                .map(|(&u, &s)| u + s)
                .collect(),
            // `finish()` guarantees a reading for every run under `--metric energy`
            crate::metric::Metric::Energy => {
                self.energy_measurements.iter().filter_map(|&e| e).collect()
            }
            crate::metric::Metric::Memory => {
                self.memory_usage_byte.iter().map(|&b| b as f64).collect()
            }
            crate::metric::Metric::Instructions | crate::metric::Metric::Cycles => {
                let index = self.counter_index(self.options.metric);
                self.hw_counters
                    .iter()
                    .filter_map(|run| {
                        let i = index?;
                        run.as_ref()?
                            .get(i)
                            .copied()
                            .flatten()
                            .map(|c| c.value as f64)
                    })
                    .collect()
            }
            // `finish()` guarantees a value for every run under `--metric custom:<name>`
            crate::metric::Metric::Custom(name) => self
                .custom_metrics
                .get(name)
                .map(|values| values.iter().flatten().copied().collect())
                .unwrap_or_default(),
        }
    }

    /// Compute the result and print the summary and warnings to the terminal.
    pub fn finish(self, print_header: bool) -> Result<BenchmarkResult> {
        self.finalize(Some(print_header)).map(|(result, _)| result)
    }

    /// Compute the result without any terminal output (library use). The
    /// rendered warnings are returned next to the result instead of being
    /// printed.
    pub fn finish_quiet(self) -> Result<(BenchmarkResult, Vec<String>)> {
        self.finalize(None)
    }

    /// The statistics of [`finish`](Self::finish) and
    /// [`finish_quiet`](Self::finish_quiet). `report` is `None` for no output,
    /// otherwise whether to print the "Benchmark N: ..." header.
    fn finalize(mut self, report: Option<bool>) -> Result<(BenchmarkResult, Vec<String>)> {
        if self.options.metric == crate::metric::Metric::Energy {
            let missing = self
                .energy_measurements
                .iter()
                .filter(|e| e.is_none())
                .count();
            if missing > 0 || self.energy_measurements.is_empty() {
                bail!(
                    "'--metric energy' requires an energy reading for every run, but {missing} of {} \
                     runs have none. Check that RAPL (`energy_uj`) is readable.",
                    self.energy_measurements.len()
                );
            }
        }
        if let Some(kind) = self.options.metric.counter_kind() {
            let metric = self.options.metric;
            let have = self.metric_samples().len();
            let total = self.hw_counters.len();
            if self.counter_index(metric).is_none() || have == 0 || have != total {
                bail!(
                    "'--metric {metric}' requires a '{}' reading for every run, but {have} of {total} \
                     runs have one. Hardware counters need Linux with a readable PMU \
                     (`kernel.perf_event_paranoid <= 1` or CAP_PERFMON); see '--counters'.",
                    kind.name()
                );
            }
        }
        for name in &self.options.regions {
            let key = crate::region::time_key(name);
            let values = self.custom_metrics.get(&key).map(Vec::as_slice);
            let reported = values.is_some_and(|v| v.iter().any(Option::is_some));
            if !reported {
                bail!(
                    "The program never reported the region '{name}' under '--region'. Check the \
                     name in '--region={name}' against the name passed to the SDK's start()/stop()."
                );
            }
            if self.options.metric.region_name() == Some(name.as_str()) {
                let values = values.unwrap_or_default();
                let missing = values.iter().filter(|v| v.is_none()).count();
                if missing > 0 {
                    bail!(
                        "'--metric region:{name}' requires the region in every run, but {missing} \
                         of {} runs did not report it (runs ignored with '-i' contribute nothing).",
                        values.len()
                    );
                }
            }
        }
        if let Some(name) = self.options.metric.custom_name() {
            let values = self.custom_metrics.get(name).map(Vec::as_slice);
            let values = values.unwrap_or_default();
            let missing = values.iter().filter(|v| v.is_none()).count();
            if (values.is_empty() || missing == values.len()) && crate::efficiency::is_derived(name)
            {
                bail!(
                    "'--metric custom:{name}' could not be computed: {}",
                    crate::efficiency::requirement(name)
                );
            }
            if values.is_empty() || missing == values.len() {
                bail!(
                    "'--metric custom:{name}' requires a value for every run, but no run produced \
                     '{name}'. Check the regex of '--output-metric {name}=...'."
                );
            }
            if missing > 0 {
                bail!(
                    "'--metric custom:{name}' requires a value for every run, but {missing} of {} \
                     runs have none for '{name}' (runs ignored with '-i' contribute null). \
                     Fix the regex or drop '-i'.",
                    values.len()
                );
            }
        }
        let timeout_sec = self.options.timeout.map(|t| t.as_secs_f64()).unwrap_or(0.0);
        let first_run_excluded = self.excludes_first_timing_run() && self.times_real.len() > 1;
        let first_run = self.take_first_run();
        let original_run_count = self.times_real.len();
        let mut omitted_failed_runs = Vec::new();
        // `--on-invalid omit`: runs that failed output validation
        let mut omitted_invalid_runs: Vec<usize> = Vec::new();
        let omit_invalid = self
            .options
            .validation
            .as_ref()
            .is_some_and(|v| v.on_invalid == crate::validation::OnInvalid::Omit);

        if (self.options.omit_failed_runs || omit_invalid) && !self.timed_out {
            let mut keep_indices = Vec::new();
            for (index, &exit_code) in self.exit_codes.iter().enumerate() {
                let failed = self.options.omit_failed_runs && exit_code != Some(0);
                let invalid = omit_invalid && self.validity.get(index) == Some(&Some(false));
                if failed {
                    omitted_failed_runs.push(OmittedRun { index, exit_code });
                } else if invalid {
                    omitted_invalid_runs.push(index);
                } else {
                    keep_indices.push(index);
                }
            }

            if keep_indices.is_empty() {
                if omitted_invalid_runs.is_empty() {
                    bail!(
                        "All benchmark runs failed. No successful runs to compute statistics from."
                    );
                }
                bail!(
                    "All benchmark runs failed output validation. No valid runs to compute \
                     statistics from."
                );
            }

            if !omitted_failed_runs.is_empty() || !omitted_invalid_runs.is_empty() {
                self.retain_runs(&keep_indices);
            }
        }

        // Original run numbers of the runs that are still present.
        let run_numbers: Vec<usize> = (0..original_run_count)
            .filter(|index| {
                !omitted_failed_runs.iter().any(|o| o.index == *index)
                    && !omitted_invalid_runs.contains(index)
            })
            .collect();

        let mut discarded_outliers = Vec::new();
        let mut too_many_outliers = false;
        if !self.timed_out {
            if let Some(threshold) = self.options.discard_outliers {
                let primary_samples = self.metric_samples();
                match outlier_indices(&primary_samples, threshold, MAX_DISCARD_FRACTION) {
                    Some(drop) if !drop.is_empty() => {
                        let keep: Vec<usize> = (0..self.times_real.len())
                            .filter(|index| !drop.contains(index))
                            .collect();
                        discarded_outliers = drop.iter().map(|&index| run_numbers[index]).collect();
                        self.retain_runs(&keep);
                    }
                    Some(_) => {}
                    None => too_many_outliers = true,
                }
            }
        }

        let num_omitted_failed_runs = omitted_failed_runs.len();
        let num_omitted_invalid_runs = omitted_invalid_runs.len();
        let validation_summary =
            self.options
                .validation
                .as_ref()
                .map(|config| crate::validation::ValidationSummary {
                    mode: config.mode().to_string(),
                    on_invalid: config.on_invalid,
                    first_only: config.first_only,
                    runs_checked: self.validated_runs,
                    runs_invalid: self.invalid_runs,
                    runs_omitted: num_omitted_invalid_runs as u64,
                    omitted_runs: omitted_invalid_runs.clone(),
                    output_sha256: self.first_output_sha256.clone(),
                });

        // Hardware counters of the runs that are kept (aligned with the times)
        let hw_export = self.options.counters.as_ref().and_then(|config| {
            let cpus = self.options.affinity.as_deref();
            crate::perf_counters::export(
                config,
                &self.hw_counters,
                &crate::perf_counters::RunContext {
                    real_seconds: &self.times_real,
                    user_seconds: &self.times_user,
                    system_seconds: &self.times_system,
                    single_cpu: cpus.is_some_and(|c| c.len() == 1),
                    // deterministic output in --debug-mode
                    max_frequency_hz: if config.mock {
                        None
                    } else {
                        crate::frequency::max_frequency_hz(cpus)
                    },
                },
            )
        });

        // Topdown readings follow the counters in each run's reading
        let topdown_export = self
            .options
            .topdown
            .as_ref()
            .and_then(|config| config.plan.as_ref())
            .and_then(|plan| {
                let skip = self
                    .options
                    .counters
                    .as_ref()
                    .map_or(0, |c| c.event_count());
                let runs: Vec<_> = self
                    .hw_counters
                    .iter()
                    .map(|r| {
                        r.as_ref()
                            .map(|r| crate::topdown::split_reading(r, skip).1.to_vec())
                    })
                    .collect();
                let mean_time = crate::stats::basic::mean(&self.times_real);
                crate::topdown::export(plan, &runs, mean_time)
            });
        let simd_export = self.options.counters.as_ref().and_then(|config| {
            let simd = config.simd.as_ref()?;
            crate::simd::export(simd, config.active.len(), &self.hw_counters)
        });

        let membw_export = if self.options.membw && self.membw_runs.len() == self.times_real.len() {
            crate::membw::export(&self.membw_runs, &self.times_real)
        } else {
            None
        };

        let t_num = self.times_real.len();
        let (t_mean, t_stddev, t_median, t_min, t_max, user_mean, system_mean) =
            if self.timed_out && self.times_real.is_empty() {
                (
                    timeout_sec,
                    None,
                    timeout_sec,
                    timeout_sec,
                    timeout_sec,
                    0.0,
                    0.0,
                )
            } else {
                let is_constant = self.times_real.iter().all(|&x| x == self.times_real[0]);
                let real_mean = if is_constant {
                    self.times_real[0]
                } else {
                    mean(&self.times_real)
                };
                let stddev = if self.times_real.len() > 1 {
                    if is_constant {
                        Some(0.0)
                    } else {
                        Some(standard_deviation(&self.times_real, Some(real_mean)))
                    }
                } else {
                    None
                };
                (
                    real_mean,
                    stddev,
                    median(&self.times_real),
                    min(&self.times_real),
                    max(&self.times_real),
                    mean(&self.times_user),
                    mean(&self.times_system),
                )
            };

        let (mean_str, time_unit) = format_duration_unit(t_mean, self.options.time_unit);
        let min_str = format_duration(t_min, Some(time_unit));
        let median_str = format_duration(t_median, Some(time_unit));
        let max_str = format_duration(t_max, Some(time_unit));
        let mut excluded = Vec::new();
        // --target-precision: the precision reached (and the target)
        let precision_reached = self
            .options
            .target_precision
            .map(|target| (target, self.precision_half_width(&self.times_real)));
        let power_analysis = self.power_analysis();
        let precision_metrics = self.precision_metrics();
        if let Some((target, reached)) = precision_reached {
            excluded.push(format!(
                "±{} @{}%{}, target {}",
                reached.map_or("?".to_string(), |r| format!("{:.1}%", r * 100.0)),
                crate::stats::settings::current().confidence_percent(),
                match self.options.target_precision_method {
                    crate::stats::sequential::StoppingRule::FixedCi => "",
                    crate::stats::sequential::StoppingRule::ConfidenceSequence =>
                        " confidence sequence",
                },
                format_percent(target)
            ));
        }
        if self.baseline.is_some() {
            excluded.push("baseline subtracted".to_string());
        }
        if first_run_excluded {
            excluded.push(match self.options.first_run {
                FirstRunPolicy::Discard => "first run discarded".to_string(),
                _ => "+1 cold".to_string(),
            });
        }
        if num_omitted_failed_runs > 0 {
            excluded.push(format!("{num_omitted_failed_runs} failed runs omitted"));
        }
        if num_omitted_invalid_runs > 0 {
            excluded.push(format!("{num_omitted_invalid_runs} invalid runs omitted"));
        }
        if !discarded_outliers.is_empty() {
            let n = discarded_outliers.len();
            excluded.push(format!(
                "{n} {} discarded",
                if n == 1 { "outlier" } else { "outliers" }
            ));
        }
        let num_str = if excluded.is_empty() {
            format!("{t_num} runs")
        } else {
            format!("{t_num} runs ({})", excluded.join(", "))
        };

        let user_str = format_duration(user_mean, Some(time_unit));
        let system_str = format_duration(system_mean, Some(time_unit));

        let peak_memory = self.memory_usage_byte.iter().copied().max().unwrap_or(0);
        let mem_str = if peak_memory > 0 {
            format!(", Peak Memory: {}", format_bytes(peak_memory))
        } else {
            String::new()
        };

        let total_cpu = user_mean + system_mean;
        let cpu_percent = Some(if t_mean > 0.0 {
            (total_cpu / t_mean) * 100.0
        } else {
            0.0
        });
        let cpu_str = if let Some(pct) = cpu_percent {
            format!(", CPU: {pct:.0}%")
        } else {
            String::new()
        };

        // Runs performed and planned, not counting an excluded first run
        let runs_done = original_run_count;
        let planned = self.count - self.extra_runs();
        let is_interrupted = crate::util::interrupt::interrupted() && (runs_done as u64) < planned;
        let runs_planned = if is_interrupted { Some(planned) } else { None };

        // `--region` series live next to the custom metrics inside the runner;
        // they are exported as `regions`
        let regions: Vec<benchmark_result::RegionResult> = self
            .options
            .regions
            .iter()
            .filter_map(|name| {
                let mut region = benchmark_result::RegionResult::from_runs(
                    name,
                    self.custom_metrics.get(&crate::region::time_key(name))?,
                    self.custom_metrics.get(&crate::region::count_key(name)),
                    self.region_sdk.clone(),
                )?;
                region.metrics = self
                    .scoped_metric_names()
                    .iter()
                    .filter_map(|metric| {
                        benchmark_result::RegionMetric::from_runs(
                            metric,
                            self.custom_metrics
                                .get(&crate::region_scope::key(name, metric))?,
                        )
                    })
                    .collect();
                Some(region)
            })
            .collect();
        let regions = (!regions.is_empty()).then_some(regions);
        let hierarchy = self.hierarchy_report(regions.as_deref().unwrap_or_default());
        let output_metric_series: std::collections::BTreeMap<_, _> = self
            .custom_metrics
            .iter()
            .filter(|(key, _)| {
                !key.starts_with(crate::region::METRIC_PREFIX)
                    && !key.starts_with(crate::region::COUNT_PREFIX)
                    && !key.starts_with(crate::region_scope::KEY_PREFIX)
            })
            .map(|(key, values)| (key.clone(), values.clone()))
            .collect();
        let (custom_metrics, custom_metrics_summary) = if !output_metric_series.is_empty() {
            let mut summary_map = std::collections::BTreeMap::new();
            for (name, values) in &output_metric_series {
                let present: Vec<f64> = values.iter().flatten().copied().collect();
                if let Some(summary) = benchmark_result::MetricSummary::from_values(&present) {
                    summary_map.insert(name.clone(), summary);
                }
            }
            (Some(output_metric_series.clone()), Some(summary_map))
        } else {
            (None, None)
        };

        let (collector_metrics, collector_metrics_summary) = if self.collector_metrics.is_empty() {
            (None, None)
        } else {
            let summary = self
                .collector_metrics
                .iter()
                .filter_map(|(name, values)| {
                    let present: Vec<f64> = values.iter().flatten().copied().collect();
                    Some((
                        name.clone(),
                        benchmark_result::MetricSummary::from_values(&present)?,
                    ))
                })
                .collect();
            (Some(self.collector_metrics.clone()), Some(summary))
        };

        // --concurrency: per-instance statistics (the primary series is the makespan)
        let concurrency = (self.concurrency() > 1 && !self.instance_times.is_empty())
            .then_some(self.concurrency());
        let instance_flat: Vec<Second> = self.instance_times.iter().flatten().copied().collect();
        let instance_percentiles =
            concurrency.and_then(|_| benchmark_result::InstancePercentiles::new(&instance_flat));
        let throughput = concurrency.and_then(|n| benchmark_result::throughput(n, t_mean));

        if report.is_some() && self.options.output_style != OutputStyleOption::Disabled {
            if report == Some(true) {
                let suffix = if is_interrupted {
                    colors::yellow(format!(
                        "  (interrupted after {runs_done} of {planned} runs)"
                    ))
                    .to_string()
                } else {
                    String::new()
                };
                crate::outln!(
                    "{}{}: {}{}",
                    "Benchmark ".bold(),
                    (self.display_number + 1).to_string().bold(),
                    self.command.get_name_with_unused_parameters(),
                    suffix,
                );
            } else if is_interrupted {
                crate::outln!(
                    "  {}",
                    colors::yellow(format!("(interrupted after {runs_done} of {planned} runs)"))
                );
            }

            if self.timed_out {
                let timeout_str = format_duration(timeout_sec, self.options.time_unit);
                crate::outln!(
                    "  {}",
                    colors::yellow(format!(
                        "Timed out (> {timeout_str}) — skipped remaining runs"
                    ))
                );
            }

            if !self.timed_out || !self.times_real.is_empty() {
                // Mean and σ with consistent decimals ('--precision auto')
                let (mean_display, stddev_display) = match t_stddev {
                    Some(stddev) => {
                        let (mean_value, stddev_value) =
                            crate::output::format::format_mean_stddev_values(
                                t_mean,
                                Some(stddev),
                                time_unit,
                            );
                        let unit_name = time_unit.short_name();
                        (
                            format!("{mean_value} {unit_name}"),
                            stddev_value.map(|s| format!("{s} {unit_name}")),
                        )
                    }
                    None => (mean_str.clone(), None),
                };
                let cold_str = first_run
                    .as_ref()
                    .map(|cold| format_duration(cold.time, Some(time_unit)));
                // Column width: 8 fits the default precision ("999.9 ms"); more
                // decimals (--precision) widen all columns of this block alike
                let width = [
                    Some(&mean_display),
                    stddev_display.as_ref(),
                    Some(&min_str),
                    Some(&median_str),
                    Some(&max_str),
                    cold_str.as_ref(),
                ]
                .into_iter()
                .flatten()
                .map(|s| s.chars().count())
                .max()
                .unwrap_or(0)
                .max(8);

                if let Some(cold) = &first_run {
                    // Aligned with the columns of the "Time" line below
                    let details = match (cold.user, cold.system) {
                        (Some(user), Some(system)) => format!(
                            "{:pad$}[User: {}, System: {}]",
                            "",
                            colors::blue(format_duration(user, Some(time_unit))),
                            colors::blue(format_duration(system, Some(time_unit))),
                            // " ± " + σ column + 4 spaces, as in the Time line
                            pad = width + 7
                        ),
                        _ => String::new(),
                    };
                    crate::outln!(
                        "  {:<21}{:>width$}{}",
                        if cold.warmup {
                            "Cold (warmup 1):"
                        } else {
                            "Cold (1st run):"
                        },
                        colors::yellow(cold_str.clone().unwrap_or_default()).bold(),
                        details
                    );
                }

                let header = self.options.metric.display_header();
                if self.options.metric == Metric::Wall {
                    if let Some(stddev_str) = stddev_display {
                        crate::outln!(
                            "  Time ({} ± {}):     {:>width$} ± {:>width$}    [User: {}, System: {}{}{}]",
                            colors::green("mean").bold(),
                            colors::green("σ"),
                            colors::green(mean_display).bold(),
                            colors::green(stddev_str),
                            colors::blue(user_str),
                            colors::blue(system_str),
                            colors::blue(cpu_str),
                            colors::blue(mem_str)
                        );

                        crate::outln!(
                            "  Range ({} … {} … {}):   {:>width$} … {:>width$} … {:>width$}    {}",
                            colors::cyan("min"),
                            colors::yellow("median"),
                            colors::purple("max"),
                            colors::cyan(min_str),
                            colors::yellow(median_str),
                            colors::purple(max_str),
                            num_str.dimmed()
                        );
                    } else {
                        let suffix = if !excluded.is_empty() {
                            format!("    {}", num_str.dimmed())
                        } else {
                            String::new()
                        };
                        crate::outln!(
                            "  Time ({} ≡):        {:>width$}  {:>width$}     [User: {}, System: {}{}{}]{}",
                            colors::green("abs").bold(),
                            colors::green(mean_str).bold(),
                            "", // alignment
                            colors::blue(user_str),
                            colors::blue(system_str),
                            colors::blue(cpu_str),
                            colors::blue(mem_str),
                            suffix,
                        );
                    }
                } else {
                    let p_samples = self.metric_samples();
                    let p_mean = mean(&p_samples);
                    let p_stddev = if p_samples.len() > 1 {
                        Some(standard_deviation(&p_samples, Some(p_mean)))
                    } else {
                        None
                    };

                    let (p_mean_str, p_stddev_str) = match self.options.metric {
                        Metric::Cpu | Metric::User | Metric::System => {
                            let m = format_duration(p_mean, Some(time_unit));
                            let s = p_stddev.map(|sd| format_duration(sd, Some(time_unit)));
                            (m, s)
                        }
                        Metric::Energy => {
                            let m = format!("{p_mean:.3} J");
                            let s = p_stddev.map(|sd| format!("{sd:.3} J"));
                            (m, s)
                        }
                        Metric::Memory => {
                            let m = format!("{:.1} MB", p_mean / (1024.0 * 1024.0));
                            let s = p_stddev.map(|sd| format!("{:.1} MB", sd / (1024.0 * 1024.0)));
                            (m, s)
                        }
                        Metric::Instructions | Metric::Cycles => {
                            (format_count(p_mean), p_stddev.map(format_count))
                        }
                        Metric::Custom(_) if self.options.metric.is_region() => {
                            let m = format_duration(p_mean, Some(time_unit));
                            let s = p_stddev.map(|sd| format_duration(sd, Some(time_unit)));
                            (m, s)
                        }
                        Metric::Custom(_) => (
                            format!("{p_mean:.3}"),
                            p_stddev.map(|sd| format!("{sd:.3}")),
                        ),
                        Metric::Wall => unreachable!(),
                    };

                    let title = format!(
                        "{} ({} ± {}):",
                        header,
                        colors::green("mean").bold(),
                        colors::green("σ")
                    );
                    // a long metric name (`region:<name>`) must not touch the value
                    let title =
                        if self.options.metric.is_region() && header.chars().count() + 12 >= 21 {
                            format!("{title} ")
                        } else {
                            title
                        };
                    if let Some(s) = p_stddev_str {
                        crate::outln!(
                            "  {:<21}{:>width$} ± {:>width$}",
                            title,
                            colors::green(p_mean_str).bold(),
                            colors::green(s),
                        );
                    } else {
                        let title_abs = format!("{} ({}):", header, colors::green("mean").bold());
                        crate::outln!(
                            "  {:<21}{:>width$}",
                            title_abs,
                            colors::green(p_mean_str).bold(),
                        );
                    }

                    // Secondary line: Wall Time
                    if let Some(stddev_str) = stddev_display {
                        crate::outln!(
                            "  Time ({} ± {}):     {:>width$} ± {:>width$}    [User: {}, System: {}{}{}]",
                            colors::green("mean").bold(),
                            colors::green("σ"),
                            colors::green(mean_display).bold(),
                            colors::green(stddev_str),
                            colors::blue(user_str),
                            colors::blue(system_str),
                            colors::blue(cpu_str),
                            colors::blue(mem_str)
                        );
                    } else {
                        crate::outln!(
                            "  Time ({} ≡):        {:>width$}  {:>width$}     [User: {}, System: {}{}{}]",
                            colors::green("abs").bold(),
                            colors::green(mean_str).bold(),
                            "",
                            colors::blue(user_str),
                            colors::blue(system_str),
                            colors::blue(cpu_str),
                            colors::blue(mem_str),
                        );
                    }
                }

                if let (Some(n), Some(p)) = (concurrency, instance_percentiles) {
                    let fmt = |t: Second| format_duration(t, Some(time_unit));
                    crate::outln!(
                        "  Concurrency:        {n} instances per run (time is the makespan)"
                    );
                    crate::outln!(
                        "  Per-instance (mean): {}   p50 {}   p95 {}   max {}",
                        colors::green(fmt(mean(&instance_flat))).bold(),
                        fmt(p.p50),
                        fmt(p.p95),
                        fmt(p.max)
                    );
                    if let Some(rate) = throughput {
                        crate::outln!("  Throughput:         {rate:.1} instances/s");
                    }
                }

                if let Some(summaries) = &custom_metrics_summary {
                    for (name, summary) in summaries {
                        // already printed as the primary metric above
                        if self.options.metric.custom_name() == Some(name.as_str()) {
                            continue;
                        }
                        let label = match crate::metric::custom_meta(name).and_then(|m| m.unit) {
                            Some(unit) => format!("{name} [{unit}]"),
                            None => name.clone(),
                        };
                        if let Some(stddev) = summary.stddev {
                            crate::outln!(
                                "  {} ({} ± {}):    {:>width$} ± {:>width$}",
                                label,
                                colors::green("mean").bold(),
                                colors::green("σ"),
                                colors::green(format!("{:.3}", summary.mean)).bold(),
                                colors::green(format!("{stddev:.3}")),
                                width = width
                            );
                        } else {
                            crate::outln!(
                                "  {} ({}):        {:>width$}",
                                label,
                                colors::green("mean").bold(),
                                colors::green(format!("{:.3}", summary.mean)).bold(),
                                width = width
                            );
                        }
                    }
                }

                for region in regions.iter().flatten() {
                    // already printed as the primary metric above
                    if self.options.metric.region_name() == Some(region.name.as_str()) {
                        continue;
                    }
                    let title = format!("Region {} ({}", region.name, colors::green("mean").bold());
                    let mean = format_duration(region.mean, Some(time_unit));
                    match region.stddev {
                        Some(sd) => crate::outln!(
                            "  {title} ± {}):  {:>width$} ± {:>width$}",
                            colors::green("σ"),
                            colors::green(mean).bold(),
                            colors::green(format_duration(sd, Some(time_unit))),
                            width = width
                        ),
                        None => crate::outln!(
                            "  {title}):  {:>width$}",
                            colors::green(mean).bold(),
                            width = width
                        ),
                    }
                }

                if self.options.persistent {
                    let report = crate::persistent::IterationsReport::from_times(
                        &self.successful_times_real(),
                        self.region_sdk.clone(),
                    );
                    let line = match (&report.steady_state, report.status) {
                        (Some(steady), _) => format!(
                            "{} warm-up iterations, then {} steady (mean {} ± {})",
                            report.warmup_iterations.unwrap_or(0),
                            steady.count,
                            format_duration(steady.mean, Some(time_unit)),
                            steady
                                .stddev
                                .map_or("n/a".to_string(), |sd| format_duration(
                                    sd,
                                    Some(time_unit)
                                )),
                        ),
                        (None, crate::persistent::SteadyStatus::TooFewIterations) => format!(
                            "no analysis, fewer than {} iterations",
                            crate::persistent::MIN_ITERATIONS
                        ),
                        (None, _) => "no steady state reached".to_string(),
                    };
                    crate::outln!("  Persistent:         {}", line.dimmed());
                }

                if let Some(warmup) = self.warmup.filter(|w| w.auto) {
                    crate::outln!(
                        "  Warmup (auto):      {}",
                        format!(
                            "{} runs, last {} within {:.1}%{}",
                            warmup.runs,
                            AUTO_WARMUP_WINDOW.min(warmup.runs as usize),
                            warmup.spread * 100.0,
                            if warmup.stable { "" } else { " (not stable)" }
                        )
                        .dimmed()
                    );
                }

                if let Some(line) = hw_export.as_ref().and_then(|e| e.line.as_ref()) {
                    crate::outln!("  Counters (mean):    {}", line.dimmed());
                }

                if let Some(analysis) = &power_analysis {
                    crate::outln!("  Power:              {}", analysis.summary().dimmed());
                }

                if let Some(export) = topdown_export.as_ref() {
                    for (i, line) in export.lines.iter().enumerate() {
                        if i == 0 {
                            crate::outln!("  {}", line.bold());
                        } else {
                            crate::outln!("  {line}");
                        }
                    }
                }

                if let Some(e) = &simd_export {
                    for line in &e.block {
                        crate::outln!("{}", line.dimmed());
                    }
                }

                if let Some(e) = &membw_export {
                    crate::outln!("{}", crate::membw::terminal_line(e).dimmed());
                }

                if self.options.show_resource_usage {
                    match self.resource_summary() {
                        Some(line) => crate::outln!("  Resources (mean):   {}", line.dimmed()),
                        None => crate::outln!("  Resources:          {}", "not available".dimmed()),
                    }
                }

                if self.options.measure_energy && self.options.metric != Metric::Energy {
                    let valid_energy: Vec<f64> =
                        self.energy_measurements.iter().filter_map(|&e| e).collect();
                    if !valid_energy.is_empty() {
                        let mean_joules = mean(&valid_energy);
                        let stddev_joules = if valid_energy.len() > 1 {
                            Some(standard_deviation(&valid_energy, Some(mean_joules)))
                        } else {
                            None
                        };
                        let watts = if t_mean > 0.0 {
                            mean_joules / t_mean
                        } else {
                            0.0
                        };

                        let energy_str = if let Some(sd) = stddev_joules {
                            format!("{mean_joules:.3} ± {sd:.3} J")
                        } else {
                            format!("{mean_joules:.3} J")
                        };

                        let net_str = self
                            .net_energy_mean()
                            .map(|n| format!("   net {n:.3} J"))
                            .unwrap_or_default();
                        let idle_str = self
                            .idle_watts
                            .map(|w| format!(", idle {w:.2} W"))
                            .unwrap_or_default();
                        crate::outln!(
                            "  Energy ({}):        {:>14}{}    [Power: {}{}]",
                            colors::yellow("mean").bold(),
                            colors::yellow(energy_str).bold(),
                            colors::yellow(net_str),
                            colors::yellow(format!("{watts:.2} W")),
                            idle_str
                        );
                        if let Some(a) = self.attribution.as_ref().and_then(|t| {
                            crate::energy::attribution::EnergyAttribution::from_runs(
                                t.model(),
                                &self.attribution_runs,
                            )
                        }) {
                            crate::outln!(
                                "  Energy (estimated):  {:>14}    [{}, {} scope, share {:.1}%]",
                                colors::yellow(format!("{:.3} J", a.mean_joules)).bold(),
                                a.model,
                                a.scope,
                                a.mean_share * 100.0
                            );
                        }
                        if let Some(domains) =
                            domains_series(&self.domain_measurements, self.times_real.len())
                        {
                            let mut parts: Vec<String> =
                                ["core", "uncore", "dram", "package", "psys"]
                                    .iter()
                                    .filter_map(|n| domains.get(*n).map(|v| (n, v)))
                                    .map(|(n, v)| format!("{n} {:.3} J", mean(v)))
                                    .collect();
                            let util =
                                domains_series(&self.gpu_util_measurements, self.times_real.len());
                            for (n, v) in domains.iter().filter(|(n, _)| n.starts_with("gpu:")) {
                                let u = util
                                    .as_ref()
                                    .and_then(|u| u.get(n))
                                    .map(|u| format!(", util {:.0}%", mean(u)))
                                    .unwrap_or_default();
                                parts.push(format!("{n} {:.3} J{u}", mean(v)));
                            }
                            crate::outln!("  Domains (mean):      {}", parts.join(" · "));
                        }
                    } else {
                        crate::outln!(
                            "  Energy:             {:>14}",
                            crate::energy::last_unavailable()
                                .map_or("RAPL unprivileged/unavailable on host", |r| r.message())
                                .dimmed()
                        );
                    }
                }

                if crate::stats::settings::current().ci_method
                    == crate::stats::hierarchical::CiMethod::Hierarchical
                {
                    if let Some(h) = self.hierarchy_report(&[]) {
                        if let (Some(ci), Some(v), Some(level)) =
                            (&h.mean_ci, &h.variance, &h.cluster_level)
                        {
                            crate::outln!(
                                "  Hierarchical {}% CI: [mean: {} … {}]  ({} {}s, ICC {:.2}, flat CI: {} … {})",
                                crate::stats::settings::current().confidence_percent(),
                                format_duration(ci.lower, Some(time_unit)),
                                format_duration(ci.upper, Some(time_unit)),
                                h.clusters.unwrap_or(0),
                                level,
                                v.icc,
                                format_duration(ci.flat[0], Some(time_unit)),
                                format_duration(ci.flat[1], Some(time_unit)),
                            );
                        }
                    }
                }

                if self.options.deep_stats {
                    if let Some(deep) = compute_deep_stats(&self.times_real) {
                        crate::outln!(
                            "  Bootstrap {}% CI:   [mean: {} … {}, median: {} … {}, σ: {} … {}]",
                            crate::stats::settings::current().confidence_percent(),
                            format_duration(deep.mean_ci_lower, Some(time_unit)),
                            format_duration(deep.mean_ci_upper, Some(time_unit)),
                            format_duration(deep.median_ci_lower, Some(time_unit)),
                            format_duration(deep.median_ci_upper, Some(time_unit)),
                            format_duration(deep.std_dev_ci_lower, Some(time_unit)),
                            format_duration(deep.std_dev_ci_upper, Some(time_unit))
                        );
                    }
                    if let Some([p05, p25, p75, p95]) =
                        crate::stats::summary::quartiles_and_tails(&self.times_real)
                    {
                        let fmt = |v| format_duration(v, Some(time_unit));
                        let geomean_str = crate::stats::summary::geometric_mean(&self.times_real)
                            .map(|g| format!(", geometric mean: {}", fmt(g)))
                            .unwrap_or_default();
                        crate::outln!(
                            "  Percentiles:        [p05: {}, p25: {}, p75: {}, p95: {} (IQR {}){}]",
                            fmt(p05),
                            fmt(p25),
                            fmt(p75),
                            fmt(p95),
                            fmt(p75 - p25),
                            geomean_str
                        );
                    }
                }
            }
        }

        // Outlier counts per measured series
        let outlier_report = if !self.timed_out {
            let method = self.options.outlier_method;
            detect_outliers(&self.times_real, method).map(|time| {
                let memory: Vec<f64> = self.memory_usage_byte.iter().map(|&b| b as f64).collect();
                let energy: Vec<f64> = self.energy_measurements.iter().flatten().copied().collect();
                OutlierReport {
                    method,
                    time,
                    memory_usage_byte: detect_outliers(&memory, method),
                    energy_joules: if energy.len() == self.times_real.len() {
                        detect_outliers(&energy, method)
                    } else {
                        None
                    },
                }
            })
        } else {
            None
        };

        // Warnings
        let mut warnings = vec![];

        if self.leftover_processes.get() {
            warnings.push(Warnings::LeftoverProcesses);
        }

        let diagnostics = if !self.timed_out && !self.times_real.is_empty() {
            // Check execution time
            if self.executor.uses_shell() && self.times_real.iter().any(|&t| t < MIN_EXECUTION_TIME)
            {
                warnings.push(Warnings::FastExecutionTime);
            }

            if self.concurrency() > 1 && t_mean < MIN_EXECUTION_TIME * self.concurrency() as f64 {
                warnings.push(Warnings::ConcurrencySpawnCost(self.concurrency()));
            }

            if self.options.measure_energy
                && t_mean < SHORT_RUN_SECONDS
                && self.energy_measurements.iter().any(Option::is_some)
            {
                warnings.push(Warnings::ShortEnergyRuns);
            }

            if self.options.measure_energy
                && self.options.energy_baseline.is_some()
                && self.idle_watts.is_none()
            {
                warnings.push(Warnings::EnergyBaselineUnavailable);
            }

            if let Some((clamped, total)) = self.net_energy_clamped() {
                if clamped > 0 {
                    warnings.push(Warnings::NetEnergyClamped(clamped, total));
                }
            }

            if self.attribution.is_some() {
                let runs: Vec<_> = self.attribution_runs.iter().flatten().collect();
                let coarse = runs.iter().filter(|e| e.coarse).count();
                if coarse > 0 {
                    warnings.push(Warnings::AttributionCoarse(coarse, runs.len()));
                }
                let clamped = runs.iter().filter(|e| e.clamped).count();
                if clamped > 0 {
                    warnings.push(Warnings::AttributionClamped(clamped, runs.len()));
                }
            }

            // Check program exit codes
            if !self.all_succeeded {
                warnings.push(Warnings::NonZeroExitCode);
            }

            if let Some(warmup) = self.warmup.filter(|w| w.auto && !w.stable) {
                warnings.push(Warnings::WarmupNotStable {
                    runs: warmup.runs,
                    spread: warmup.spread,
                });
            }
            if let Some(baseline) = &self.baseline {
                if baseline.clamped_runs > 0 {
                    warnings.push(Warnings::BaselineLarger {
                        runs: baseline.clamped_runs,
                        total: original_run_count,
                    });
                }
                if baseline
                    .stddev
                    .is_some_and(|sd| t_mean > 0.0 && sd > 0.1 * t_mean)
                {
                    warnings.push(Warnings::NoisyBaseline);
                }
            }
            if let Some((target, reached)) = precision_reached {
                if reached.is_none_or(|r| r > target) {
                    warnings.push(Warnings::TargetPrecisionNotReached {
                        target,
                        reached,
                        runs: self.times_real.len(),
                    });
                }
            }
            if too_many_outliers {
                warnings.push(Warnings::TooManyOutliers {
                    total: self.times_real.len(),
                });
            }
            if num_omitted_failed_runs > 0 {
                warnings.push(Warnings::FailedRunsOmitted {
                    omitted: num_omitted_failed_runs,
                    total: original_run_count,
                });
            }
            if num_omitted_invalid_runs > 0 {
                warnings.push(Warnings::InvalidRunsOmitted {
                    omitted: num_omitted_invalid_runs,
                    total: original_run_count,
                });
            } else if self.invalid_runs > 0 {
                warnings.push(Warnings::InvalidRunsKept {
                    invalid: self.invalid_runs as usize,
                    checked: self.validated_runs as usize,
                });
            }

            let metric_samples = self.metric_samples();

            // Run outlier detection
            let scores = modified_zscores(&metric_samples);

            let outlier_warning_options = OutlierWarningOptions {
                warmup_in_use: self.options.warmup_count > 0 || self.options.warmup_auto,
                prepare_in_use: self
                    .options
                    .preparation_command
                    .as_ref()
                    .map(|v| v.len())
                    .unwrap_or(0)
                    > 0,
            };

            // persistent mode collects no CPU time, and the warm-up is the first slow iterations
            if !self.options.suppress_off_cpu_warnings && !self.options.persistent {
                let total_cpu = user_mean + system_mean;
                if t_mean >= 0.1 && (total_cpu <= 0.0 || t_mean >= 5.0 * total_cpu) {
                    let ratio = if total_cpu > 0.0 {
                        t_mean / total_cpu
                    } else {
                        f64::INFINITY
                    };
                    warnings.push(Warnings::OffCpuTime(t_mean, total_cpu, ratio));
                }
            }

            let diag = Diagnostics::compute(&metric_samples, OUTLIER_THRESHOLD);

            if !self.options.suppress_outlier_warnings {
                if scores[0] > OUTLIER_THRESHOLD && !self.options.persistent {
                    warnings.push(Warnings::SlowInitialRun(
                        metric_samples[0],
                        outlier_warning_options,
                    ));
                } else if diag.has_inflated_variance() && !diag.is_multimodal() {
                    // More specific than the generic outlier warning below
                    warnings.push(Warnings::InflatedVariance(
                        diag.outlier_variance_fraction.unwrap_or_default(),
                        diag.outlier_count.unwrap_or_default(),
                    ));
                } else if let Some(stats) = outlier_report
                    .as_ref()
                    .map(|r| r.time)
                    .filter(|s| s.count > 0)
                {
                    warnings.push(Warnings::OutliersCounted {
                        options: outlier_warning_options,
                        stats,
                        total: self.times_real.len(),
                        method: self.options.outlier_method,
                    });
                } else if outlier_report.is_none()
                    && scores.iter().any(|&s| s.abs() > OUTLIER_THRESHOLD)
                {
                    warnings.push(Warnings::OutliersDetected(outlier_warning_options));
                }
                if let Some(report) = &outlier_report {
                    for (metric, stats) in [
                        ("memory usage", report.memory_usage_byte),
                        ("energy", report.energy_joules),
                    ] {
                        if let Some(stats) = stats.filter(|s| s.is_severe()) {
                            warnings.push(Warnings::MetricOutliers {
                                metric,
                                stats,
                                total: self.times_real.len(),
                            });
                        }
                    }
                }
                if diag.has_trend() {
                    warnings.push(Warnings::Trend(
                        diag.trend_rel.unwrap_or_default(),
                        diag.trend_p.unwrap_or(1.0),
                    ));
                }
                if diag.is_multimodal() {
                    warnings.push(Warnings::Multimodal(diag.bimodality.unwrap_or_default()));
                }
            }

            diag
        } else {
            Diagnostics::default()
        };

        if report.is_some() {
            if let Some(warning) = hw_export.as_ref().and_then(|e| e.warning.as_ref()) {
                eprintln!("  {}", colors::yellow(warning));
            }
            if let Some(warning) = simd_export.as_ref().and_then(|e| e.warning.as_ref()) {
                eprintln!("  {}", colors::yellow(warning));
            }
            if !self.options.suppress_outlier_warnings {
                for advisory in hw_export.iter().flat_map(|e| &e.advisories) {
                    // The tip line of a warning is not a warning of its own
                    let label = if advisory.starts_with("Tip:") {
                        ""
                    } else {
                        "Warning: "
                    };
                    eprintln!("  {}", colors::yellow(format!("{label}{advisory}")));
                }
            }
        }

        if report.is_some() && !warnings.is_empty() {
            eprintln!(" ");

            for warning in &warnings {
                eprintln!("  {}: {}", colors::yellow("Warning"), warning);
            }
        }
        let warning_texts: Vec<String> = warnings.iter().map(ToString::to_string).collect();

        if report.is_some() && self.options.output_style != OutputStyleOption::Disabled {
            crate::outln!(" ");
        }

        let resources = if self.options.show_resource_usage {
            self.all_resource_counters()
                .map(|c| timing_result::ResourceSeries::from_counters(&c))
        } else {
            None
        };

        let iterations = self.options.persistent.then(|| {
            crate::persistent::IterationsReport::from_times(
                &self.successful_times_real(),
                self.region_sdk.clone(),
            )
        });
        let total_runs = self.times_real.len();
        let mean_net_energy = self.net_energy_mean();
        let energy_domains = domains_series(&self.domain_measurements, total_runs);
        let energy_attribution = self.attribution.as_ref().and_then(|t| {
            crate::energy::attribution::EnergyAttribution::from_runs(
                t.model(),
                &self.attribution_runs,
            )
        });
        let gpu_utilization = domains_series(&self.gpu_util_measurements, total_runs);
        let valid_energy: Vec<f64> = self.energy_measurements.into_iter().flatten().collect();
        let energy_samples = self.energy_sampler.is_some().then_some(valid_energy.len());
        let (mean_energy, mean_watts, energy_all) = if !valid_energy.is_empty() {
            let m_j = mean(&valid_energy);
            let m_w = if t_mean > 0.0 { m_j / t_mean } else { 0.0 };
            let energy_all = if valid_energy.len() == total_runs {
                Some(valid_energy)
            } else {
                None
            };
            (Some(m_j), Some(m_w), energy_all)
        } else {
            (None, None, None)
        };

        if let Some(sampler) = self.energy_sampler.as_mut() {
            let _ = sampler.stop();
        }

        let per_run_parameters =
            benchmark_result::PerRunParameterValues::new(&self.per_run_values, &self.times_real);

        let baseline = self.baseline.map(|mut b| {
            if self.times_real.len() > 1 {
                let var_cmd = if self.times_real.iter().all(|&x| x == self.times_real[0]) {
                    0.0
                } else {
                    t_stddev.map_or(0.0, |sd| sd.powi(2)) / self.times_real.len() as f64
                };
                let var_base = b.stddev.map_or(0.0, |sd| sd.powi(2)) / b.runs.max(1) as f64;
                b.net_mean_stderr = Some((var_cmd + var_base).sqrt());
            } else {
                b.net_mean_stderr = None;
            }
            b
        });

        let mut result = BenchmarkResult {
            command: self.command.get_name(),
            command_hash: None,
            command_is_name: self.command.is_named(),
            command_with_unused_parameters: self.command.get_name_with_unused_parameters(),
            mean: t_mean,
            stddev: t_stddev,
            median: t_median,
            percentiles: crate::stats::summary::quartiles_and_tails(&self.times_real)
                .map(|[p05, p25, p75, p95]| benchmark_result::Percentiles { p05, p25, p75, p95 }),
            geometric_mean: crate::stats::summary::geometric_mean(&self.times_real),
            warmup_runs: self.warmup.filter(|w| w.auto).map(|w| w.runs),
            target_duration_seconds: self.options.duration,
            total_sampling_seconds: self.options.duration.map(|_| self.times_real.iter().sum()),
            runs_done: self.options.duration.map(|_| self.times_real.len() as u64),
            user: user_mean,
            system: system_mean,
            cpu_percent,
            min: t_min,
            max: t_max,
            times: Some(self.times_real),
            user_times: Some(self.times_user),
            system_times: Some(self.times_system),
            memory_usage_byte: Some(self.memory_usage_byte),
            mean_energy_joules: mean_energy,
            mean_watts,
            energy_joules: energy_all,
            energy_samples,
            idle_watts: self.idle_watts,
            mean_net_energy_joules: mean_net_energy,
            energy_domains_joules: energy_domains,
            energy_attribution,
            gpu_utilization_percent: gpu_utilization,
            exit_codes: if concurrency.is_some() {
                // N exit codes per run, row-major (docs/specs/concurrency.md)
                self.instance_exit_codes.into_iter().flatten().collect()
            } else {
                self.exit_codes
            },
            concurrency,
            instance_times: concurrency.map(|_| self.instance_times),
            throughput,
            instance_percentiles,
            // Package energy is shared by all instances: never divided per instance
            energy_per_instance_joules: None,
            energy_scope: mean_energy
                .map(|_| benchmark_result::energy_scope(concurrency).to_string()),
            run_ids: Some(self.run_ids).filter(|ids| !ids.is_empty()),
            instance_run_ids: concurrency.map(|_| self.instance_run_ids),
            leftover_processes: self.leftover_processes.get(),
            hierarchy,
            workers_used: (self.options.jobs > 1).then_some(self.workers_seen.len()),
            contended: (self.options.jobs > 1).then_some(true),
            parameters: self
                .command
                .get_parameters()
                .iter()
                .map(|(name, value)| (name.to_string(), value.to_string()))
                .collect(),
            omitted_failed_runs,
            validation: validation_summary,
            quality: None,
            interference: std::mem::take(&mut self.watch).finish(),
            discarded_outliers,
            resources,
            runs_planned,
            first_run,
            outliers: outlier_report,
            diagnostics: (!diagnostics.is_empty()).then_some(diagnostics),
            per_run_parameters,
            baseline,
            efficiency: hw_export.as_ref().and_then(|e| e.efficiency),
            counters: hw_export.as_ref().map(|e| e.counters.clone()),
            counters_summary: hw_export.as_ref().map(|e| e.summary.clone()),
            counters_multiplexed_runs: hw_export
                .as_ref()
                .map(|e| e.multiplexed_runs)
                .filter(|&n| n > 0),
            effective_frequency_hz: hw_export
                .as_ref()
                .and_then(|e| e.frequency.as_ref())
                .map(|f| f.series.clone()),
            mean_effective_frequency_hz: hw_export
                .as_ref()
                .and_then(|e| e.frequency.as_ref())
                .and_then(|f| f.mean),
            stddev_effective_frequency_hz: hw_export
                .as_ref()
                .and_then(|e| e.frequency.as_ref())
                .and_then(|f| f.stddev),
            effective_frequency_basis: hw_export
                .as_ref()
                .and_then(|e| e.frequency.as_ref())
                .map(|f| f.basis.as_str().to_string()),
            membw: membw_export.as_ref().and_then(|e| e.bandwidth.clone()),
            membw_summary: membw_export
                .as_ref()
                .map(|e| e.summary.clone())
                .filter(|s| !s.is_empty()),
            numa: membw_export.as_ref().and_then(|e| e.numa.clone()),
            simd: simd_export.as_ref().map(|e| e.series.clone()),
            simd_summary: simd_export.as_ref().map(|e| e.summary.clone()),
            simd_scaling: simd_export
                .as_ref()
                .map(|e| e.scaling.clone())
                .filter(|s| !s.is_empty()),
            simd_scope: simd_export
                .as_ref()
                .and(self.options.counters.as_ref())
                .and_then(|c| c.simd.as_ref())
                .map(|s| s.scope.as_str().to_string()),
            counters_coverage: hw_export
                .as_ref()
                .map(|e| e.coverage.clone())
                .filter(|c| !c.is_empty()),
            counters_scope: hw_export
                .as_ref()
                .and(self.options.counters.as_ref())
                .map(|c| c.scope.as_str().to_string()),
            topdown: topdown_export.as_ref().map(|e| e.series.clone()),
            topdown_summary: topdown_export.as_ref().map(|e| e.summary.clone()),
            shell: self
                .options
                .has_per_command_shells()
                .then(|| self.options.executor_kind_for(self.number).name()),
            power: power_analysis.clone(),
            precision_metrics,
            precision: precision_reached.map(|(target, reached)| {
                benchmark_result::PrecisionReached {
                    target,
                    reached,
                    confidence: crate::stats::settings::current().confidence_level,
                    met: reached.is_some_and(|r| r <= target),
                    stopping_rule: Some(self.options.target_precision_method),
                    achieved_half_width: reached,
                }
            }),
            timed_out: self.timed_out,
            timeout: if self.timed_out {
                Some(timeout_sec)
            } else {
                None
            },
            custom_metrics,
            custom_metrics_summary,
            collector_metrics,
            collector_metrics_summary,
            regions,
            mode: self.options.persistent.then(|| "persistent".to_string()),
            iterations,
        };
        let quality = crate::quality::QualityReport::assess(
            &result,
            &crate::quality::QualityContext {
                metric: self.options.metric,
                counters_requested: self.options.counters.is_some(),
                energy_requested: self.options.measure_energy,
                floor: self.executor.floor(),
                below_floor: self.options.below_floor,
            },
        );
        if report.is_some() && self.options.output_style != OutputStyleOption::Disabled {
            if let Some(text) = quality.render(self.options.quality_mode) {
                crate::out!("{text}");
                crate::outln!(" ");
            }
        }
        result.quality = Some(quality);
        Ok((result, warning_texts))
    }
}

/// `--subtract CMD`: measure the baseline with `executor` (with the warmup
/// and number of runs of the benchmarks) and show it.
pub fn measure_baseline(
    command_line: &str,
    options: &Options,
    executor: &dyn Executor,
) -> Result<benchmark_result::Baseline> {
    let command = Command::new(None, command_line);
    let runs = match options.run_bounds {
        RunBounds {
            min,
            max: Some(max),
        } if min == max => min,
        RunBounds { min, .. } => min.max(10),
    }
    .max(2);
    let warmups = if options.warmup_auto {
        3
    } else {
        options.warmup_count
    };
    let run = |iteration| -> Result<TimingResult> {
        let (res, _) = executor
            .run_command_and_measure(
                &command,
                iteration,
                Some(CmdFailureAction::RaiseError),
                &CommandOutputPolicy::Null,
            )
            .with_context(|| format!("The '--subtract' baseline '{command_line}' failed"))?;
        if res.timed_out {
            let timeout_str = options
                .timeout
                .map(|t| format_duration(t.as_secs_f64(), options.time_unit).to_string())
                .unwrap_or_default();
            bail!("The baseline command timed out (> {timeout_str}).");
        }
        Ok(res)
    };
    let mut energy_sampler = if options.measure_energy {
        if matches!(options.executor_kind, ExecutorKind::Mock(_)) {
            Some(Box::new(crate::energy::MockEnergySampler::new()) as Box<dyn EnergySampler>)
        } else {
            Some(get_energy_sampler(options.energy_backend))
        }
    } else {
        None
    };
    for i in 0..warmups {
        if let Some(sampler) = energy_sampler.as_mut() {
            sampler.start();
        }
        run(BenchmarkIteration::Warmup(i))?;
        if let Some(sampler) = energy_sampler.as_mut() {
            let _ = sampler.stop();
        }
    }
    let mut results = Vec::new();
    let mut energy_measurements = Vec::new();
    for i in 0..runs {
        if let Some(sampler) = energy_sampler.as_mut() {
            sampler.start();
        }
        let result = run(BenchmarkIteration::Benchmark(i))?;
        let energy = energy_sampler.as_mut().and_then(|s| s.stop());
        energy_measurements.push(energy);
        results.push(result);
    }
    let valid_energy: Vec<f64> = energy_measurements.into_iter().flatten().collect();
    let baseline_energy = if !valid_energy.is_empty() {
        Some(mean(&valid_energy))
    } else {
        None
    };
    let times: Vec<Second> = results.iter().map(|r| r.time_real).collect();
    let is_constant = times.iter().all(|&x| x == times[0]);
    let mean_time = if is_constant {
        times.first().copied().unwrap_or(0.0)
    } else {
        mean(&times)
    };
    let stddev = if times.len() > 1 {
        if is_constant {
            Some(0.0)
        } else {
            Some(standard_deviation(&times, Some(mean_time)))
        }
    } else {
        None
    };
    let baseline = benchmark_result::Baseline {
        command: command_line.to_string(),
        mean: mean_time,
        stddev,
        user: mean(&results.iter().map(|r| r.time_user).collect::<Vec<_>>()),
        system: mean(&results.iter().map(|r| r.time_system).collect::<Vec<_>>()),
        runs: results.len(),
        clamped_runs: 0,
        net_mean_stderr: None,
        energy_joules: baseline_energy,
    };

    if options.output_style != OutputStyleOption::Disabled {
        let (mean_str, unit) = format_duration_unit(baseline.mean, options.time_unit);
        crate::outln!(
            "{}{}",
            "Baseline (subtracted): ".bold(),
            crate::util::sanitize::escape_control_chars(command_line)
        );
        crate::outln!(
            "  Time (mean ± σ):     {:>8} ± {:>8}    {} runs",
            mean_str,
            format_duration(baseline.stddev.unwrap_or(0.0), Some(unit)),
            baseline.runs
        );
        if let Some(energy) = baseline.energy_joules {
            crate::outln!(
                "  Energy (mean):       {:>14}",
                colors::yellow(format!("{energy:.3} J")).bold()
            );
        }
        crate::outln!();
    }
    Ok(baseline)
}

pub struct Benchmark<'a> {
    number: usize,
    display_number: usize,
    command: &'a Command<'a>,
    options: &'a Options,
    executor: &'a dyn Executor,
    baseline: Option<benchmark_result::Baseline>,
}

impl<'a> Benchmark<'a> {
    pub fn new(
        number: usize,
        display_number: usize,
        command: &'a Command<'a>,
        options: &'a Options,
        executor: &'a dyn Executor,
    ) -> Self {
        Benchmark {
            number,
            display_number,
            command,
            options,
            executor,
            baseline: None,
        }
    }

    /// Run the benchmark for a single command in grouped mode
    /// `--subtract`: the baseline to subtract from every run
    pub fn with_baseline(mut self, baseline: Option<benchmark_result::Baseline>) -> Self {
        self.baseline = baseline;
        self
    }

    pub fn run(&self) -> Result<Option<BenchmarkResult>> {
        Ok(self.run_inner(false)?.map(|(result, _)| result))
    }

    /// Like [`run`](Self::run), but the summary and warnings are not printed.
    /// The rendered warnings are returned next to the result. Together with
    /// `OutputStyleOption::Disabled` in the options this produces no terminal
    /// output at all.
    pub fn run_quiet(&self) -> Result<Option<(BenchmarkResult, Vec<String>)>> {
        self.run_inner(true)
    }

    fn run_inner(&self, quiet: bool) -> Result<Option<(BenchmarkResult, Vec<String>)>> {
        let mut runner = BenchmarkRunner::new(
            self.number,
            self.display_number,
            self.command,
            self.options,
            self.executor,
        );
        runner.baseline = self.baseline.clone();

        if self.options.output_style != OutputStyleOption::Disabled {
            crate::outln!(
                "{}{}: {}",
                "Benchmark ".bold(),
                (self.display_number + 1).to_string().bold(),
                self.command.get_name_with_unused_parameters(),
            );
        }

        if crate::util::interrupt::interrupted() {
            if self.options.output_style != OutputStyleOption::Disabled {
                crate::outln!(
                    "  {}",
                    colors::yellow("(interrupted before completing any runs)")
                );
            }
            return Ok(None);
        }

        runner.run_setup()?;

        // Warmup phase
        if self.options.warmup_auto {
            let progress_bar = if self.options.output_style != OutputStyleOption::Disabled {
                Some(get_progress_bar(
                    AUTO_WARMUP_MAX_RUNS,
                    "Performing warmup runs (auto)",
                    self.options.output_style,
                ))
            } else {
                None
            };
            let warmup_res = runner.run_auto_warmup(|| {
                if let Some(bar) = progress_bar.as_ref() {
                    bar.inc(1)
                }
            });
            if let Some(bar) = progress_bar.as_ref() {
                bar.finish_and_clear()
            }
            match warmup_res {
                Ok(w) => runner.warmup = Some(w),
                Err(e) if e.is::<crate::error::Interrupted>() => {
                    let _ = runner.run_cleanup();
                    if self.options.output_style != OutputStyleOption::Disabled {
                        crate::outln!(
                            "  {}",
                            colors::yellow("(interrupted before completing any runs)")
                        );
                    }
                    return Ok(None);
                }
                Err(e) => return Err(e),
            }
        } else if self.options.warmup_count > 0 {
            let progress_bar = if self.options.output_style != OutputStyleOption::Disabled {
                Some(get_progress_bar(
                    self.options.warmup_count,
                    if self.options.warmup_count == 1 {
                        "Performing warmup run"
                    } else {
                        "Performing warmup runs"
                    },
                    self.options.output_style,
                ))
            } else {
                None
            };

            for i in 0..self.options.warmup_count {
                if crate::util::interrupt::interrupted() || runner.timed_out {
                    break;
                }
                match runner.run_warmup_iteration(i) {
                    Ok(_) => {
                        if let Some(bar) = progress_bar.as_ref() {
                            bar.inc(1)
                        }
                        if runner.timed_out {
                            break;
                        }
                    }
                    Err(e) if e.is::<crate::error::Interrupted>() => break,
                    Err(e) => {
                        if let Some(bar) = progress_bar.as_ref() {
                            bar.finish_and_clear();
                        }
                        return Err(e);
                    }
                }
            }
            if let Some(bar) = progress_bar.as_ref() {
                bar.finish_and_clear()
            }
            if crate::util::interrupt::interrupted() {
                let _ = runner.run_cleanup();
                if self.options.output_style != OutputStyleOption::Disabled {
                    crate::outln!(
                        "  {}",
                        colors::yellow("(interrupted before completing any runs)")
                    );
                }
                return Ok(None);
            }
        }

        // Set up progress bar (and spinner for initial measurement)
        let progress_bar = if self.options.output_style != OutputStyleOption::Disabled {
            let temp_bar = get_progress_bar(
                self.options.run_bounds.min,
                "Initial time measurement",
                self.options.output_style,
            );
            Some(set_initial_measurement_template(temp_bar))
        } else {
            None
        };

        if crate::util::interrupt::interrupted() {
            if let Some(bar) = progress_bar.as_ref() {
                bar.finish_and_clear();
            }
            let _ = runner.run_cleanup();
            if self.options.output_style != OutputStyleOption::Disabled {
                crate::outln!(
                    "  {}",
                    colors::yellow("(interrupted before completing any runs)")
                );
            }
            return Ok(None);
        }

        if !runner.timed_out {
            match runner.run_initial_measurement() {
                Ok(()) => {}
                Err(e) if e.is::<crate::error::Interrupted>() => {
                    if let Some(bar) = progress_bar.as_ref() {
                        bar.finish_and_clear();
                    }
                    let _ = runner.run_cleanup();
                    if self.options.output_style != OutputStyleOption::Disabled {
                        crate::outln!(
                            "  {}",
                            colors::yellow("(interrupted before completing any runs)")
                        );
                    }
                    return Ok(None);
                }
                Err(e) => {
                    if let Some(bar) = progress_bar.as_ref() {
                        bar.finish_and_clear();
                    }
                    return Err(e);
                }
            }
        }

        let count = runner.count;
        let count_remaining = count.saturating_sub(1);

        // Re-configure the progress bar
        let progress_bar = progress_bar.map(reset_progress_template);
        if let Some(bar) = progress_bar.as_ref() {
            bar.set_length(count);
            bar.inc(1);
            let msg = format_progress_estimate(
                &runner.times_real,
                self.options.time_unit,
                if self.options.measure_energy {
                    Some(&runner.energy_measurements)
                } else {
                    None
                },
            );
            bar.set_message(msg);
        }

        // Gather statistics (perform the actual benchmark). With
        // --target-precision, the runs continue until the mean is precise
        // enough instead of stopping after the planned count.
        let adaptive = self.options.adaptive_runs();
        let started = std::time::Instant::now();
        let mut i = 0;
        loop {
            if runner.timed_out {
                break;
            }
            if adaptive {
                if !runner.needs_more_runs(started, self.options.max_benchmarking_time) {
                    break;
                }
                if let Some(bar) = progress_bar.as_ref() {
                    if bar.position() >= bar.length().unwrap_or(0) {
                        bar.inc_length(1);
                    }
                }
            } else if i >= count_remaining {
                break;
            }
            if crate::util::interrupt::interrupted() {
                break;
            }

            let msg = format_progress_estimate(
                &runner.times_real,
                self.options.time_unit,
                if self.options.measure_energy {
                    Some(&runner.energy_measurements)
                } else {
                    None
                },
            );

            if let Some(bar) = progress_bar.as_ref() {
                bar.set_message(msg);
            }

            match runner.run_timed_iteration(i + 1) {
                Ok(()) => {
                    if let Some(bar) = progress_bar.as_ref() {
                        bar.inc(1)
                    }
                    if runner.timed_out {
                        break;
                    }
                }
                Err(e) if e.is::<crate::error::Interrupted>() => break,
                Err(e) => {
                    if let Some(bar) = progress_bar.as_ref() {
                        bar.finish_and_clear();
                    }
                    return Err(e);
                }
            }
            i += 1;
        }

        if let Some(bar) = progress_bar.as_ref() {
            bar.finish_and_clear()
        }

        if crate::util::interrupt::interrupted() {
            let _ = runner.run_cleanup();
        } else {
            runner.run_cleanup()?;
        }

        if runner.times_real.is_empty() && !runner.timed_out {
            if self.options.output_style != OutputStyleOption::Disabled {
                crate::outln!(
                    "  {}",
                    colors::yellow("(interrupted before completing any runs)")
                );
            }
            Ok(None)
        } else if quiet {
            runner.finish_quiet().map(Some)
        } else {
            runner
                .finish(false)
                .map(|result| Some((result, Vec::new())))
        }
    }
}

/// Compact count for the resource line: 3, 12.5, 1.2k, 3.4M.
pub fn format_count(value: f64) -> String {
    if value >= 1e6 {
        format!("{:.1}M", value / 1e6)
    } else if value >= 1e3 {
        format!("{:.1}k", value / 1e3)
    } else if value.fract() == 0.0 {
        format!("{value:.0}")
    } else {
        format!("{value:.1}")
    }
}

#[test]
fn test_format_count() {
    assert_eq!(format_count(0.0), "0");
    assert_eq!(format_count(3.0), "3");
    assert_eq!(format_count(12.5), "12.5");
    assert_eq!(format_count(1234.0), "1.2k");
    assert_eq!(format_count(3_400_000.0), "3.4M");
}

/// The value for benchmark `number` of an option that is given either once
/// (for all commands) or once per command, like --prepare or --setup.
fn per_command(values: &[String], number: usize) -> &str {
    if values.len() == 1 {
        &values[0]
    } else {
        &values[number]
    }
}

/// Number of most recent warmup runs that must be stable for `--warmup auto`
pub const AUTO_WARMUP_WINDOW: usize = 5;
/// Largest relative spread `(max - min) / median` of that window
pub const AUTO_WARMUP_THRESHOLD: f64 = 0.01;
/// Upper bound on the number of warmup runs for `--warmup auto`
pub const AUTO_WARMUP_MAX_RUNS: u64 = 100;

/// Outcome of the warmup phase of one benchmark.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct WarmupSummary {
    pub runs: u64,
    pub auto: bool,
    pub stable: bool,
    /// Relative spread of the last `AUTO_WARMUP_WINDOW` warmup runs
    pub spread: f64,
}

/// `(max - min) / median` of the given timings (0 for an empty slice).
fn relative_spread(times: &[f64]) -> f64 {
    if times.is_empty() {
        return 0.0;
    }
    let median = median(times);
    if median <= 0.0 {
        return 0.0;
    }
    (max(times) - min(times)) / median
}

/// Mean and sample standard deviation; `None` for fewer than 2 values.
fn mean_and_sd(values: &[Second]) -> Option<(f64, f64)> {
    if values.len() < 2 {
        return None;
    }
    let m = mean(values);
    Some((m, standard_deviation(values, Some(m))))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::benchmark::executor::MockExecutor;

    #[test]
    fn test_relative_spread() {
        assert_eq!(relative_spread(&[]), 0.0);
        assert_eq!(relative_spread(&[1.0, 1.0, 1.0]), 0.0);
        assert!((relative_spread(&[0.99, 1.0, 1.01]) - 0.02).abs() < 1e-12);
        assert!((relative_spread(&[1.0, 2.0, 3.0]) - 1.0).abs() < 1e-12);
    }

    #[test]
    fn test_energy_vector_dropped_when_incomplete() {
        let cmd = Command::new(None, "true");
        let options = Options {
            command_output_policies: vec![CommandOutputPolicy::Null],
            ..Default::default()
        };
        let executor = MockExecutor::new(None, None);
        let mut runner = BenchmarkRunner::new(0, 0, &cmd, &options, &executor);
        runner.times_real = vec![0.1, 0.2];
        runner.times_user = vec![0.05, 0.05];
        runner.times_system = vec![0.05, 0.05];
        runner.memory_usage_byte = vec![100, 100];
        runner.energy_measurements = vec![Some(1.5), None]; // one measurement missing
        runner.exit_codes = vec![Some(0), Some(0)];
        runner.resource_counters = vec![None, None];
        runner.all_succeeded = true;
        runner.count = 2;

        let result = runner.finish(false).unwrap();
        // Since one sample is missing, per-run energy_joules is dropped to prevent misalignment
        assert_eq!(result.energy_joules, None);
        // But aggregate mean energy is still computed from the valid samples
        assert_eq!(result.mean_energy_joules, Some(1.5));
    }

    fn energy_metric_runner_result(energy: Vec<Option<f64>>) -> Result<BenchmarkResult> {
        let cmd = Command::new(None, "true");
        let options = Options {
            command_output_policies: vec![CommandOutputPolicy::Null],
            metric: crate::metric::Metric::Energy,
            ..Default::default()
        };
        let executor = MockExecutor::new(None, None);
        let mut runner = BenchmarkRunner::new(0, 0, &cmd, &options, &executor);
        runner.times_real = vec![0.1, 0.2];
        runner.times_user = vec![0.05, 0.05];
        runner.times_system = vec![0.05, 0.05];
        runner.memory_usage_byte = vec![100, 100];
        runner.energy_measurements = energy;
        runner.exit_codes = vec![Some(0), Some(0)];
        runner.resource_counters = vec![None, None];
        runner.all_succeeded = true;
        runner.count = 2;
        runner.finish(false)
    }

    #[test]
    fn test_metric_energy_fails_on_partial_energy() {
        let err = energy_metric_runner_result(vec![Some(1.5), None]).unwrap_err();
        assert!(err.to_string().contains("--metric energy"), "{err}");
    }

    #[test]
    fn test_metric_energy_fails_on_missing_energy() {
        let err = energy_metric_runner_result(vec![None, None]).unwrap_err();
        assert!(err.to_string().contains("--metric energy"), "{err}");
        assert!(energy_metric_runner_result(vec![Some(1.0), Some(2.0)]).is_ok());
    }

    #[test]
    fn test_energy_vector_preserved_when_complete() {
        let cmd = Command::new(None, "true");
        let options = Options {
            command_output_policies: vec![CommandOutputPolicy::Null],
            ..Default::default()
        };
        let executor = MockExecutor::new(None, None);
        let mut runner = BenchmarkRunner::new(0, 0, &cmd, &options, &executor);
        runner.times_real = vec![0.1, 0.2];
        runner.times_user = vec![0.05, 0.05];
        runner.times_system = vec![0.05, 0.05];
        runner.memory_usage_byte = vec![100, 100];
        runner.energy_measurements = vec![Some(1.5), Some(2.5)]; // all valid
        runner.exit_codes = vec![Some(0), Some(0)];
        runner.resource_counters = vec![None, None];
        runner.all_succeeded = true;
        runner.count = 2;

        let result = runner.finish(false).unwrap();
        assert_eq!(result.energy_joules, Some(vec![1.5, 2.5]));
        assert_eq!(result.mean_energy_joules, Some(2.0));
    }

    fn effect_runner_answer(times: Vec<f64>) -> bool {
        let cmd = Command::new(None, "true");
        let options = Options {
            command_output_policies: vec![CommandOutputPolicy::Null],
            target_effect: Some(0.5),
            target_effect_stops: true,
            ..Default::default()
        };
        let executor = MockExecutor::new(None, None);
        let mut runner = BenchmarkRunner::new(0, 0, &cmd, &options, &executor);
        runner.times_real = times;
        runner.effect_runs_enough()
    }

    #[test]
    fn test_effect_runs_enough_with_a_nonzero_standard_deviation() {
        // mean 1.0, sd 1.27: a 50% effect is 0.39 sd, far from detectable with 2 runs
        assert!(!effect_runner_answer(vec![0.1, 1.9]));
        // mean 1.0, sd ~0.01: a 50% effect is ~47 sd, detectable with 10 runs
        let quiet: Vec<f64> = (0..10)
            .map(|i| if i % 2 == 0 { 0.99 } else { 1.01 })
            .collect();
        assert!(effect_runner_answer(quiet));
    }

    #[test]
    fn test_successful_times_real_skips_failed_iterations() {
        let cmd = Command::new(None, "true");
        let options = Options {
            command_output_policies: vec![CommandOutputPolicy::Null],
            ..Default::default()
        };
        let executor = MockExecutor::new(None, None);
        let mut runner = BenchmarkRunner::new(0, 0, &cmd, &options, &executor);
        runner.times_real = vec![0.1, 0.0, 0.2];
        runner.exit_codes = vec![Some(0), Some(1), Some(0)];
        assert_eq!(runner.successful_times_real(), vec![0.1, 0.2]);
    }

    #[test]
    fn test_baseline_net_mean_stderr() {
        let cmd = Command::new(None, "true");
        let options = Options {
            command_output_policies: vec![CommandOutputPolicy::Null],
            ..Default::default()
        };
        let executor = MockExecutor::new(None, None);
        let mut runner = BenchmarkRunner::new(0, 0, &cmd, &options, &executor);
        // cmd times: [0.1, 0.2, 0.3, 0.4] -> n = 4, mean = 0.25
        runner.times_real = vec![0.1, 0.2, 0.3, 0.4];
        runner.times_user = vec![0.0, 0.0, 0.0, 0.0];
        runner.times_system = vec![0.0, 0.0, 0.0, 0.0];
        runner.memory_usage_byte = vec![100; 4];
        runner.energy_measurements = vec![None; 4];
        runner.exit_codes = vec![Some(0); 4];
        runner.resource_counters = vec![None; 4];
        runner.all_succeeded = true;
        runner.count = 4;

        let base_stddev = 0.1;
        let base_runs = 4;
        runner.baseline = Some(benchmark_result::Baseline {
            command: "base".to_string(),
            mean: 0.05,
            stddev: Some(base_stddev),
            user: 0.0,
            system: 0.0,
            runs: base_runs,
            clamped_runs: 0,
            net_mean_stderr: None,
            energy_joules: None,
        });

        let result = runner.finish(false).unwrap();
        let baseline = result.baseline.expect("baseline should be present");
        let cmd_sd = standard_deviation(&[0.1, 0.2, 0.3, 0.4], None);
        let expected_se = ((cmd_sd.powi(2) / 4.0) + (base_stddev.powi(2) / 4.0)).sqrt();
        let actual_se = baseline
            .net_mean_stderr
            .expect("net_mean_stderr should be present");
        assert!((actual_se - expected_se).abs() < 1e-12);
    }

    #[test]
    fn test_net_energy_mean() {
        let cmd = Command::new(None, "true");
        let options = Options {
            command_output_policies: vec![CommandOutputPolicy::Null],
            ..Default::default()
        };
        let executor = MockExecutor::new(None, None);
        let mut runner = BenchmarkRunner::new(0, 0, &cmd, &options, &executor);
        runner.idle_watts = Some(2.0);
        runner.times_real = vec![0.5, 0.1, 1.0];
        runner.energy_measurements = vec![Some(2.0), None, Some(1.0)];
        // net: 2.0 - 1.0 = 1.0 and max(1.0 - 2.0, 0) = 0.0
        assert_eq!(runner.net_energy_mean(), Some(0.5));
        assert_eq!(runner.net_energy_clamped(), Some((1, 2)));
        runner.idle_watts = None;
        assert_eq!(runner.net_energy_mean(), None);
        assert_eq!(runner.net_energy_clamped(), None);
    }

    #[test]
    fn test_baseline_energy_subtraction() {
        let cmd = Command::new(None, "true");
        let options = Options {
            command_output_policies: vec![CommandOutputPolicy::Null],
            measure_energy: true,
            ..Default::default()
        };
        let executor = MockExecutor::new(None, None);
        let mut runner = BenchmarkRunner::new(0, 0, &cmd, &options, &executor);
        runner.baseline = Some(benchmark_result::Baseline {
            command: "base".to_string(),
            mean: 0.05,
            stddev: Some(0.001),
            user: 0.0,
            system: 0.0,
            runs: 3,
            clamped_runs: 0,
            net_mean_stderr: None,
            energy_joules: Some(1.0),
        });

        assert_eq!(runner.subtract_baseline_energy(Some(2.5)), Some(1.5));
        // Clamping to 0:
        assert_eq!(runner.subtract_baseline_energy(Some(0.4)), Some(0.0));
        assert_eq!(runner.subtract_baseline_energy(None), None);
    }
}
