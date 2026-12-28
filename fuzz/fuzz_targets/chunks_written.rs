#![no_main]
#[path = "../../crates/branchyard-wire/tests/properties/mod.rs"]
mod properties;

libfuzzer_sys::fuzz_target!(|data: &[u8]| properties::must_hold("chunks_written", "fuzzed", data));
