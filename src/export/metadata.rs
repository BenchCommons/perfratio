//! Run metadata attached to the machine-readable exports (JSON, CSV).

use std::collections::BTreeMap;
use std::time::{SystemTime, UNIX_EPOCH};

use anyhow::{bail, Result};
use serde::Serialize;

/// Information about the perfratio invocation that produced an export.
#[derive(Debug, Clone, Serialize, PartialEq)]
pub struct ExportMetadata {
    pub version: &'static str,
    pub command_line: Vec<String>,
    /// Start of the run, RFC 3339 in UTC
    pub started_at: String,
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    pub labels: BTreeMap<String, String>,
    pub system: SystemInfo,
    /// Hardware and software the benchmarks ran on (new in 1.19, #314)
    pub environment: crate::environment::Environment,
    /// `sha256:<hex>` over the documented subset of `environment`
    pub environment_fingerprint: String,
    /// `--meta KEY=VALUE` and `--meta git`
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    pub meta: BTreeMap<String, String>,
    /// Energy backend that produced the samples (`sysfs_powercap` or `perf_pmu`).
    /// Omitted unless `--energy` is given and a backend is usable.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub energy_backend: Option<&'static str>,
    /// GPU backends and devices seen by `--gpu` (new in 1.42, #380). Omitted without `--gpu`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub gpu: Option<GpuMetadata>,
    /// Region protocol version perfratio speaks (new in 1.23). Omitted unless
    /// `--region` or `--metric region:<name>` is given.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub region_protocol: Option<u32>,
    /// Which measurement groups were measured, unavailable or not requested
    pub measurements: Measurements,
    /// How the runs were executed; only with `--jobs` > 1 (new in 1.22)
    #[serde(skip_serializing_if = "Option::is_none")]
    pub execution: Option<Execution>,
    /// Estimator, levels and bootstrap settings behind the statistics (new in 1.21, #320)
    pub statistics: StatisticsInfo,
}

/// Parallel execution of the runs (`--jobs`, #306).
#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct Execution {
    /// Runs executing at the same time
    pub jobs: usize,
    /// `saturate`, `exclusive` or `fair` (open enum)
    pub schedule_policy: &'static str,
    /// The runs disturbed each other; always `true`
    pub contended: bool,
    /// CPUs of every worker and the CPUs kept for perfratio (new in 1.24);
    /// absent when the workers were not pinned
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cpu_partition: Option<crate::util::cpu_partition::Partition>,
}

/// The `perfratio.statistics` object: how the ranking, ratios, intervals and
/// significance of this export were computed.
#[derive(Debug, Clone, Serialize, PartialEq)]
pub struct StatisticsInfo {
    /// `mean`, `median` or a percentile such as `p95`; the central value of
    /// `relative_speed`, `significance` and the comparison
    pub estimator: String,
    pub confidence_level: f64,
    pub significance_level: f64,
    pub bootstrap_resamples: usize,
    pub bootstrap_seed: u64,
    /// `--noise-threshold` as a fraction (0.05 = 5%) (new in 1.24, #323)
    #[serde(skip_serializing_if = "Option::is_none")]
    pub noise_threshold: Option<f64>,
    /// `--equivalence-margin` as a fraction (new in 1.24, #323)
    #[serde(skip_serializing_if = "Option::is_none")]
    pub equivalence_margin: Option<f64>,
    /// `flat` or `hierarchical` (`--ci-method`, new in 1.37, #368; open enum)
    pub ci_method: &'static str,
    /// `--paired` was given (new in 1.37, #368)
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub paired: bool,
}

impl StatisticsInfo {
    pub fn from_settings(settings: &crate::stats::settings::StatSettings) -> Self {
        StatisticsInfo {
            estimator: settings.estimator.name(),
            confidence_level: settings.confidence_level,
            significance_level: settings.significance_level,
            bootstrap_resamples: settings.bootstrap_resamples,
            bootstrap_seed: settings.seed,
            noise_threshold: settings.noise_threshold,
            equivalence_margin: settings.equivalence_margin,
            ci_method: settings.ci_method.name(),
            paired: settings.paired,
        }
    }
}

/// Status of one measurement group (`schemaVersion` 1.0, open enum).
#[derive(Debug, Clone, Copy, Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum MeasurementStatus {
    /// Requested and the backend works
    Measured,
    /// Requested; only some of the events work (`counters`)
    Partial,
    /// Requested, but the backend could not be used
    Unavailable,
    /// The flag was not given
    NotRequested,
}

/// Host-level status per measurement group, identical for every result.
#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct Measurements {
    pub time: MeasurementStatus,
    pub memory: MeasurementStatus,
    pub energy: MeasurementStatus,
    /// Why energy is `unavailable`; an open enum (see `energy::Unavailable::as_str`)
    #[serde(skip_serializing_if = "Option::is_none")]
    pub energy_unavailable_reason: Option<&'static str>,
    pub resources: MeasurementStatus,
    /// Hardware counters (`--counters`)
    pub counters: MeasurementStatus,
    /// Why counters are `unavailable`: `unsupported_platform`, `perf_paranoid`,
    /// `no_pmu` or `other` (open enum)
    #[serde(skip_serializing_if = "Option::is_none")]
    pub counters_unavailable_reason: Option<&'static str>,
    /// Requested events that could not be opened (status `partial`)
    #[serde(skip_serializing_if = "Option::is_none")]
    pub counters_unavailable_events: Option<Vec<String>>,
    /// Scope of unsuffixed counter keys that was asked for, only when the
    /// kernel scope was denied and `counters_scope` fell back to `user`
    #[serde(skip_serializing_if = "Option::is_none")]
    pub counters_requested_scope: Option<&'static str>,
    /// Top-down analysis (`--topdown`)
    pub topdown: MeasurementStatus,
    /// Why topdown is `unavailable`: `unsupported_platform`, `unsupported_cpu`,
    /// `unsupported_kernel`, `perf_paranoid`, `no_pmu`, `hybrid_cpu_unpinned`
    /// or `other` (open enum)
    #[serde(skip_serializing_if = "Option::is_none")]
    pub topdown_unavailable_reason: Option<&'static str>,
    /// `--simd` floating-point breakdown (new in 1.10)
    pub simd: MeasurementStatus,
    /// Why `simd` is `unavailable`: `unsupported_platform`, `unsupported_cpu`,
    /// `perf_paranoid`, `no_pmu`, `hybrid_cpu_unpinned` or `other` (open enum)
    #[serde(skip_serializing_if = "Option::is_none")]
    pub simd_unavailable_reason: Option<&'static str>,
    /// `--region` instrumented region timing (new in 1.23): `measured` when
    /// requested (a run that did not report a region shows as `null` in
    /// `results[].regions[]`), otherwise `not_requested`
    pub region: MeasurementStatus,
    /// `--membw` memory bandwidth (new in 1.47)
    pub membw: MeasurementStatus,
    /// Why `membw` is `unavailable`: `unsupported_platform`, `no_uncore_imc`,
    /// `amd_df_unsupported`, `perf_paranoid` or `other` (open enum)
    #[serde(skip_serializing_if = "Option::is_none")]
    pub membw_unavailable_reason: Option<&'static str>,
    /// `--membw` NUMA placement from `numa_maps` (new in 1.47)
    pub numa: MeasurementStatus,
    /// Why `numa` is `unavailable`: `unsupported_platform` or `no_numa_maps` (open enum)
    #[serde(skip_serializing_if = "Option::is_none")]
    pub numa_unavailable_reason: Option<&'static str>,
}

impl Measurements {
    /// `energy` is the backend selection result, `None` if `--energy` was not given.
    pub fn new(
        energy: Option<Result<crate::energy::EnergyBackend, crate::energy::Unavailable>>,
        resources_requested: bool,
    ) -> Self {
        use MeasurementStatus::*;
        let (energy, reason) = match energy {
            None => (NotRequested, None),
            Some(Ok(_)) => (Measured, None),
            Some(Err(reason)) => (Unavailable, Some(reason.as_str())),
        };
        Measurements {
            time: Measured,
            memory: Measured,
            energy,
            energy_unavailable_reason: reason,
            resources: if resources_requested {
                Measured
            } else {
                NotRequested
            },
            counters: NotRequested,
            counters_unavailable_reason: None,
            counters_unavailable_events: None,
            counters_requested_scope: None,
            topdown: NotRequested,
            topdown_unavailable_reason: None,
            simd: NotRequested,
            simd_unavailable_reason: None,
            region: NotRequested,
            membw: NotRequested,
            membw_unavailable_reason: None,
            numa: NotRequested,
            numa_unavailable_reason: None,
        }
    }

    /// Records the outcome of `--membw` (`false`: not requested). `blocked` is why no run can
    /// be read (`region_scope`, `concurrency`): both sources are then `unavailable`.
    pub fn with_membw(mut self, requested: bool, blocked: Option<&'static str>) -> Self {
        if !requested {
            return self;
        }
        if let Some(reason) = blocked {
            self.membw = MeasurementStatus::Unavailable;
            self.membw_unavailable_reason = Some(reason);
            self.numa = MeasurementStatus::Unavailable;
            self.numa_unavailable_reason = Some(reason);
            return self;
        }
        match crate::membw::unavailable() {
            None => self.membw = MeasurementStatus::Measured,
            Some(reason) => {
                self.membw = MeasurementStatus::Unavailable;
                self.membw_unavailable_reason = Some(reason.as_str());
            }
        }
        match crate::membw::numa_unavailable().filter(|_| !crate::membw::is_mock()) {
            None => self.numa = MeasurementStatus::Measured,
            Some(reason) => {
                self.numa = MeasurementStatus::Unavailable;
                self.numa_unavailable_reason = Some(reason);
            }
        }
        self
    }

    /// Records `--region` (`true`: requested).
    pub fn with_region(mut self, requested: bool) -> Self {
        if requested {
            self.region = MeasurementStatus::Measured;
        }
        self
    }

    /// Records the outcome of `--topdown` (`None`: not requested).
    pub fn with_topdown(mut self, config: Option<&crate::topdown::TopdownConfig>) -> Self {
        let Some(config) = config else {
            return self;
        };
        match config.unavailable {
            None => self.topdown = MeasurementStatus::Measured,
            Some(reason) => {
                self.topdown = MeasurementStatus::Unavailable;
                self.topdown_unavailable_reason = Some(reason.as_str());
            }
        }
        self
    }

    /// Records the outcome of `--counters` (`None`: not requested).
    pub fn with_counters(mut self, config: Option<&crate::perf_counters::CounterConfig>) -> Self {
        use crate::perf_counters::Availability;
        let Some(config) = config else {
            return self;
        };
        if let Some(simd) = &config.simd {
            match simd.status {
                crate::simd::Status::Measured => self.simd = MeasurementStatus::Measured,
                crate::simd::Status::Unavailable(reason) => {
                    self.simd = MeasurementStatus::Unavailable;
                    self.simd_unavailable_reason = Some(reason.as_str());
                }
            }
        }
        // `--simd` alone leaves `counters` as not requested
        if config.requested.is_empty() {
            return self;
        }
        if config.requested_scope != config.scope {
            self.counters_requested_scope = Some(config.requested_scope.as_str());
        }
        match &config.availability {
            Availability::Measured => self.counters = MeasurementStatus::Measured,
            Availability::Partial(events) => {
                self.counters = MeasurementStatus::Partial;
                self.counters_unavailable_events =
                    Some(events.iter().map(|s| s.key(config.scope)).collect());
                self.counters_unavailable_reason = config.partial_reason.map(|r| r.as_str());
            }
            Availability::Unavailable(reason) => {
                self.counters = MeasurementStatus::Unavailable;
                self.counters_unavailable_reason = Some(reason.as_str());
            }
        }
        self
    }
}

/// Environment the benchmarks ran in. Deliberately no hostname or user name.
#[derive(Debug, Clone, Serialize, PartialEq)]
pub struct SystemInfo {
    pub os: &'static str,
    pub arch: &'static str,
    pub cpus: usize,
    /// CPU model name, if it can be determined
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cpu_model: Option<String>,
    /// Kernel / OS release (e.g. "6.8.0-45-generic", "24.1.0")
    #[serde(skip_serializing_if = "Option::is_none")]
    pub kernel: Option<String>,
}

/// `perfratio.gpu`: what `--gpu` found (`gpu-energy.md`)
#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct GpuMetadata {
    /// `nvml`, `amd_smi` (open enum)
    pub backends: Vec<&'static str>,
    /// Devices across all backends, numbered `gpu:0..`
    pub devices: usize,
    /// `gpu_library_not_found`, `gpu_init_failed`, `gpu_no_devices`, `unsupported_platform`
    #[serde(skip_serializing_if = "Option::is_none")]
    pub unavailable_reason: Option<&'static str>,
}

impl ExportMetadata {
    pub fn new(labels: BTreeMap<String, String>, measurements: Measurements) -> Self {
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_secs())
            .unwrap_or(0);
        let environment = crate::environment::Environment::collect();
        ExportMetadata {
            version: env!("CARGO_PKG_VERSION"),
            command_line: command_line(std::env::args_os()),
            started_at: format_rfc3339_utc(now),
            labels,
            system: SystemInfo {
                os: std::env::consts::OS,
                arch: std::env::consts::ARCH,
                cpus: std::thread::available_parallelism()
                    .map(|n| n.get())
                    .unwrap_or(1),
                cpu_model: cpu_model(),
                kernel: kernel_release(),
            },
            environment_fingerprint: environment.fingerprint(),
            environment,
            meta: BTreeMap::new(),
            energy_backend: None,
            gpu: None,
            region_protocol: None,
            measurements,
            statistics: StatisticsInfo::from_settings(&crate::stats::settings::current()),
            execution: None,
        }
    }
}

/// The CPU model, e.g. "Intel(R) Core(TM) i7-8550U CPU @ 1.80GHz" or "Apple M2".
pub(crate) fn cpu_model() -> Option<String> {
    #[cfg(target_os = "linux")]
    {
        let cpuinfo = std::fs::read_to_string("/proc/cpuinfo").unwrap_or_default();
        // Device-tree boards (e.g. "Raspberry Pi 4 Model B Rev 1.4")
        let board = std::fs::read_to_string("/sys/firmware/devicetree/base/model").ok();
        linux_cpu_model(&cpuinfo, board.as_deref())
    }
    #[cfg(target_os = "macos")]
    {
        sysctl_string(c"machdep.cpu.brand_string")
    }
    #[cfg(windows)]
    {
        // The registry has the marketing name; the environment variable only
        // has the family/model/stepping.
        windows_registry_cpu_name().or_else(|| std::env::var("PROCESSOR_IDENTIFIER").ok())
    }
    #[cfg(not(any(target_os = "linux", target_os = "macos", windows)))]
    {
        None
    }
}

/// `ProcessorNameString` of the first CPU, e.g. "AMD Ryzen 7 5800X 8-Core Processor".
#[cfg(windows)]
fn windows_registry_cpu_name() -> Option<String> {
    use windows_sys::w;
    use windows_sys::Win32::System::Registry::{RegGetValueW, HKEY_LOCAL_MACHINE, RRF_RT_REG_SZ};

    let mut buf = [0u16; 256];
    let mut bytes = std::mem::size_of_val(&buf) as u32;
    // SAFETY: the key and value names are NUL-terminated wide strings; `buf` has
    // room for `bytes` bytes, which RegGetValueW updates to the size it wrote.
    let err = unsafe {
        RegGetValueW(
            HKEY_LOCAL_MACHINE,
            w!("HARDWARE\\DESCRIPTION\\System\\CentralProcessor\\0"),
            w!("ProcessorNameString"),
            RRF_RT_REG_SZ,
            std::ptr::null_mut(),
            buf.as_mut_ptr().cast(),
            &mut bytes,
        )
    };
    if err != 0 {
        return None;
    }
    let len = (bytes as usize / 2).min(buf.len());
    let name = String::from_utf16_lossy(&buf[..len]);
    let name = name.trim_end_matches('\0').trim();
    (!name.is_empty()).then(|| name.to_string())
}

#[cfg(target_os = "macos")]
fn sysctl_string(name: &std::ffi::CStr) -> Option<String> {
    let mut buf = [0u8; 256];
    let mut len = buf.len();
    // SAFETY: `name` is NUL-terminated; `buf` has room for `len` bytes, and
    // sysctlbyname writes at most that many and updates `len`.
    let ret = unsafe {
        libc::sysctlbyname(
            name.as_ptr(),
            buf.as_mut_ptr().cast(),
            &mut len,
            std::ptr::null_mut(),
            0,
        )
    };
    if ret != 0 {
        return None;
    }
    let value = std::ffi::CStr::from_bytes_until_nul(&buf[..len.min(buf.len())]).ok()?;
    Some(value.to_string_lossy().trim().to_string()).filter(|s| !s.is_empty())
}

/// The CPU model from `/proc/cpuinfo`. On ARM, where there is no model name
/// (#188), fall back to the device-tree board model, then to the CPU
/// implementer and part numbers (like `lscpu`).
#[cfg(any(target_os = "linux", test))]
fn linux_cpu_model(cpuinfo: &str, device_tree_model: Option<&str>) -> Option<String> {
    let field = |name: &str| {
        cpuinfo
            .lines()
            .filter_map(|line| line.split_once(':'))
            .find(|(key, _)| key.trim() == name)
            .map(|(_, value)| value.trim())
            .filter(|value| !value.is_empty())
    };
    if let Some(model) = ["model name", "Model", "Hardware"]
        .iter()
        .find_map(|name| field(name))
    {
        return Some(model.to_string());
    }
    if let Some(board) = device_tree_model
        .map(|m| m.trim_end_matches('\0').trim())
        .filter(|m| !m.is_empty())
    {
        return Some(board.to_string());
    }
    let parse_hex = |value: &str| u32::from_str_radix(value.trim_start_matches("0x"), 16).ok();
    let implementer = field("CPU implementer").and_then(parse_hex)?;
    let part = field("CPU part").and_then(parse_hex);
    Some(arm_cpu_name(implementer, part))
}

/// Names for the MIDR implementer and part numbers of common ARM cores.
#[cfg(any(target_os = "linux", test))]
fn arm_cpu_name(implementer: u32, part: Option<u32>) -> String {
    let vendor = match implementer {
        0x41 => "ARM",
        0x42 => "Broadcom",
        0x43 => "Cavium",
        0x46 => "Fujitsu",
        0x48 => "HiSilicon",
        0x4e => "NVIDIA",
        0x51 => "Qualcomm",
        0x53 => "Samsung",
        0x61 => "Apple",
        0x6d => "Microsoft",
        0xc0 => "Ampere",
        _ => return format!("ARM CPU (implementer {implementer:#04x})"),
    };
    let core = match (implementer, part) {
        (0x41, Some(0xd03)) => Some("Cortex-A53"),
        (0x41, Some(0xd05)) => Some("Cortex-A55"),
        (0x41, Some(0xd07)) => Some("Cortex-A57"),
        (0x41, Some(0xd08)) => Some("Cortex-A72"),
        (0x41, Some(0xd0b)) => Some("Cortex-A76"),
        (0x41, Some(0xd0c)) => Some("Neoverse-N1"),
        (0x41, Some(0xd40)) => Some("Neoverse-V1"),
        (0x41, Some(0xd49)) => Some("Neoverse-N2"),
        (0x41, Some(0xd4f)) => Some("Neoverse-V2"),
        (0xc0, Some(0xac3)) => Some("Ampere-1"),
        _ => None,
    };
    match (core, part) {
        (Some(core), _) => format!("{vendor} {core}"),
        (None, Some(part)) => format!("{vendor} CPU (part {part:#05x})"),
        (None, None) => format!("{vendor} CPU"),
    }
}

/// The kernel release from `uname`, on Unix.
pub(crate) fn kernel_release() -> Option<String> {
    #[cfg(unix)]
    {
        // SAFETY: an all-zero utsname is valid, and uname fills it in.
        let mut name: libc::utsname = unsafe { std::mem::zeroed() };
        // SAFETY: `name` is a valid, writable utsname.
        if unsafe { libc::uname(&mut name) } != 0 {
            return None;
        }
        // SAFETY: uname NUL-terminates the fields.
        let release = unsafe { std::ffi::CStr::from_ptr(name.release.as_ptr()) };
        Some(release.to_string_lossy().into_owned())
    }
    #[cfg(not(unix))]
    {
        None
    }
}

/// The command line, with the program reduced to its file name so that the
/// export doesn't reveal the installation path (e.g. a home directory).
fn command_line(args: impl IntoIterator<Item = std::ffi::OsString>) -> Vec<String> {
    let mut args: Vec<String> = args
        .into_iter()
        .map(|a| a.to_string_lossy().into_owned())
        .collect();
    if let Some(program) = args.first_mut() {
        if let Some(name) = std::path::Path::new(program.as_str()).file_name() {
            *program = name.to_string_lossy().into_owned();
        }
    }
    redact_power_meter(&mut args);
    args
}

/// Options whose value is a command that can carry a secret (a token in a URL, a password):
/// `(long name, short name, only with --redact-command-line)`. The export keeps the option
/// but not its value. The `--power-meter` value is always hidden; the others only with
/// `--redact-command-line`. Both [`command_line`] and [`redact_command_line`] read this table.
const COMMAND_VALUE_OPTIONS: [(&str, Option<char>, bool); 5] = [
    ("power-meter", None, false),
    ("setup", Some('s'), true),
    ("prepare", Some('p'), true),
    ("conclude", Some('C'), true),
    ("cleanup", Some('c'), true),
];

/// Hide the value of the always-redacted options of [`COMMAND_VALUE_OPTIONS`].
fn redact_power_meter(args: &mut [String]) {
    const REDACTED: &str = "<redacted>";
    let always = || {
        COMMAND_VALUE_OPTIONS
            .iter()
            .filter(|(_, _, opt_in)| !opt_in)
    };
    let mut previous_is_option = false;
    for arg in args.iter_mut().skip(1) {
        if previous_is_option {
            *arg = REDACTED.into();
            previous_is_option = false;
        } else if let Some(long) = arg.strip_prefix("--") {
            match long.split_once('=') {
                Some((name, _)) if always().any(|(l, _, _)| *l == name) => {
                    *arg = format!("--{name}={REDACTED}");
                }
                None if always().any(|(l, _, _)| *l == long) => previous_is_option = true,
                _ => {}
            }
        }
    }
}

/// Replace what may carry a secret in an exported command line by
/// [`crate::environment::REDACTED`] (`--redact-command-line`, #22 M3, #445). The rules per
/// option are in `docs/specs/command-line-redaction.md`:
/// - the value of `--setup`, `--prepare`, `--conclude` and `--cleanup`;
/// - the value of a `--meta` or `--label` `KEY=VALUE` whose key names a secret
///   ([`crate::environment::is_secret_key`]), also with `--no-redact-meta`;
/// - `--command-name`: a `KEY=VALUE` word with a secret key;
/// - `--parameter-list`/`--parameter-sample`: the values of a parameter with a secret name;
///   `--parameter-file`: the file name only;
/// - `--shell`: the file name of the executable; `--collector-plugin`: the file name;
/// - every argument of a benchmarked command (and of `--reference`): only its program word is
///   kept (`curl -H "Authorization: ..."` becomes `curl [redacted]`).
///
/// `command` is the clap definition, which tells options that take a value from flags and from
/// the benchmarked commands. The number of elements does not change.
#[cfg(feature = "cli")]
pub(crate) fn redact_command_line(args: Vec<String>, command: &clap::Command) -> Vec<String> {
    use crate::environment::{is_secret_key, REDACTED};
    use crate::redaction::{command_text, file_name, name_text, shell_text};

    /// An option waiting for more values in the next arguments
    struct Pending {
        id: String,
        /// Values still expected
        remaining: usize,
        /// The value is optional (`--command-name`): an option-like argument ends it
        optional: bool,
        /// Values seen so far (the first one is the parameter name of `--parameter-list`)
        seen: Vec<String>,
    }
    struct Found {
        id: String,
        min: usize,
        max: usize,
    }
    let describe = |arg: &clap::Arg| {
        let (min, max) = arg.get_num_args().map_or_else(
            || {
                if arg.get_action().takes_values() {
                    (1, 1)
                } else {
                    (0, 0)
                }
            },
            |n| (n.min_values(), n.max_values()),
        );
        Found {
            id: arg.get_id().as_str().to_string(),
            min,
            max,
        }
    };
    let find_long = |name: &str| {
        command
            .get_arguments()
            .find(|a| a.get_long() == Some(name))
            .map(describe)
    };
    let find_short = |c: char| {
        command
            .get_arguments()
            .find(|a| a.get_short() == Some(c))
            .map(describe)
    };
    let redact_value = |id: &str, seen: &[String], value: &str| -> String {
        if COMMAND_VALUE_OPTIONS
            .iter()
            .any(|(long, _, opt_in)| *opt_in && *long == id)
        {
            return REDACTED.to_string();
        }
        match id {
            "meta" | "label" => match value.split_once('=') {
                Some((key, _)) if is_secret_key(key) => format!("{key}={REDACTED}"),
                _ => value.to_string(),
            },
            "command-name" => name_text(value),
            "reference" => command_text(value),
            "shell" => shell_text(value),
            "collector-plugin" => file_name(value),
            "parameter-list" | "parameter-sample"
                if seen.first().is_some_and(|n| is_secret_key(n)) =>
            {
                REDACTED.to_string()
            }
            "parameter-file" if !seen.is_empty() => file_name(value),
            _ => value.to_string(),
        }
    };
    // What follows an option name: the attached value, if any, and what is still expected
    let start = |found: Found, attached: Option<&str>| -> (Option<String>, Option<Pending>) {
        let optional = found.min == 0;
        let expected = if optional {
            found.max.min(1)
        } else {
            found.min
        };
        let mut pending = Pending {
            id: found.id,
            remaining: expected,
            optional,
            seen: Vec::new(),
        };
        let shown = attached.map(|value| {
            let shown = redact_value(&pending.id, &pending.seen, value);
            pending.seen.push(value.to_string());
            pending.remaining = pending.remaining.saturating_sub(1);
            shown
        });
        (shown, (pending.remaining > 0).then_some(pending))
    };

    let mut out = Vec::with_capacity(args.len());
    let mut args = args.into_iter();
    out.extend(args.next()); // the program
    let mut only_positionals = false;
    let mut pending: Option<Pending> = None;
    for arg in args {
        if let Some(mut p) = pending.take() {
            if !(p.optional && arg.len() > 1 && arg.starts_with('-')) {
                out.push(redact_value(&p.id, &p.seen, &arg));
                p.seen.push(arg);
                p.remaining -= 1;
                pending = (p.remaining > 0).then_some(p);
                continue;
            }
        }
        if only_positionals {
            out.push(command_text(&arg));
        } else if arg == "--" {
            only_positionals = true;
            out.push(arg);
        } else if let Some(long) = arg.strip_prefix("--") {
            let (name, attached) = match long.split_once('=') {
                Some((name, value)) => (name, Some(value)),
                None => (long, None),
            };
            match find_long(name).filter(|f| f.max > 0) {
                Some(found) => {
                    let (shown, next) = start(found, attached);
                    pending = next;
                    out.push(match shown {
                        Some(value) => format!("--{name}={value}"),
                        None => arg,
                    });
                }
                None => out.push(arg),
            }
        } else if arg.len() > 1 && arg.starts_with('-') {
            // One or more short flags; the first one that takes a value ends the cluster
            let mut kept = String::from("-");
            for (index, c) in arg.char_indices().skip(1) {
                kept.push(c);
                match find_short(c).filter(|f| f.max > 0) {
                    Some(found) => {
                        let rest = &arg[index + c.len_utf8()..];
                        let (shown, next) = start(found, (!rest.is_empty()).then_some(rest));
                        pending = next;
                        kept.extend(shown);
                        break;
                    }
                    None if find_short(c).is_some() => {}
                    None => {
                        kept.push_str(&arg[index + c.len_utf8()..]);
                        break;
                    }
                }
            }
            out.push(kept);
        } else {
            out.push(command_text(&arg));
        }
    }
    out
}

/// Parse `--label KEY=VALUE` arguments. Keys may contain letters, digits,
/// `_`, `.` and `-`; duplicate keys are rejected.
pub fn parse_labels<'a>(
    args: impl IntoIterator<Item = &'a str>,
) -> Result<BTreeMap<String, String>> {
    let mut labels = BTreeMap::new();
    for arg in args {
        let Some((key, value)) = arg.split_once('=') else {
            bail!("Invalid label '{arg}': expected KEY=VALUE");
        };
        if key.is_empty()
            || !key
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '.' | '-'))
        {
            bail!("Invalid label key '{key}': use letters, digits, '_', '.' or '-'");
        }
        if labels.insert(key.to_string(), value.to_string()).is_some() {
            bail!("Duplicate label key '{key}'");
        }
    }
    Ok(labels)
}

/// Format seconds since the Unix epoch as `YYYY-MM-DDTHH:MM:SSZ`.
pub(crate) fn format_rfc3339_utc(secs: u64) -> String {
    let days = (secs / 86_400) as i64;
    let rem = secs % 86_400;
    let (h, m, s) = (rem / 3600, (rem % 3600) / 60, rem % 60);

    // Civil date from days since 1970-01-01 (Howard Hinnant's algorithm)
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1_460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = yoe + era * 400 + i64::from(month <= 2);

    format!("{year:04}-{month:02}-{day:02}T{h:02}:{m:02}:{s:02}Z")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn formats_rfc3339() {
        assert_eq!(format_rfc3339_utc(0), "1970-01-01T00:00:00Z");
        assert_eq!(format_rfc3339_utc(951_782_400), "2000-02-29T00:00:00Z");
        assert_eq!(format_rfc3339_utc(1_790_000_000), "2026-09-21T14:13:20Z");
        assert_eq!(format_rfc3339_utc(4_102_444_799), "2099-12-31T23:59:59Z");
    }

    #[test]
    fn command_line_strips_the_program_path() {
        let args =
            ["/home/alice/.cargo/bin/perfratio", "-N", "sleep 0.1"].map(std::ffi::OsString::from);
        assert_eq!(command_line(args), vec!["perfratio", "-N", "sleep 0.1"]);
    }

    #[test]
    fn command_line_hides_the_power_meter_command() {
        let args = [
            "perfratio",
            "--power-meter",
            "curl http://m/?token=abc",
            "--energy",
            "true",
        ]
        .map(std::ffi::OsString::from);
        assert_eq!(
            command_line(args),
            vec![
                "perfratio",
                "--power-meter",
                "<redacted>",
                "--energy",
                "true"
            ]
        );
        let args = [
            "perfratio",
            "--power-meter=curl http://m/?token=abc",
            "true",
        ]
        .map(std::ffi::OsString::from);
        assert_eq!(
            command_line(args),
            vec!["perfratio", "--power-meter=<redacted>", "true"]
        );
    }

    #[cfg(feature = "cli")]
    fn redacted(args: &[&str]) -> Vec<String> {
        redact_command_line(
            args.iter().map(|a| a.to_string()).collect(),
            &crate::cli::build_command(),
        )
    }

    #[cfg(feature = "cli")]
    #[test]
    fn redact_command_line_hides_command_options() {
        assert_eq!(
            redacted(&[
                "perfratio",
                "--setup",
                "login --token abc",
                "--prepare=make TOKEN=abc",
                "-C",
                "x",
                "-cclean secret",
                "-N",
                "-r",
                "5",
                "--runs=3",
                "true",
            ]),
            vec![
                "perfratio",
                "--setup",
                "[redacted]",
                "--prepare=[redacted]",
                "-C",
                "[redacted]",
                "-c[redacted]",
                "-N",
                "-r",
                "5",
                "--runs=3",
                "true",
            ]
        );
    }

    #[cfg(feature = "cli")]
    #[test]
    fn redact_command_line_keeps_the_program_of_a_command_only() {
        assert_eq!(
            redacted(&[
                "perfratio",
                "-n",
                "api",
                "curl -H 'Authorization: Bearer abc'",
                "--",
                "ls -l",
                "-"
            ]),
            vec![
                "perfratio",
                "-n",
                "api",
                "curl [redacted]",
                "--",
                "ls [redacted]",
                "-"
            ]
        );
    }

    #[cfg(feature = "cli")]
    #[test]
    fn redact_command_line_hides_leading_assignments() {
        assert_eq!(
            redacted(&["perfratio", "TOKEN=hunter2 curl url", "A=1 B=2 make"]),
            vec![
                "perfratio",
                "TOKEN=[redacted] curl [redacted]",
                "A=[redacted] B=[redacted] make"
            ]
        );
        // only assignments: still redacted; an `=` after the program word is an argument
        assert_eq!(
            redacted(&["perfratio", "TOKEN=x", "curl --a=b"]),
            vec!["perfratio", "TOKEN=[redacted]", "curl [redacted]"]
        );
    }

    #[cfg(feature = "cli")]
    #[test]
    fn redact_command_line_applies_the_meta_key_rule() {
        assert_eq!(
            redacted(&[
                "perfratio",
                "--meta",
                "api_key=abc",
                "--meta=db.password=pw",
                "--meta",
                "compiler=gcc",
                "--meta",
                "git",
                "--meta",
                "cache_key=k",
                "true"
            ]),
            vec![
                "perfratio",
                "--meta",
                "api_key=[redacted]",
                "--meta=db.password=[redacted]",
                "--meta",
                "compiler=gcc",
                "--meta",
                "git",
                "--meta",
                "cache_key=k",
                "true"
            ]
        );
    }

    #[cfg(feature = "cli")]
    #[test]
    fn redact_command_line_covers_labels_names_shell_plugins_and_parameters() {
        assert_eq!(
            redacted(&[
                "perfratio",
                "--label",
                "api_token=abc",
                "--label=env=ci",
                "-n",
                "load api_key=abc",
                "--command-name=fast path",
                "-S",
                "/usr/bin/bash --norc",
                "--shell=none",
                "--collector-plugin",
                "/home/me/bin/plugin",
                "-L",
                "token",
                "a,b",
                "-L",
                "size",
                "1,2",
                "--parameter-sample",
                "password",
                "x,y",
                "-F",
                "url",
                "/home/me/urls.txt",
                "-P",
                "n",
                "1",
                "3",
                "--runs",
                "5",
                "curl {token} {size}",
            ]),
            vec![
                "perfratio",
                "--label",
                "api_token=[redacted]",
                "--label=env=ci",
                "-n",
                "load api_key=[redacted]",
                "--command-name=fast path",
                "-S",
                "bash [redacted]",
                "--shell=none",
                "--collector-plugin",
                "plugin",
                "-L",
                "token",
                "[redacted]",
                "-L",
                "size",
                "1,2",
                "--parameter-sample",
                "password",
                "[redacted]",
                "-F",
                "url",
                "urls.txt",
                "-P",
                "n",
                "1",
                "3",
                "--runs",
                "5",
                "curl [redacted]",
            ]
        );
    }

    #[cfg(feature = "cli")]
    #[test]
    fn an_optional_value_does_not_swallow_the_next_option() {
        assert_eq!(
            redacted(&["perfratio", "-n", "--runs=3", "sleep 1"]),
            vec!["perfratio", "-n", "--runs=3", "sleep [redacted]"]
        );
    }

    #[test]
    fn measurements_reflect_requests_and_energy_availability() {
        use MeasurementStatus::*;
        let m = Measurements::new(None, false);
        assert_eq!(
            (m.energy, m.energy_unavailable_reason),
            (NotRequested, None)
        );
        assert_eq!(
            (m.time, m.memory, m.resources),
            (Measured, Measured, NotRequested)
        );

        let m = Measurements::new(Some(Ok(crate::energy::EnergyBackend::PerfPmu)), true);
        assert_eq!((m.energy, m.energy_unavailable_reason), (Measured, None));
        assert_eq!(m.resources, Measured);

        let m = Measurements::new(Some(Err(crate::energy::Unavailable::RaplUnreadable)), false);
        assert_eq!(m.energy, Unavailable);
        assert_eq!(m.energy_unavailable_reason, Some("rapl_unreadable"));
    }

    #[test]
    fn membw_blocked_by_the_run_mode_is_unavailable_with_a_reason() {
        use MeasurementStatus::*;
        let m = Measurements::new(None, false).with_membw(true, Some("concurrency"));
        assert_eq!(
            (m.membw, m.membw_unavailable_reason),
            (Unavailable, Some("concurrency"))
        );
        assert_eq!(
            (m.numa, m.numa_unavailable_reason),
            (Unavailable, Some("concurrency"))
        );
        let m = Measurements::new(None, false).with_membw(false, Some("concurrency"));
        assert_eq!((m.membw, m.numa), (NotRequested, NotRequested));
    }

    #[test]
    fn parses_labels() {
        let labels = parse_labels(["commit=abc123", "runner=graviton-3", "empty="]).unwrap();
        assert_eq!(labels["commit"], "abc123");
        assert_eq!(labels["runner"], "graviton-3");
        assert_eq!(labels["empty"], "");

        let labels = parse_labels(["url=https://x.y/?a=b"]).unwrap();
        assert_eq!(labels["url"], "https://x.y/?a=b");
    }

    #[test]
    fn rejects_invalid_labels() {
        assert!(parse_labels(["novalue"]).is_err());
        assert!(parse_labels(["=value"]).is_err());
        assert!(parse_labels(["bad key=1"]).is_err());
        assert!(parse_labels(["a=1", "a=2"]).is_err());
    }
}

#[test]
fn test_linux_cpu_model() {
    let x86 = "processor\t: 0\nvendor_id\t: GenuineIntel\nmodel name\t: Intel(R) Core(TM) i7-8550U CPU @ 1.80GHz\n";
    assert_eq!(
        linux_cpu_model(x86, None).as_deref(),
        Some("Intel(R) Core(TM) i7-8550U CPU @ 1.80GHz")
    );

    // aarch64 (e.g. an AWS Graviton2): no model name
    let arm = "processor\t: 0\nBogoMIPS\t: 243.75\nCPU implementer\t: 0x41\nCPU architecture: 8\nCPU part\t: 0xd0c\n";
    assert_eq!(
        linux_cpu_model(arm, None).as_deref(),
        Some("ARM Neoverse-N1")
    );
    // A device-tree board model wins over the core name
    assert_eq!(
        linux_cpu_model(arm, Some("Raspberry Pi 4 Model B Rev 1.4\0")).as_deref(),
        Some("Raspberry Pi 4 Model B Rev 1.4")
    );
    // Apple Silicon under virtualization reports part 0x000
    let apple = "CPU implementer\t: 0x61\nCPU part\t: 0x000\n";
    assert_eq!(
        linux_cpu_model(apple, None).as_deref(),
        Some("Apple CPU (part 0x000)")
    );
    assert_eq!(
        linux_cpu_model("CPU implementer\t: 0x99\n", None).as_deref(),
        Some("ARM CPU (implementer 0x99)")
    );
    assert_eq!(linux_cpu_model("", None), None);
    assert_eq!(linux_cpu_model("", Some("\0")), None);
}
