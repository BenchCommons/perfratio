#![no_main]
//! Feeds arbitrary bytes to the collector plugin reply reader and validators (`hello` and
//! `metrics`). Errors are expected; panics are bugs.

use libfuzzer_sys::fuzz_target;

fuzz_target!(|data: &[u8]| {
    let mut reader = data;
    while let Ok(Some(line)) = perfratio::collector::read_line_limited(&mut reader) {
        let declared = match perfratio::collector::parse_hello(&line) {
            Ok((_, metrics)) => metrics,
            Err(_) => Vec::new(),
        };
        let _ = perfratio::collector::parse_metrics(&line, &declared);
    }
    if let Ok(text) = std::str::from_utf8(data) {
        let _ = perfratio::collector::parse_hello(text);
        let _ = perfratio::collector::parse_metrics(text, &[]);
    }
});
