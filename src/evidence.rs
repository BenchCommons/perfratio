//! Evidence bundle (`--evidence DIR`, `--verify-evidence DIR`): one directory with the
//! results of a run and everything needed to audit them, protected by SHA-256 hashes.
//! See `docs/specs/evidence-bundle.md` (#375, #446).

use std::collections::BTreeSet;
use std::fs::{self, File, OpenOptions};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::sync::Mutex;

use anyhow::{bail, Context, Result};
use serde::{Deserialize, Serialize};
use serde_json::{json, Map, Value};

use crate::util::sanitize::escape_control_chars;
use crate::validation::{sha256_hex, Sha256};

/// Largest `manifest.json` that `--verify-evidence` reads
pub const MAX_MANIFEST_BYTES: u64 = 1024 * 1024;

/// Name of the format in `manifest.json` (`format`)
pub const FORMAT: &str = "perfratio-evidence";
/// Version of the bundle format, independent of the JSON export `schemaVersion`.
/// A change of the major number is breaking.
pub const FORMAT_VERSION: &str = "1.0";
/// The manifest, written last; it lists every other file
pub const MANIFEST: &str = "manifest.json";
/// Files every bundle contains, in the order of the manifest
pub const REQUIRED_FILES: [&str; 7] = [
    "calibration.json",
    "command.json",
    "environment.json",
    "quality.json",
    "results.json",
    "samples.jsonl",
    "validation.json",
];

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct FileEntry {
    /// File name inside the bundle (no directories)
    pub path: String,
    /// SHA-256 of the file content, 64 lowercase hex digits
    pub sha256: String,
    pub bytes: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct Manifest {
    pub format: String,
    pub format_version: String,
    pub perfratio_version: String,
    /// `schemaVersion` of `results.json`
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub results_schema_version: Option<String>,
    /// Start of the run (`perfratio.started_at` of `results.json`)
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub created_at: Option<String>,
    pub files: Vec<FileEntry>,
}

fn pretty(value: &Value) -> Vec<u8> {
    let mut bytes = serde_json::to_vec_pretty(value).unwrap_or_default();
    bytes.push(b'\n');
    bytes
}

/// `{ "available": false }` or `{ "available": true, "data": ... }`
fn section(data: Option<Value>) -> Value {
    match data {
        Some(data) => json!({ "available": true, "data": data }),
        None => json!({ "available": false }),
    }
}

/// One line per result and run: `command_index`, `run` and every per-run series of the
/// result (`times` as `time`, `user_times`, `exit_codes`, ...)
fn samples_jsonl(results: &[Value]) -> Vec<u8> {
    let mut out = Vec::new();
    for (index, result) in results.iter().enumerate() {
        let Some(times) = result.get("times").and_then(Value::as_array) else {
            continue;
        };
        let series: Vec<(&str, &Vec<Value>)> = result
            .as_object()
            .into_iter()
            .flatten()
            .filter_map(|(key, value)| {
                let array = value.as_array()?;
                (array.len() == times.len()
                    && array.iter().all(|v| !v.is_object() && !v.is_array()))
                .then_some((key.as_str(), array))
            })
            .collect();
        for run in 0..times.len() {
            let mut line = Map::new();
            line.insert("command_index".into(), json!(index));
            line.insert("run".into(), json!(run));
            for (key, array) in &series {
                let name = if *key == "times" { "time" } else { key };
                line.insert(name.to_string(), array[run].clone());
            }
            out.extend(serde_json::to_vec(&Value::Object(line)).unwrap_or_default());
            out.push(b'\n');
        }
    }
    out
}

/// All files of a bundle for the JSON export `results_json`, without the manifest
pub fn bundle_files(results_json: &[u8]) -> Result<Vec<(&'static str, Vec<u8>)>> {
    let document: Value =
        serde_json::from_slice(results_json).context("The JSON export is not valid JSON")?;
    let meta = document.get("perfratio");
    let results: &[Value] = document
        .get("results")
        .and_then(Value::as_array)
        .map_or(&[], Vec::as_slice);
    let per_result = |key: &str| -> Option<Value> {
        let entries: Vec<Value> = results
            .iter()
            .enumerate()
            .filter_map(|(index, result)| {
                let data = result.get(key)?;
                Some(json!({
                    "command_index": index,
                    "command": result.get("command"),
                    key: data,
                }))
            })
            .collect();
        (!entries.is_empty()).then_some(Value::Array(entries))
    };
    let field = |name: &str| meta.and_then(|m| m.get(name)).cloned();

    let environment = json!({
        "environment": field("environment"),
        "environment_fingerprint": field("environment_fingerprint"),
        "system": field("system"),
        "measurements": field("measurements"),
        "execution": field("execution"),
        "statistics": field("statistics"),
        "meta": field("meta"),
    });
    let command = json!({
        "argv": field("command_line"),
        "perfratio_version": field("version"),
        "started_at": field("started_at"),
        "labels": field("labels"),
    });
    Ok(vec![
        ("calibration.json", pretty(&section(field("calibration")))),
        ("command.json", pretty(&command)),
        ("environment.json", pretty(&environment)),
        ("quality.json", pretty(&section(per_result("quality")))),
        ("results.json", results_json.to_vec()),
        ("samples.jsonl", samples_jsonl(results)),
        (
            "validation.json",
            pretty(&section(per_result("validation"))),
        ),
    ])
}

/// Fail before the benchmarks run if `dir` cannot receive a bundle: it must be absent or an
/// empty directory (not a symlink). Nothing is created at `dir` itself: the bundle is staged
/// beside it and published by one rename (#446). Missing parents are created, and a staging
/// directory is created and removed as a probe, so an unwritable location fails now.
pub fn prepare(dir: &Path) -> Result<()> {
    check_not_cwd_or_mountpoint(dir)?;
    check_destination(dir)?;
    let dir = absolute(dir)?;
    let probe = Staging::create(&dir).with_context(|| {
        format!(
            "Could not create a staging directory beside the evidence directory '{}'",
            dir.display()
        )
    })?;
    drop(probe);
    Ok(())
}

fn check_destination(dir: &Path) -> Result<()> {
    if let Ok(meta) = fs::symlink_metadata(dir) {
        if meta.file_type().is_symlink() {
            bail!("'{}' is a symbolic link", dir.display());
        }
        if !meta.is_dir() {
            bail!("'{}' exists and is not a directory", dir.display());
        }
        if fs::read_dir(dir)?.next().is_some() {
            bail!(
                "The evidence directory '{}' is not empty: perfratio never overwrites a bundle",
                dir.display()
            );
        }
    }
    Ok(())
}

/// Publication replaces `dir` by a rename, which would swap the inode of the working directory
/// (or of a directory above it) and cannot replace a mountpoint. Refuse both before measuring.
fn check_not_cwd_or_mountpoint(dir: &Path) -> Result<()> {
    // An absent destination is created by the rename: it is neither the cwd nor a mountpoint.
    let Ok(canonical) = dir.canonicalize() else {
        return Ok(());
    };
    if let Ok(cwd) = std::env::current_dir().and_then(|c| c.canonicalize()) {
        if cwd.starts_with(&canonical) {
            bail!(
                "The evidence directory '{}' is the current working directory or one of its \
                 ancestors: publishing the bundle would replace it. Give a new or empty \
                 directory that does not contain the working directory",
                dir.display()
            );
        }
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        if let Some(parent) = canonical.parent() {
            if fs::metadata(&canonical)?.dev() != fs::metadata(parent)?.dev() {
                bail!(
                    "The evidence directory '{}' is a mountpoint: it cannot be replaced by \
                     the staged bundle. Give a directory inside it, or a path that is not a \
                     mountpoint",
                    dir.display()
                );
            }
        }
    }
    Ok(())
}

/// `dir` with a file name and an existing parent (created if missing), so a sibling can be named
fn absolute(dir: &Path) -> Result<PathBuf> {
    let full = if dir.exists() {
        dir.canonicalize()?
    } else {
        std::path::absolute(dir)?
    };
    if full.file_name().is_none() {
        bail!("'{}' is not a usable evidence directory", dir.display());
    }
    if let Some(parent) = full.parent() {
        fs::create_dir_all(parent)
            .with_context(|| format!("Could not create the directory '{}'", parent.display()))?;
    }
    Ok(full)
}

/// Staging directories of this process that a Ctrl-C must remove
static STAGING: Mutex<Vec<PathBuf>> = Mutex::new(Vec::new());

fn cleanup_registered(registry: &Mutex<Vec<PathBuf>>) {
    let paths = match registry.lock() {
        Ok(mut guard) => std::mem::take(&mut *guard),
        Err(poisoned) => std::mem::take(&mut *poisoned.into_inner()),
    };
    for path in paths {
        let _ = fs::remove_dir_all(path);
    }
}

/// Remove the staging directories still in progress. Called by the Ctrl-C handler before it
/// exits the process, where no destructor runs.
pub fn cleanup_staging() {
    cleanup_registered(&STAGING);
}

/// A private directory `<dir>.perfratio-staging-<pid>` beside the destination, removed on drop
/// unless published
struct Staging {
    path: PathBuf,
    armed: bool,
}

impl Staging {
    /// `mkdir` fails if the path exists (also a planted symlink), so it is never reused
    fn create(dir: &Path) -> std::io::Result<Self> {
        let mut name = dir
            .file_name()
            .ok_or_else(|| std::io::Error::other("invalid directory name"))?
            .to_os_string();
        name.push(format!(".perfratio-staging-{}", std::process::id()));
        let path = dir.with_file_name(name);
        let mut builder = fs::DirBuilder::new();
        #[cfg(unix)]
        std::os::unix::fs::DirBuilderExt::mode(&mut builder, 0o700);
        builder.create(&path)?;
        if let Ok(mut registry) = STAGING.lock() {
            registry.push(path.clone());
        }
        Ok(Self { path, armed: true })
    }

    fn forget(&mut self) {
        self.armed = false;
        if let Ok(mut registry) = STAGING.lock() {
            registry.retain(|p| p != &self.path);
        }
    }

    /// Rename the staging directory to `dir`, which is absent or an empty directory
    fn publish(&mut self, dir: &Path) -> std::io::Result<()> {
        // POSIX `rename` replaces an empty directory atomically and fails if it is not empty.
        // Windows refuses an existing destination: remove the empty directory (`remove_dir`
        // fails if it has content) right before the rename.
        #[cfg(windows)]
        if dir.is_dir() {
            fs::remove_dir(dir)?;
        }
        fs::rename(&self.path, dir)?;
        self.forget();
        Ok(())
    }
}

impl Drop for Staging {
    fn drop(&mut self) {
        if self.armed {
            let _ = fs::remove_dir_all(&self.path);
            self.forget();
        }
    }
}

/// Write the bundle for the JSON export `results_json` to `dir`: all files go to a staging
/// directory beside it, `--verify-evidence` runs on the staging directory, and only then it is
/// renamed to `dir`. On any error or Ctrl-C neither `dir` nor the staging directory is left.
pub fn write(dir: &Path, results_json: &[u8]) -> Result<()> {
    write_with(dir, results_json, &|_, _| Ok(()))
}

/// `write` with `step(staging, n)` called after the `n`-th file (the manifest is the last)
fn write_with(
    dir: &Path,
    results_json: &[u8],
    step: &dyn Fn(&Path, usize) -> Result<()>,
) -> Result<()> {
    let files = bundle_files(results_json)?;
    let document: Value = serde_json::from_slice(results_json)?;
    check_destination(dir)?;
    let dir = absolute(dir)?;
    let mut staging = Staging::create(&dir).with_context(|| {
        format!(
            "Could not create a staging directory beside '{}'",
            dir.display()
        )
    })?;
    let stage = staging.path.clone();

    let mut entries = Vec::new();
    for (n, (name, content)) in files.iter().enumerate() {
        write_new(&stage.join(name), content)
            .with_context(|| format!("Could not write '{}'", stage.join(name).display()))?;
        entries.push(FileEntry {
            path: (*name).to_string(),
            sha256: sha256_hex(content),
            bytes: content.len() as u64,
        });
        step(&stage, n + 1)?;
    }
    let manifest = Manifest {
        format: FORMAT.to_string(),
        format_version: FORMAT_VERSION.to_string(),
        perfratio_version: env!("CARGO_PKG_VERSION").to_string(),
        results_schema_version: document
            .get("schemaVersion")
            .and_then(Value::as_str)
            .map(str::to_string),
        created_at: document
            .pointer("/perfratio/started_at")
            .and_then(Value::as_str)
            .map(str::to_string),
        files: entries,
    };
    let mut bytes = serde_json::to_vec_pretty(&manifest)?;
    bytes.push(b'\n');
    write_new(&stage.join(MANIFEST), &bytes)
        .with_context(|| format!("Could not write '{}'", stage.join(MANIFEST).display()))?;
    step(&stage, files.len() + 1)?;

    let report = verify(&stage);
    if !report.is_ok() {
        bail!(
            "The evidence bundle failed its own verification, nothing was published: {}",
            report.problems.join("; ")
        );
    }
    staging.publish(&dir).with_context(|| {
        format!(
            "Could not publish the evidence bundle to '{}' (it must be absent or an empty directory)",
            dir.display()
        )
    })
}

/// Write `content` to `path` atomically: into a temporary file in the same directory
/// (`create_new`, never following a symlink), then `rename` it to the final name. A symlink
/// planted at `path` is replaced, not followed, and a failed write leaves no partial file.
fn write_new(path: &Path, content: &[u8]) -> std::io::Result<()> {
    let file_name = path
        .file_name()
        .ok_or_else(|| std::io::Error::other("invalid file name"))?;
    let mut tmp_name = std::ffi::OsString::from(".");
    tmp_name.push(file_name);
    tmp_name.push(format!(".perfratio-tmp-{}", std::process::id()));
    let tmp_path = path.with_file_name(tmp_name);

    let write_tmp = || -> std::io::Result<()> {
        let mut options = OpenOptions::new();
        options.write(true).create_new(true);
        nofollow(&mut options);
        let mut file = options.open(&tmp_path)?;
        file.write_all(content)?;
        file.sync_all()?;
        drop(file);
        fs::rename(&tmp_path, path)
    };
    write_tmp().inspect_err(|_| {
        let _ = fs::remove_file(&tmp_path);
    })
}

#[cfg(unix)]
fn nofollow(options: &mut OpenOptions) {
    use std::os::unix::fs::OpenOptionsExt;
    options.custom_flags(libc::O_NOFOLLOW);
}

#[cfg(not(unix))]
fn nofollow(_options: &mut OpenOptions) {}

/// Open `path` for reading without following a symlink (on Unix) and return the handle with
/// the metadata of the opened file, which must be a regular file
fn open_regular(path: &Path) -> std::io::Result<(File, u64)> {
    #[cfg(not(unix))]
    if fs::symlink_metadata(path)?.file_type().is_symlink() {
        return Err(std::io::Error::other("is a symbolic link"));
    }
    let mut options = OpenOptions::new();
    options.read(true);
    nofollow(&mut options);
    // O_NONBLOCK: opening a FIFO must not wait for a writer. The type is checked on the
    // handle below, and regular files never block, so the flag can stay set
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK);
    }
    let file = options.open(path)?;
    let meta = file.metadata()?;
    if !meta.is_file() {
        return Err(std::io::Error::other("not a regular file"));
    }
    Ok((file, meta.len()))
}

/// Outcome of `--verify-evidence`
#[derive(Debug, Default)]
pub struct Verification {
    /// Files whose hash and size match the manifest
    pub verified: Vec<String>,
    /// Everything that is wrong; empty if the bundle is intact
    pub problems: Vec<String>,
    /// SHA-256 of `manifest.json`, to pin a bundle
    pub manifest_sha256: Option<String>,
}

impl Verification {
    pub fn is_ok(&self) -> bool {
        self.problems.is_empty()
    }
}

/// A manifest path is a plain file name: no directories, no `..`
fn is_plain_name(name: &str) -> bool {
    !name.is_empty()
        && name != "."
        && name != ".."
        && !name.contains(['/', '\\', ':'])
        && !name.chars().any(char::is_control)
        && name != MANIFEST
        && !is_windows_device_name(name)
}

/// `CON`, `PRN`, `AUX`, `NUL`, `CONIN$`, `CONOUT$`, `COM1`-`COM9`, `LPT1`-`LPT9` and the
/// superscript forms `COM¹²³`, `LPT¹²³`, with or without an extension, in any case.
/// Windows treats them as devices, and bundles are portable.
fn is_windows_device_name(name: &str) -> bool {
    let stem = name.split('.').next().unwrap_or(name);
    // Windows also ignores trailing spaces in the stem ("NUL .txt")
    let stem = stem.trim_end_matches(' ').to_ascii_uppercase();
    if matches!(
        stem.as_str(),
        "CON" | "PRN" | "AUX" | "NUL" | "CONIN$" | "CONOUT$"
    ) {
        return true;
    }
    let mut chars = stem.chars();
    let prefix: String = chars.by_ref().take(3).collect();
    matches!(prefix.as_str(), "COM" | "LPT")
        && matches!(
            chars.next(),
            Some('1'..='9' | '\u{b9}' | '\u{b2}' | '\u{b3}')
        )
        && chars.next().is_none()
}

fn read_manifest(path: &Path) -> std::io::Result<Vec<u8>> {
    let (file, len) = open_regular(path)?;
    if len > MAX_MANIFEST_BYTES {
        return Err(std::io::Error::other(format!(
            "larger than {MAX_MANIFEST_BYTES} bytes"
        )));
    }
    let mut raw = Vec::new();
    file.take(MAX_MANIFEST_BYTES + 1).read_to_end(&mut raw)?;
    if raw.len() as u64 > MAX_MANIFEST_BYTES {
        return Err(std::io::Error::other(format!(
            "larger than {MAX_MANIFEST_BYTES} bytes"
        )));
    }
    Ok(raw)
}

/// Size and SHA-256 of an open file, reading at most `limit + 1` bytes
fn hash_stream(file: File, limit: u64) -> std::io::Result<(u64, String)> {
    let mut reader = file.take(limit.saturating_add(1));
    let mut hasher = Sha256::default();
    let mut buf = [0u8; 64 * 1024];
    let mut size = 0u64;
    loop {
        let n = reader.read(&mut buf)?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
        size += n as u64;
    }
    Ok((size, hasher.finish_hex()))
}

/// Check every file of the bundle in `dir` against its manifest
///
/// The bundle is untrusted: every text in the report that comes from it is escaped.
pub fn verify(dir: &Path) -> Verification {
    let mut out = verify_raw(dir);
    for text in out.verified.iter_mut().chain(out.problems.iter_mut()) {
        if let std::borrow::Cow::Owned(escaped) = escape_control_chars(text) {
            *text = escaped;
        }
    }
    out.problems.sort();
    out
}

fn verify_raw(dir: &Path) -> Verification {
    let mut out = Verification::default();
    let manifest_path = dir.join(MANIFEST);
    let raw = match read_manifest(&manifest_path) {
        Ok(raw) => raw,
        Err(e) => {
            out.problems
                .push(format!("cannot read '{}': {e}", manifest_path.display()));
            return out;
        }
    };
    out.manifest_sha256 = Some(sha256_hex(&raw));
    let manifest: Manifest = match serde_json::from_slice(&raw) {
        Ok(manifest) => manifest,
        Err(e) => {
            out.problems.push(format!("{MANIFEST} is invalid: {e}"));
            return out;
        }
    };
    if manifest.format != FORMAT {
        out.problems.push(format!(
            "{MANIFEST}: format is '{}', expected '{FORMAT}'",
            manifest.format
        ));
        return out;
    }
    let major = |v: &str| v.split('.').next().map(str::to_string);
    if major(&manifest.format_version) != major(FORMAT_VERSION) {
        out.problems.push(format!(
            "{MANIFEST}: unsupported format_version '{}' (this perfratio reads {FORMAT_VERSION})",
            manifest.format_version
        ));
        return out;
    }

    let mut listed = BTreeSet::new();
    for entry in &manifest.files {
        if !is_plain_name(&entry.path) {
            out.problems
                .push(format!("{MANIFEST}: invalid file name '{}'", entry.path));
            continue;
        }
        if !listed.insert(entry.path.clone()) {
            out.problems
                .push(format!("{MANIFEST}: '{}' is listed twice", entry.path));
            continue;
        }
        let path = dir.join(&entry.path);
        let (file, len) = match open_regular(&path) {
            Ok(opened) => opened,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                out.problems.push(format!("'{}' is missing", entry.path));
                continue;
            }
            Err(e) => {
                out.problems
                    .push(format!("cannot read '{}': {e}", entry.path));
                continue;
            }
        };
        if len != entry.bytes {
            out.problems.push(format!(
                "'{}' has {len} bytes, the manifest says {}",
                entry.path, entry.bytes
            ));
            continue;
        }
        match hash_stream(file, entry.bytes) {
            Ok((size, hash)) => {
                if size != entry.bytes {
                    out.problems.push(format!(
                        "'{}' has {size} bytes, the manifest says {}",
                        entry.path, entry.bytes
                    ));
                } else if hash != entry.sha256 {
                    out.problems
                        .push(format!("'{}' does not match its sha256", entry.path));
                } else {
                    out.verified.push(entry.path.clone());
                }
            }
            Err(e) => out
                .problems
                .push(format!("cannot read '{}': {e}", entry.path)),
        }
    }
    for required in REQUIRED_FILES {
        if !listed.contains(required) {
            out.problems.push(format!(
                "{MANIFEST} does not list the required '{required}'"
            ));
        }
    }
    match fs::read_dir(dir) {
        Ok(entries) => {
            for entry in entries.flatten() {
                let name = entry.file_name().to_string_lossy().into_owned();
                if name != MANIFEST && !listed.contains(&name) {
                    out.problems
                        .push(format!("'{name}' is not listed in {MANIFEST}"));
                }
            }
        }
        Err(e) => out.problems.push(format!("cannot read the directory: {e}")),
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    const DOC: &[u8] = br#"{"results":[{"command":"a","times":[0.1]}]}"#;

    fn leftovers(root: &Path) -> Vec<String> {
        fs::read_dir(root)
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .collect()
    }

    #[test]
    fn prepare_creates_nothing_at_the_destination() {
        let root = tempfile::tempdir().unwrap();
        let dir = root.path().join("a").join("bundle");
        prepare(&dir).unwrap();
        assert!(!dir.exists());
        assert!(leftovers(&root.path().join("a")).is_empty());
    }

    #[test]
    fn prepare_refuses_the_cwd_and_its_ancestors() {
        // the test process cwd is the crate root: it is itself, and its parent is an ancestor
        let cwd = std::env::current_dir().unwrap();
        for dir in [
            cwd.clone(),
            cwd.join("."),
            cwd.parent().unwrap().to_path_buf(),
        ] {
            let err = prepare(&dir).unwrap_err().to_string();
            assert!(err.contains("current working directory"), "{err}");
        }
    }

    #[test]
    fn prepare_accepts_an_empty_directory_that_is_not_an_ancestor_of_the_cwd() {
        let root = tempfile::tempdir().unwrap();
        let dir = root.path().join("empty");
        fs::create_dir(&dir).unwrap();
        prepare(&dir).unwrap();
        assert!(dir.exists());
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn prepare_refuses_a_mountpoint() {
        // /dev/shm is a tmpfs mounted below /dev; it is empty only by luck, so skip otherwise
        let shm = Path::new("/dev/shm");
        if !shm.is_dir() || fs::read_dir(shm).map_or(true, |mut d| d.next().is_some()) {
            return;
        }
        let err = prepare(shm).unwrap_err().to_string();
        assert!(err.contains("mountpoint"), "{err}");
    }

    #[test]
    fn success_publishes_a_verified_private_bundle() {
        let root = tempfile::tempdir().unwrap();
        let dir = root.path().join("bundle");
        write(&dir, DOC).unwrap();
        assert!(verify(&dir).is_ok());
        assert_eq!(leftovers(root.path()), ["bundle"]);
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = fs::metadata(&dir).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o700);
        }
    }

    #[test]
    fn an_empty_destination_is_replaced_and_a_full_one_refused() {
        let root = tempfile::tempdir().unwrap();
        let dir = root.path().join("bundle");
        fs::create_dir(&dir).unwrap();
        write(&dir, DOC).unwrap();
        assert!(verify(&dir).is_ok());

        let full = root.path().join("full");
        fs::create_dir(&full).unwrap();
        fs::write(full.join("keep"), "x").unwrap();
        assert!(write(&full, DOC).is_err());
        assert_eq!(fs::read_to_string(full.join("keep")).unwrap(), "x");
        assert_eq!(leftovers(&full), ["keep"]);
        assert!(!leftovers(root.path()).iter().any(|n| n.contains("staging")));
    }

    #[test]
    fn a_failure_midway_leaves_neither_destination_nor_staging() {
        let root = tempfile::tempdir().unwrap();
        let dir = root.path().join("bundle");
        let fail = |_: &Path, n: usize| -> Result<()> {
            if n == 3 {
                bail!("injected");
            }
            Ok(())
        };
        let err = write_with(&dir, DOC, &fail).unwrap_err();
        assert!(err.to_string().contains("injected"));
        assert!(leftovers(root.path()).is_empty());
    }

    #[test]
    fn a_bundle_that_fails_verification_is_not_published() {
        let root = tempfile::tempdir().unwrap();
        let dir = root.path().join("bundle");
        let tamper = |stage: &Path, n: usize| -> Result<()> {
            if n == 8 {
                fs::write(stage.join("results.json"), "tampered")?;
            }
            Ok(())
        };
        let err = write_with(&dir, DOC, &tamper).unwrap_err();
        assert!(err.to_string().contains("nothing was published"), "{err}");
        assert!(leftovers(root.path()).is_empty());
    }

    #[test]
    fn a_planted_staging_path_is_neither_followed_nor_removed() {
        let root = tempfile::tempdir().unwrap();
        let dir = root.path().join("bundle");
        let staging = root
            .path()
            .join(format!("bundle.perfratio-staging-{}", std::process::id()));
        fs::write(&staging, "mine").unwrap();
        assert!(write(&dir, DOC).is_err());
        assert_eq!(fs::read_to_string(&staging).unwrap(), "mine");
        assert!(!dir.exists());
    }

    #[test]
    fn a_ctrl_c_cleanup_removes_registered_staging() {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("s");
        fs::create_dir(&path).unwrap();
        fs::write(path.join("f"), "x").unwrap();
        let registry = Mutex::new(vec![path.clone()]);
        cleanup_registered(&registry);
        assert!(!path.exists());
    }

    #[test]
    fn samples_have_one_line_per_run() {
        let results = vec![json!({
            "command": "a",
            "times": [0.1, 0.2],
            "user_times": [0.01, 0.02],
            "exit_codes": [0, 0],
            "mean": 0.15,
        })];
        let text = String::from_utf8(samples_jsonl(&results)).unwrap();
        let lines: Vec<Value> = text
            .lines()
            .map(|l| serde_json::from_str(l).unwrap())
            .collect();
        assert_eq!(lines.len(), 2);
        assert_eq!(lines[1]["run"], 1);
        assert_eq!(lines[1]["time"], 0.2);
        assert_eq!(lines[1]["user_times"], 0.02);
        assert!(lines[0].get("mean").is_none());
    }

    #[test]
    fn plain_names_only() {
        assert!(is_plain_name("results.json"));
        for ok in ["COM0", "COM10", "LPT", "console.txt", "xcon", "a.con"] {
            assert!(is_plain_name(ok), "{ok}");
        }
        for bad in [
            "",
            "..",
            "a/b",
            "..\\x",
            "C:x",
            "a\0b",
            "a\x1b[2Jb",
            "a\nb",
            "a\u{9b}b",
            MANIFEST,
            "CON",
            "nul",
            "Aux.txt",
            "prn.tar.gz",
            "COM1",
            "com9.json",
            "LPT3",
            "NUL .txt",
            "COM\u{b9}",
            "com\u{b2}.txt",
            "LPT\u{b3}",
            "lpt\u{b9}.log",
            "CONIN$",
            "conout$.txt",
        ] {
            assert!(!is_plain_name(bad), "{bad}");
        }
        for ok in [
            "COM",
            "COM10",
            "COM\u{b9}x",
            "CONIN",
            "CONOUT$x",
            "LPT0\u{b9}",
        ] {
            assert!(!is_windows_device_name(ok), "{ok}");
        }
    }
}
