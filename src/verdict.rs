//! `--verdict-json FILE`: a compact, machine-readable verdict of a `--compare` run, for agents
//! and scripts that decide "improved, regressed or trade-off" without parsing terminal text
//! (#386, `docs/specs/verdict-json.md`).
//!
//! The document has its own version (`verdictVersion`) and is independent of the
//! `schemaVersion` of the measurement export. It is built from a [`Comparison`] and the
//! budget report of `--budget`; no measurement happens here.

use serde::Serialize;

use crate::benchmark::benchmark_result::BenchmarkResult;
use crate::budget::{Evaluation, Report};
use crate::compare::{Comparison, Delta};
use crate::metric::Metric;
use crate::pareto::{self, Direction};
use crate::stats::dist::t_critical;
use crate::stats::effect::{tost_p_value, welch};
use crate::stats::settings::StatSettings;
use crate::stats::significance::MIN_EFFECT;

/// Version of the verdict document. Additive changes raise the minor number.
pub const VERDICT_VERSION: &str = "1.1";

/// Outcome of one metric of one command
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Assessment {
    /// Significantly better, beyond the noise threshold
    Improved,
    /// Significantly worse, beyond the noise threshold
    Regressed,
    /// The change is below the noise threshold
    Unchanged,
    /// Within `--equivalence-margin` (TOST)
    Equivalent,
    /// No difference is established and neither is equivalence; more runs are needed
    Inconclusive,
    /// No data on one side; see `reason`
    NotEvaluated,
}

/// Outcome of a command, or of the whole comparison
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Overall {
    Improved,
    Regressed,
    /// At least one metric improved and at least one regressed
    TradeOff,
    Unchanged,
    Inconclusive,
    NotEvaluated,
}

impl Overall {
    fn combine(assessments: impl IntoIterator<Item = Assessment>) -> Self {
        let (mut better, mut worse, mut flat, mut open) = (false, false, false, false);
        for a in assessments {
            match a {
                Assessment::Improved => better = true,
                Assessment::Regressed => worse = true,
                Assessment::Unchanged | Assessment::Equivalent => flat = true,
                Assessment::Inconclusive => open = true,
                Assessment::NotEvaluated => {}
            }
        }
        match (better, worse) {
            (true, true) => Overall::TradeOff,
            (true, false) => Overall::Improved,
            (false, true) => Overall::Regressed,
            _ if open => Overall::Inconclusive,
            _ if flat => Overall::Unchanged,
            _ => Overall::NotEvaluated,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Serialize)]
pub struct Runs {
    pub baseline: usize,
    pub current: usize,
}

/// One metric of one command
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct MetricVerdict {
    pub metric: String,
    pub direction: Direction,
    pub assessment: Assessment,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub baseline: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub current: Option<f64>,
    /// `current / baseline - 1` of the estimator (0.05 = 5% higher)
    #[serde(skip_serializing_if = "Option::is_none")]
    pub change: Option<f64>,
    /// Interval of `change` at `settings.confidence_level`
    #[serde(skip_serializing_if = "Option::is_none")]
    pub ci_low: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub ci_high: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub p_value: Option<f64>,
    /// p-value of the equivalence test, with `--equivalence-margin` and the mean
    #[serde(skip_serializing_if = "Option::is_none")]
    pub equivalence_p_value: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub runs: Option<Runs>,
    /// Why the assessment is `inconclusive` or `not_evaluated`
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reason: Option<&'static str>,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct CommandVerdict {
    pub command: String,
    pub verdict: Overall,
    pub metrics: Vec<MetricVerdict>,
    /// The budgets of `--budget` that apply to this command
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub budgets: Vec<Evaluation>,
}

/// Result of the budgets of `--budget` / `--fail-if-regressed`
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Gate {
    /// `pass`, `fail` or `not_evaluated`
    pub verdict: &'static str,
    /// Budgets that fail the gate (the exit code 3 condition)
    pub failures: usize,
    pub on_unavailable: crate::budget::OnUnavailable,
    /// Budgets of commands that are not in the comparison (absolute budgets of new commands)
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub other_budgets: Vec<Evaluation>,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Settings {
    pub estimator: String,
    pub confidence_level: f64,
    pub significance_level: f64,
    /// Fraction; the floor below which a change is `unchanged` (default 0.01)
    pub noise_threshold: f64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub equivalence_margin: Option<f64>,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Tool {
    pub name: &'static str,
    pub version: &'static str,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize)]
pub struct Summary {
    pub improved: usize,
    pub regressed: usize,
    pub trade_off: usize,
    pub unchanged: usize,
    pub inconclusive: usize,
    pub not_evaluated: usize,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Document {
    /// First key, as `schemaVersion` of the export
    #[serde(rename = "verdictVersion")]
    pub verdict_version: &'static str,
    pub tool: Tool,
    /// Identifies this run; differs between runs, so a reader can tell a stale file from a
    /// fresh one (new in 1.1, #22)
    pub run_id: String,
    /// Start of the run, RFC 3339 in UTC (new in 1.1, #22)
    pub started_at: String,
    /// The `--compare` baseline as given (path), as in 1.0; only its file name with
    /// `--redact-command-line`
    pub baseline: String,
    /// File name of the `--compare` baseline, without its directory (new in 1.1)
    pub baseline_file: String,
    pub settings: Settings,
    /// Worst-case combination over the commands: `trade_off` if any metric improved and any
    /// regressed (in the same or in different commands)
    pub verdict: Overall,
    pub summary: Summary,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub gate: Option<Gate>,
    pub commands: Vec<CommandVerdict>,
    /// Commands without a baseline
    pub new: Vec<String>,
    /// Baseline commands that were not benchmarked
    pub removed: Vec<String>,
}

/// Metrics assessed when both sides have data (a custom metric when both sides have it)
fn metrics_of(delta: &Delta<'_>) -> Vec<Metric> {
    let mut metrics = vec![
        Metric::Wall,
        Metric::Cpu,
        Metric::Memory,
        Metric::Energy,
        Metric::Instructions,
        Metric::Cycles,
    ];
    let names = |r: &BenchmarkResult| -> Vec<String> {
        r.custom_metrics_summary
            .as_ref()
            .map(|m| m.keys().cloned().collect())
            .unwrap_or_default()
    };
    let current = names(delta.current);
    for name in names(delta.baseline) {
        if current.contains(&name) {
            metrics.push(Metric::custom(&name));
        }
    }
    metrics
}

fn assess_metric(
    delta: &Delta<'_>,
    metric: Metric,
    settings: &StatSettings,
) -> Option<MetricVerdict> {
    let (base, cur) = (delta.baseline, delta.current);
    let estimator = settings.estimator;
    let b = base.primary_center_with(metric, estimator);
    let c = cur.primary_center_with(metric, estimator);
    let direction = pareto::direction(metric);
    let mut out = MetricVerdict {
        metric: metric.name().to_string(),
        direction,
        assessment: Assessment::NotEvaluated,
        baseline: b,
        current: c,
        change: None,
        ci_low: None,
        ci_high: None,
        p_value: None,
        equivalence_p_value: None,
        runs: None,
        reason: None,
    };
    let (b, c) = match (b, c) {
        (None, None) => return None,
        (Some(b), Some(c)) if b.is_finite() && c.is_finite() => (b, c),
        (None, _) => {
            out.reason = Some("unavailable_in_baseline");
            return Some(out);
        }
        (_, None) => {
            out.reason = Some("unavailable_in_current");
            return Some(out);
        }
        _ => {
            out.reason = Some("not_finite");
            return Some(out);
        }
    };
    if b <= 0.0 {
        out.reason = Some("baseline_not_positive");
        return Some(out);
    }
    let change = c / b - 1.0;
    out.change = Some(change);

    let samples = (base.primary_samples(metric), cur.primary_samples(metric));
    let (a_s, b_s) = match &samples {
        (Some(a), Some(b)) => (a.as_slice(), b.as_slice()),
        _ => (&[][..], &[][..]),
    };
    out.runs = Some(Runs {
        baseline: a_s.len(),
        current: b_s.len(),
    });
    // The wall time keeps the p-value of `--compare` (it accounts for `--subtract`)
    out.p_value = if metric == Metric::Wall {
        delta.p_value
    } else {
        crate::compare::samples_p_value(a_s, b_s)
    };
    if a_s.len() >= 3 && b_s.len() >= 3 {
        if settings.estimator.is_mean() {
            if let Some(w) = welch(a_s, b_s) {
                let half = t_critical(settings.confidence_level, w.df) * w.se;
                out.ci_low = Some((w.difference - half) / b);
                out.ci_high = Some((w.difference + half) / b);
                if let Some(margin) = settings.equivalence_margin {
                    out.equivalence_p_value = Some(tost_p_value(&w, margin * b));
                }
            }
        } else if let Some((lo, hi)) =
            crate::stats::deep::difference_confidence_interval(a_s, b_s, settings)
        {
            out.ci_low = Some(lo / b);
            out.ci_high = Some(hi / b);
        }
    }

    let Some(p) = out.p_value else {
        out.assessment = Assessment::Inconclusive;
        out.reason = Some(if a_s.is_empty() || b_s.is_empty() {
            "no_samples"
        } else {
            "too_few_runs"
        });
        return Some(out);
    };
    let significant = p < settings.significance_level;
    let floor = settings.noise_threshold.unwrap_or(MIN_EFFECT);
    let worse = match direction {
        Direction::LowerIsBetter => change > 0.0,
        Direction::HigherIsBetter => change < 0.0,
    };
    // An interval that lies inside the noise floor shows "no change worth reporting" even
    // when the test is not significant (identical commands)
    let inside_floor = out
        .ci_low
        .zip(out.ci_high)
        .is_some_and(|(lo, hi)| lo > -floor && hi < floor);
    out.assessment = if out
        .equivalence_p_value
        .is_some_and(|e| e < settings.significance_level)
    {
        Assessment::Equivalent
    } else if change.abs() < floor
        && (settings.noise_threshold.is_some() || significant || inside_floor)
    {
        Assessment::Unchanged
    } else if significant {
        if worse {
            Assessment::Regressed
        } else {
            Assessment::Improved
        }
    } else {
        out.reason = Some("not_significant");
        Assessment::Inconclusive
    };
    Some(out)
}

/// Identity of one run of perfratio: what lets a reader tell this verdict from an older file.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RunIdentity {
    pub run_id: String,
    pub started_at: String,
}

impl RunIdentity {
    /// A new identity, started now. The id is the time in nanoseconds, the process id and a
    /// counter, in hex: unique per run on a host, not a secret and not a UUID.
    pub fn now() -> Self {
        use std::sync::atomic::{AtomicU32, Ordering};
        static COUNTER: AtomicU32 = AtomicU32::new(0);
        let elapsed = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default();
        RunIdentity {
            run_id: format!(
                "{:x}-{:x}-{:x}",
                elapsed.as_nanos(),
                std::process::id(),
                COUNTER.fetch_add(1, Ordering::Relaxed)
            ),
            started_at: crate::export::metadata::format_rfc3339_utc(elapsed.as_secs()),
        }
    }
}

/// Build the document with a new [`RunIdentity`]. `budgets` is the report of `--budget`, if any.
pub fn build(
    comparison: &Comparison<'_>,
    budgets: Option<&Report>,
    baseline_path: &str,
    settings: &StatSettings,
) -> Document {
    build_with(
        RunIdentity::now(),
        comparison,
        budgets,
        baseline_path,
        false,
        settings,
    )
}

/// Build the document for a run that started with `identity`. With `redact_baseline`
/// (`--redact-command-line`) `baseline` holds the file name instead of the path.
pub fn build_with(
    identity: RunIdentity,
    comparison: &Comparison<'_>,
    budgets: Option<&Report>,
    baseline_path: &str,
    redact_baseline: bool,
    settings: &StatSettings,
) -> Document {
    let baseline_file = std::path::Path::new(baseline_path)
        .file_name()
        .map_or_else(|| baseline_path.to_string(), |n| n.to_string_lossy().into());
    let mut commands = Vec::with_capacity(comparison.deltas.len());
    for delta in &comparison.deltas {
        let metrics: Vec<MetricVerdict> = metrics_of(delta)
            .into_iter()
            .filter_map(|m| assess_metric(delta, m, settings))
            .collect();
        commands.push(CommandVerdict {
            command: delta.name.to_string(),
            verdict: Overall::combine(metrics.iter().map(|m| m.assessment)),
            metrics,
            budgets: budgets
                .map(|r| {
                    r.budgets
                        .iter()
                        .filter(|e| e.command == delta.name)
                        .cloned()
                        .collect()
                })
                .unwrap_or_default(),
        });
    }
    let overall = Overall::combine(
        commands
            .iter()
            .flat_map(|c| c.metrics.iter().map(|m| m.assessment)),
    );
    let mut summary = Summary::default();
    for c in &commands {
        match c.verdict {
            Overall::Improved => summary.improved += 1,
            Overall::Regressed => summary.regressed += 1,
            Overall::TradeOff => summary.trade_off += 1,
            Overall::Unchanged => summary.unchanged += 1,
            Overall::Inconclusive => summary.inconclusive += 1,
            Overall::NotEvaluated => summary.not_evaluated += 1,
        }
    }
    let gate = budgets.map(|r| Gate {
        verdict: r.verdict,
        failures: r.failures(),
        on_unavailable: r.on_unavailable,
        other_budgets: r
            .budgets
            .iter()
            .filter(|e| !comparison.deltas.iter().any(|d| d.name == e.command))
            .cloned()
            .collect(),
    });
    let mut document = Document {
        verdict_version: VERDICT_VERSION,
        tool: Tool {
            name: "perfratio",
            version: env!("CARGO_PKG_VERSION"),
        },
        run_id: identity.run_id,
        started_at: identity.started_at,
        baseline: if redact_baseline {
            baseline_file.clone()
        } else {
            baseline_path.to_string()
        },
        baseline_file,
        settings: Settings {
            estimator: settings.estimator.name(),
            confidence_level: settings.confidence_level,
            significance_level: settings.significance_level,
            noise_threshold: settings.noise_threshold.unwrap_or(MIN_EFFECT),
            equivalence_margin: settings.equivalence_margin,
        },
        verdict: overall,
        summary,
        gate,
        commands,
        new: comparison.new.iter().map(|s| s.to_string()).collect(),
        removed: comparison.removed.iter().map(|s| s.to_string()).collect(),
    };
    if redact_baseline {
        // The commands are redacted as in the JSON export; a command that is not in the
        // comparison (`new`, `removed`) is taken as a command, not as a `--command-name`
        let map = crate::redaction::CommandMap::new(
            comparison
                .deltas
                .iter()
                .flat_map(|d| [d.current, d.baseline]),
        );
        for c in &mut document.commands {
            c.command = map.apply(&c.command);
            c.budgets
                .iter_mut()
                .for_each(|b| b.command = map.apply(&b.command));
        }
        if let Some(gate) = document.gate.as_mut() {
            gate.other_budgets
                .iter_mut()
                .for_each(|b| b.command = map.apply(&b.command));
        }
        for name in document.new.iter_mut().chain(document.removed.iter_mut()) {
            *name = map.apply(name);
        }
    }
    document
}

/// Options whose files perfratio reads: the verdict path must not be one of them.
pub const INPUT_FLAGS: &[&str] = &[
    "compare",
    "import-json",
    "budget-file",
    "parameter-file",
    "verify-evidence",
];

/// Options whose files perfratio writes: the verdict path must not be one of them either.
pub const OUTPUT_FLAGS: &[&str] = &[
    "export",
    "export-asciidoc",
    "export-asciidoc-runs",
    "export-csv",
    "export-diff-markdown",
    "export-html",
    "export-json",
    "export-markdown",
    "export-markdown-runs",
    "export-orgmode",
    "export-orgmode-runs",
    "evidence",
];

/// A path made absolute and free of `.` and `..`, with symlinks resolved as far as the path
/// exists: the whole path if it does, else its parent directory plus the file name.
fn resolved(path: &std::path::Path) -> std::path::PathBuf {
    use std::path::{Component, PathBuf};
    if let Ok(real) = std::fs::canonicalize(path) {
        return real;
    }
    let absolute = std::path::absolute(path).unwrap_or_else(|_| path.to_path_buf());
    let mut normalized = PathBuf::new();
    for component in absolute.components() {
        match component {
            Component::CurDir => {}
            Component::ParentDir => {
                normalized.pop();
            }
            other => normalized.push(other.as_os_str()),
        }
    }
    match (normalized.parent(), normalized.file_name()) {
        (Some(parent), Some(name)) => std::fs::canonicalize(parent)
            .map(|p| p.join(name))
            .unwrap_or(normalized),
        _ => normalized,
    }
}

/// Whether two paths are the same file: the same device and inode on Unix (so hard links and
/// symlinks count), the same canonical path elsewhere, and for a path that doesn't exist yet
/// the same normalized path.
fn same_file(a: &std::path::Path, b: &std::path::Path) -> bool {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        if let (Ok(ma), Ok(mb)) = (std::fs::metadata(a), std::fs::metadata(b)) {
            return ma.dev() == mb.dev() && ma.ino() == mb.ino();
        }
    }
    resolved(a) == resolved(b)
}

/// Refuse a `--verdict-json` path that is also an input or an export of the same run, before
/// anything is removed or measured: [`remove_stale`] would delete the baseline, and the final
/// write would overwrite it. `"-"` (stdout) is not a file.
pub fn check_no_overlap(
    verdict: &str,
    named: impl IntoIterator<Item = (&'static str, String)>,
) -> anyhow::Result<()> {
    let verdict_path = std::path::Path::new(verdict);
    for (flag, other) in named {
        if other != "-" && same_file(verdict_path, std::path::Path::new(&other)) {
            anyhow::bail!(
                "'--verdict-json {verdict}' is the same file as '--{flag} {other}'; \
                 choose a different path for the verdict"
            );
        }
    }
    Ok(())
}

/// Remove the verdict file of an earlier run before measuring, so that a run that fails
/// before writing its verdict doesn't leave the old one for a consumer to read (#22 L6).
/// A regular file, or a symlink (the link itself is removed, never its target), is removed.
/// A missing path is fine. A directory or a special file is left alone: the final write
/// reports it.
pub fn remove_stale(path: &str) -> anyhow::Result<()> {
    use anyhow::Context;
    let path = std::path::Path::new(path);
    match std::fs::symlink_metadata(path) {
        Ok(meta) if meta.is_file() || meta.file_type().is_symlink() => std::fs::remove_file(path)
            .with_context(|| {
                format!(
                    "Could not remove the old verdict file '{}'; remove it or choose another path",
                    path.display()
                )
            }),
        Ok(_) => Ok(()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(e).with_context(|| format!("Could not inspect '{}'", path.display())),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use Assessment::*;

    #[test]
    fn combining_assessments() {
        assert_eq!(Overall::combine([Improved, Unchanged]), Overall::Improved);
        assert_eq!(Overall::combine([Regressed, Unchanged]), Overall::Regressed);
        assert_eq!(Overall::combine([Improved, Regressed]), Overall::TradeOff);
        assert_eq!(
            Overall::combine([Improved, Inconclusive]),
            Overall::Improved
        );
        assert_eq!(
            Overall::combine([Unchanged, Inconclusive]),
            Overall::Inconclusive
        );
        assert_eq!(
            Overall::combine([Unchanged, Equivalent]),
            Overall::Unchanged
        );
        assert_eq!(Overall::combine([NotEvaluated]), Overall::NotEvaluated);
        assert_eq!(Overall::combine([]), Overall::NotEvaluated);
    }
}
