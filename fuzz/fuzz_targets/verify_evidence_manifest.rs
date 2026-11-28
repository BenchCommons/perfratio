#![no_main]
//! Feeds arbitrary bytes as the `manifest.json` of an evidence bundle to `--verify-evidence`.
//! Problems are expected; panics and hangs are bugs.

use libfuzzer_sys::fuzz_target;

fuzz_target!(|data: &[u8]| {
    let dir = tempfile::tempdir().expect("temp dir");
    std::fs::write(dir.path().join(perfratio::evidence::MANIFEST), data).expect("write manifest");
    let _ = perfratio::evidence::verify(dir.path());
});
