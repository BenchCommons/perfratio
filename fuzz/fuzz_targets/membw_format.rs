#![no_main]
//! Feeds arbitrary text to the parser of `format/<term>` files of the uncore IMC PMU
//! (`config:0-7`). A returned range must fit a 64-bit `config`; anything else is a bug.

use libfuzzer_sys::fuzz_target;

fuzz_target!(|data: &str| {
    if let Some((low, high)) = perfratio::membw::parse_format(data) {
        assert!(low <= high && high <= 63);
    }
});
