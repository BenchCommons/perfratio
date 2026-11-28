use std::ffi::OsStr;
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};

mod asciidoc;
mod csv;
mod html;
mod json;
mod markdown;
mod markup;
pub mod metadata;
mod orgmode;
mod runs;
#[cfg(test)]
mod tests;

use self::asciidoc::AsciidocExporter;
use self::csv::CsvExporter;
use self::html::HtmlExporter;
use self::json::JsonExporter;
use self::markdown::MarkdownExporter;
use self::metadata::ExportMetadata;
#[cfg(feature = "cli")]
use self::metadata::{parse_labels, Measurements};
use self::orgmode::OrgmodeExporter;
use self::runs::RunsExporter;

use crate::benchmark::benchmark_result::BenchmarkResult;
use crate::metric::Metric;
use crate::options::SortOrder;
use crate::pareto::{self, Analysis, ParetoConfig};
use crate::util::units::Unit;

use anyhow::{Context, Result};
#[cfg(feature = "cli")]
use clap::ArgMatches;

/// The desired form of exporter to use for a given file.
#[derive(Clone)]
pub enum ExportType {
    /// Asciidoc Table
    Asciidoc,

    /// CSV (comma separated values) format
    Csv,

    /// JSON format
    Json,

    /// Markdown table
    Markdown,

    /// Emacs org-mode tables
    Orgmode,

    /// One Markdown table per benchmark with every run
    MarkdownRuns,

    /// One org-mode table per benchmark with every run
    OrgmodeRuns,

    /// One AsciiDoc table per benchmark with every run
    AsciidocRuns,

    /// Self-contained HTML report with plots
    Html,
}

/// Interface for different exporters.
trait Exporter {
    /// Export the given entries in the serialized form.
    fn serialize(
        &self,
        results: &[BenchmarkResult],
        reference: Option<&BenchmarkResult>,
        unit: Option<Unit>,
        sort_order: SortOrder,
        metric: Metric,
    ) -> Result<Vec<u8>>;

    /// The `optimize` object (`--optimize`); only the JSON export has a place for it
    fn set_optimize(&self, _value: Option<&serde_json::Value>) {}
    /// The `perfratio.schedule` object (schedule and run order); only the JSON export has it
    fn set_schedule(&self, _value: Option<&serde_json::Value>) {}
    /// The `perfratio.compare` object (`--budget`); only the JSON export has a place for it
    fn set_compare(&self, _value: Option<&serde_json::Value>) {}

    /// The `complexity` array (`--complexity`); only the JSON export has a place for it
    fn set_complexity(&self, _value: Option<&serde_json::Value>) {}
    /// The `roofline` object (`--roofline`); only the JSON export has a place for it
    fn set_roofline(&self, _value: Option<&serde_json::Value>) {}

    /// The Pareto analysis (`--pareto`) of the results about to be serialized
    fn set_pareto(&self, _analysis: Option<(&ParetoConfig, &Analysis)>) {}

    /// The measured runner floor (`--calibrate`); only the JSON export has a place for it
    fn set_calibration(&self, _floor: Option<&crate::calibration::Floor>) {}
}

pub enum ExportTarget {
    File(String),
    /// `--evidence DIR`: a bundle directory, written once by the final call
    Evidence(PathBuf),
    Stdout,
}

struct ExporterWithTarget {
    exporter: Box<dyn Exporter>,
    target: ExportTarget,
    /// `--delta-table`: append the delta tables (Markdown export only)
    append_delta_table: bool,
    /// `--pareto`: append the frontier section (Markdown export only)
    append_pareto: bool,
}

/// Handles the management of multiple file exporters.
pub struct ExportManager {
    exporters: Vec<ExporterWithTarget>,
    time_unit: Option<Unit>,
    sort_order: SortOrder,
    metric: Metric,
    /// Run metadata for the JSON and CSV exports
    metadata: ExportMetadata,
    /// `--delta-table`
    delta_table: bool,
    /// `--pareto`, `--constraint`, `--objective`
    pareto: Option<ParetoConfig>,
    /// `--redact-command-line`: the commands of the results are redacted in every export
    /// (`docs/specs/command-line-redaction.md`)
    redact: bool,
}

impl ExportManager {
    /// Build the ExportManager that will export the results specified
    /// in the given ArgMatches
    #[cfg(feature = "cli")]
    pub fn from_cli_arguments(
        matches: &ArgMatches,
        time_unit: Option<Unit>,
        sort_order: SortOrder,
        metric: Metric,
        counters: Option<&crate::perf_counters::CounterConfig>,
        topdown: Option<&crate::topdown::TopdownConfig>,
        execution: Option<metadata::Execution>,
    ) -> Result<Self> {
        let labels = parse_labels(
            matches
                .get_many::<String>("label")
                .into_iter()
                .flatten()
                .map(String::as_str),
        )?;
        let energy = if matches.get_flag("energy") || metric == Metric::Energy {
            let mut pref = crate::energy::BackendPreference::resolve(
                matches
                    .get_one::<String>("energy-backend")
                    .map(String::as_str),
                std::env::var(crate::energy::ENERGY_BACKEND_ENV)
                    .ok()
                    .as_deref(),
            )
            .map_err(|v| {
                anyhow::anyhow!(
                    "Invalid energy backend '{v}': expected auto, sysfs, perf, ioreport, emi or meter"
                )
            })?;
            // `--power-meter` selects the meter backend (checked by the option parser)
            if matches.get_one::<String>("power-meter").is_some() {
                pref = crate::energy::BackendPreference::Meter;
            }
            Some(crate::energy::select_sampler_detailed(pref).map(|(_, backend)| backend))
        } else {
            None
        };
        let region = matches.get_many::<String>("region").is_some() || metric.is_region();
        let membw_blocked = if matches.get_flag("region-scope") {
            Some("region_scope")
        } else if matches
            .get_one::<String>("concurrency")
            .and_then(|v| v.parse::<usize>().ok())
            .is_some_and(|n| n > 1)
        {
            Some("concurrency")
        } else {
            None
        };
        let redact = matches
            .try_get_one::<bool>("redact-command-line")
            .ok()
            .flatten()
            .copied()
            .unwrap_or(false);
        let labels = if redact {
            crate::redaction::labels(&labels)
        } else {
            labels
        };
        let mut metadata = ExportMetadata::new(
            labels,
            Measurements::new(energy, matches.get_flag("resource-usage"))
                .with_counters(counters)
                .with_topdown(topdown)
                .with_region(region)
                .with_membw(crate::membw::enabled(), membw_blocked),
        );
        if redact {
            metadata.command_line = metadata::redact_command_line(
                std::mem::take(&mut metadata.command_line),
                &crate::cli::build_command(),
            );
        }
        metadata.region_protocol = region.then_some(crate::region::PROTOCOL_VERSION);
        metadata.energy_backend = energy.and_then(Result::ok).map(|b| b.as_str());
        if matches.get_flag("gpu") {
            let info = crate::energy::gpu::probe();
            metadata.gpu = Some(metadata::GpuMetadata {
                backends: info.backends,
                devices: info.devices,
                unavailable_reason: info.unavailable_reason,
            });
        }
        let environment = &mut metadata.environment;
        environment.backends.energy = metadata.energy_backend.map(str::to_string);
        if matches!(
            metadata.measurements.counters,
            metadata::MeasurementStatus::Measured | metadata::MeasurementStatus::Partial
        ) {
            environment.backends.counters = if cfg!(target_os = "linux") {
                Some("perf_event_open".to_string())
            } else if cfg!(target_os = "macos") {
                Some("kperf".to_string())
            } else {
                None
            };
        }
        let setting = |name: &str| matches.try_get_one::<String>(name).ok().flatten().cloned();
        environment.settings = crate::environment::Settings {
            affinity: setting("affinity"),
            priority: setting("priority"),
            concurrency: setting("concurrency"),
        };
        let meta_request = crate::environment::parse_meta(
            matches
                .try_get_many::<String>("meta")
                .ok()
                .flatten()
                .into_iter()
                .flatten()
                .map(String::as_str),
        )?;
        metadata.meta = crate::environment::resolve_meta(
            &meta_request,
            !matches
                .try_get_one::<bool>("no-redact-meta")
                .ok()
                .flatten()
                .copied()
                .unwrap_or(false),
        );
        metadata.execution = execution;
        let mut export_manager = Self {
            exporters: vec![],
            time_unit,
            sort_order,
            metric,
            metadata,
            delta_table: matches.try_get_one::<bool>("delta-table").ok().flatten() == Some(&true),
            pareto: ParetoConfig::parse_with(
                matches
                    .try_get_one::<String>("pareto")
                    .ok()
                    .flatten()
                    .map(String::as_str),
                matches
                    .try_get_many::<String>("constraint")
                    .ok()
                    .flatten()
                    .into_iter()
                    .flatten()
                    .map(String::as_str),
                matches
                    .try_get_one::<String>("objective")
                    .ok()
                    .flatten()
                    .map(String::as_str),
                matches
                    .try_get_one::<String>("noise-threshold")
                    .ok()
                    .flatten()
                    .map(String::as_str),
                matches
                    .try_get_one::<bool>("pareto-significance")
                    .ok()
                    .flatten()
                    == Some(&true),
                matches
                    .try_get_one::<bool>("pareto-probability")
                    .ok()
                    .flatten()
                    == Some(&true),
            )
            .map_err(|e| anyhow::anyhow!("Invalid Pareto option: {e}"))?,
            redact,
        };

        if let Some(dir) = matches.try_get_one::<String>("evidence").ok().flatten() {
            export_manager.add_evidence(Path::new(dir))?;
        }

        if let Some(args) = matches.get_many::<String>("export") {
            for filename in args {
                let export_type = get_export_type_from_filename(filename);
                export_manager.add_exporter(export_type, filename)?;
            }
        }

        {
            let mut add_exporter = |flag, exporttype| -> Result<()> {
                if let Some(filename) = matches.get_one::<String>(flag) {
                    export_manager.add_exporter(exporttype, filename)?;
                }
                Ok(())
            };
            add_exporter("export-asciidoc", ExportType::Asciidoc)?;
            add_exporter("export-json", ExportType::Json)?;
            add_exporter("export-csv", ExportType::Csv)?;
            add_exporter("export-markdown", ExportType::Markdown)?;
            add_exporter("export-orgmode", ExportType::Orgmode)?;
            add_exporter("export-markdown-runs", ExportType::MarkdownRuns)?;
            add_exporter("export-orgmode-runs", ExportType::OrgmodeRuns)?;
            add_exporter("export-asciidoc-runs", ExportType::AsciidocRuns)?;
            add_exporter("export-html", ExportType::Html)?;
        }
        Ok(export_manager)
    }

    /// The environment of this run (`perfratio.environment`)
    pub fn environment(&self) -> &crate::environment::Environment {
        &self.metadata.environment
    }

    /// `--evidence DIR`: a JSON export that is written as an evidence bundle (#375). The
    /// directory is created now, so that a bad one fails before the benchmarks run.
    pub fn add_evidence(&mut self, dir: &Path) -> Result<()> {
        crate::evidence::prepare(dir)?;
        self.exporters.push(ExporterWithTarget {
            exporter: Box::new(JsonExporter {
                metadata: Some(self.metadata.clone()),
                ..Default::default()
            }),
            target: ExportTarget::Evidence(dir.to_path_buf()),
            append_delta_table: false,
            append_pareto: false,
        });
        Ok(())
    }

    /// Add an additional exporter to the ExportManager
    pub fn add_exporter(&mut self, export_type: ExportType, filename: &str) -> Result<()> {
        let exporter: Box<dyn Exporter> = match export_type {
            ExportType::Asciidoc => Box::<AsciidocExporter>::default(),
            ExportType::Csv => Box::new(CsvExporter {
                labels: self.metadata.labels.clone(),
            }),
            ExportType::Json => Box::new(JsonExporter {
                metadata: Some(self.metadata.clone()),
                ..Default::default()
            }),
            ExportType::Markdown => Box::<MarkdownExporter>::default(),
            ExportType::Orgmode => Box::<OrgmodeExporter>::default(),
            ExportType::MarkdownRuns => Box::<RunsExporter<MarkdownExporter>>::default(),
            ExportType::OrgmodeRuns => Box::<RunsExporter<OrgmodeExporter>>::default(),
            ExportType::AsciidocRuns => Box::<RunsExporter<AsciidocExporter>>::default(),
            ExportType::Html => Box::<HtmlExporter>::default(),
        };

        self.exporters.push(ExporterWithTarget {
            exporter,
            append_delta_table: self.delta_table && matches!(export_type, ExportType::Markdown),
            append_pareto: self.pareto.is_some() && matches!(export_type, ExportType::Markdown),
            target: if filename == "-" {
                ExportTarget::Stdout
            } else {
                // Fail early (before any benchmark runs) if the file can never be
                // written, but do not create or truncate it yet: an existing
                // export is only replaced once new results are available.
                check_export_target(filename)
                    .with_context(|| format!("Could not create export file '{filename}'"))?;
                ExportTarget::File(filename.to_string())
            },
        });

        Ok(())
    }

    /// Write the given results to all Exporters. The 'intermediate' flag specifies
    /// whether this is being called while still performing benchmarks, or if this
    /// is the final call after all benchmarks have been finished.
    ///
    /// Regular files are (re)written on every call, so that they are always up to
    /// date, even if a later benchmark fails. Stdout targets (`-`) and special
    /// files such as /dev/stdout or FIFOs are only written by the final call:
    /// writes to them accumulate instead of replacing each other.
    /// Hand the result of `--optimize` to the exporters that include it.
    pub fn set_optimize(&self, value: Option<serde_json::Value>) {
        let value = self.redact_value(value, &[]);
        for e in &self.exporters {
            e.exporter.set_optimize(value.as_ref());
        }
    }

    /// Hand the result of `--complexity` to the exporters that include it.
    pub fn set_complexity(&self, value: Option<serde_json::Value>) {
        let value = self.redact_value(value, &[]);
        for e in &self.exporters {
            e.exporter.set_complexity(value.as_ref());
        }
    }

    /// Hand the result of `--roofline` to the exporters that include it.
    pub fn set_roofline(&self, value: Option<serde_json::Value>) {
        let value = self.redact_value(value, &[]);
        for e in &self.exporters {
            e.exporter.set_roofline(value.as_ref());
        }
    }

    /// Hand the measured runner floor to the exporters that include it.
    pub fn set_calibration(&self, floor: Option<crate::calibration::Floor>) {
        for e in &self.exporters {
            e.exporter.set_calibration(floor.as_ref());
        }
    }

    /// Hand `perfratio.schedule` (mode, seed, realized order) to the exporters that include it.
    pub fn set_compare(&self, value: Option<serde_json::Value>) {
        for e in &self.exporters {
            e.exporter.set_compare(value.as_ref());
        }
    }

    /// Hand `perfratio.schedule` to the exporters that include it (see above).
    pub fn set_schedule(&self, value: Option<serde_json::Value>) {
        for e in &self.exporters {
            e.exporter.set_schedule(value.as_ref());
        }
    }

    /// With `--redact-command-line`, redact the commands named in `value` (`command` keys).
    /// `results` tells a `--command-name` from a command; other strings are taken as commands.
    pub fn redact_value(
        &self,
        value: Option<serde_json::Value>,
        results: &[BenchmarkResult],
    ) -> Option<serde_json::Value> {
        if !self.redact {
            return value;
        }
        let map = crate::redaction::CommandMap::new(results);
        value.map(|mut v| {
            map.redact_json(&mut v);
            v
        })
    }

    pub fn write_results(
        &self,
        results: &[BenchmarkResult],
        reference: Option<&BenchmarkResult>,
        intermediate: bool,
    ) -> Result<()> {
        // `--redact-command-line`: every exporter, and the Pareto analysis, sees the redacted
        // commands (and `command_hash`)
        let redacted;
        let redacted_reference;
        let (results, reference) = if self.redact {
            redacted = crate::redaction::results(results);
            redacted_reference = reference.map(crate::redaction::result);
            (redacted.as_slice(), redacted_reference.as_ref())
        } else {
            (results, reference)
        };
        // The tests and the bootstrap of '--pareto-significance' and '--pareto-probability'
        // run once, for the final export
        let intermediate_config = self
            .pareto
            .as_ref()
            .filter(|_| intermediate)
            .map(ParetoConfig::without_uncertainty);
        let analysis = self.pareto.as_ref().map(|config| {
            let used = intermediate_config.as_ref().unwrap_or(config);
            (config, pareto::analyze(used, results))
        });
        for e in &self.exporters {
            e.exporter
                .set_pareto(analysis.as_ref().map(|(config, a)| (*config, a)));
            let content = || {
                let mut bytes = e.exporter.serialize(
                    results,
                    reference,
                    self.time_unit,
                    self.sort_order,
                    self.metric,
                )?;
                if e.append_delta_table {
                    bytes.extend(crate::delta_table::markdown(results, reference).into_bytes());
                }
                if let (true, Some((config, a))) = (e.append_pareto, &analysis) {
                    bytes.extend(pareto::markdown(config, a, results).into_bytes());
                }
                Ok::<_, anyhow::Error>(bytes)
            };

            match e.target {
                ExportTarget::File(ref filename) => {
                    if !(intermediate && is_special_file(Path::new(filename))) {
                        write_to_file(filename, &content()?)?;
                    }
                }
                ExportTarget::Evidence(ref dir) => {
                    if !intermediate {
                        crate::evidence::write(dir, &content()?)?;
                    }
                }
                ExportTarget::Stdout => {
                    if !intermediate {
                        println!();
                        let content = String::from_utf8(content()?)
                            .context("Export produced invalid UTF-8")?;
                        println!("{content}");
                    }
                }
            }
        }
        Ok(())
    }
}

/// Check that `filename` can later be written by `write_to_file`: its parent
/// directory must exist and it must not be a directory itself.
fn check_export_target(filename: &str) -> std::io::Result<()> {
    let path = Path::new(filename);
    if path.is_dir() {
        return Err(std::io::Error::other("is a directory"));
    }
    let dir = parent_dir(path);
    if !dir.is_dir() {
        return Err(std::io::Error::new(
            std::io::ErrorKind::NotFound,
            "No such file or directory",
        ));
    }
    Ok(())
}

/// True if `path` exists and (after following symlinks) is neither a regular
/// file nor a directory, e.g. a character device, FIFO or socket.
fn is_special_file(path: &Path) -> bool {
    fs::metadata(path).is_ok_and(|m| !m.is_file() && !m.is_dir())
}

fn parent_dir(path: &Path) -> PathBuf {
    match path.parent() {
        Some(p) if !p.as_os_str().is_empty() => p.to_path_buf(),
        _ => PathBuf::from("."),
    }
}

/// Atomically replace `filename` with `content`: write to a temporary file in
/// the same directory, then rename it over the target. Readers never observe a
/// truncated or partially written export, an existing file is left untouched
/// if writing fails, and a symlink at `filename` is replaced instead of its
/// target being overwritten.
pub fn write_to_file(filename: &str, content: &[u8]) -> Result<()> {
    let path = Path::new(filename);

    // Devices, FIFOs and other special files (e.g. /dev/stdout, /dev/null or
    // a `>(…)` process substitution) can't be replaced by a rename: write to
    // them directly. Only regular files (or new paths) are replaced atomically.
    if is_special_file(path) {
        return OpenOptions::new()
            .write(true)
            .open(path)
            .and_then(|mut file| file.write_all(content))
            .with_context(|| format!("Failed to export results to '{filename}'"));
    }

    let file_name = path
        .file_name()
        .with_context(|| format!("Invalid export file name '{filename}'"))?;
    let mut tmp_name = OsStr::new(".").to_os_string();
    tmp_name.push(file_name);
    tmp_name.push(format!(".perfratio-tmp-{}", std::process::id()));
    let tmp_path = parent_dir(path).join(tmp_name);

    let write_tmp = || -> std::io::Result<()> {
        let mut file = OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&tmp_path)?;
        file.write_all(content)?;
        file.sync_all()?;
        fs::rename(&tmp_path, path)
    };

    write_tmp()
        .inspect_err(|_| {
            let _ = fs::remove_file(&tmp_path);
        })
        .with_context(|| format!("Failed to export results to '{filename}'"))
}

#[cfg(feature = "cli")]
/// Determine the export-type from the file extension. Defaults to JSON.
fn get_export_type_from_filename(filename: &str) -> ExportType {
    match Path::new(filename)
        .extension()
        .and_then(OsStr::to_str)
        .map(|s| s.to_ascii_lowercase())
        .as_deref()
    {
        Some("adoc" | "asciidoc") => ExportType::Asciidoc,
        Some("csv") => ExportType::Csv,
        Some("md" | "markdown") => ExportType::Markdown,
        Some("org") => ExportType::Orgmode,
        Some("html" | "htm") => ExportType::Html,
        _ => ExportType::Json,
    }
}
