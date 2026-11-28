#![no_main]
//! Feeds arbitrary text to the `/proc/<pid>/numa_maps` parser. Panics are bugs.

use libfuzzer_sys::fuzz_target;

fuzz_target!(|data: &str| {
    let _ = perfratio::membw::parse_numa_maps(data);
    let _ = perfratio::membw::parse_numa_maps_checked(data);
});
