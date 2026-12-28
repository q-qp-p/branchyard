//! The properties of `properties/mod.rs` on seeded random bytes, on the
//! messages of the crate's corpus and on the fuzzers' committed inputs.

#![allow(clippy::panic, clippy::unwrap_used)] // tests: a panic is the failure report

use std::path::Path;

use branchyard_support::rng::SplitMix64;
use branchyard_wire::corpus;

mod properties;

use properties::{must_hold, ALL};

/// Seeded cases per property in one run: about a second in all, unoptimised.
const CASES: u64 = 40_000;
const SEED: u64 = 0x6279_2d77_6972_6521;

/// Bytes that mean something to a parser, half the time.
const TELLING: &[u8] = b"\r\n\r\n00159afF;:,/?#@[]% \t\"\\\x00\x0b\x7f\xc2\xa0\x85\xff";

fn random(rng: &mut SplitMix64) -> Vec<u8> {
    let longest = [8, 32, 128][rng.below(3) as usize];
    (0..rng.below(longest))
        .map(|_| match rng.below(2) {
            0 => TELLING[rng.below(TELLING.len() as u64) as usize],
            _ => rng.below(256) as u8,
        })
        .collect()
}

/// Whole messages for the properties that take one: the choices that come
/// before the message in the property's input, and the messages.
fn messages(name: &str) -> Vec<(&'static [u8], Vec<u8>)> {
    let chunked = || {
        let valid = corpus::CHUNKED_VALID.iter().map(|(_, wire, _)| *wire);
        let malformed = corpus::CHUNKED_MALFORMED.iter().map(|(_, wire)| *wire);
        valid.chain(malformed).map(<[u8]>::to_vec).collect()
    };
    let requests = || {
        let valid = corpus::requests_valid().into_iter().map(|m| m.1);
        let malformed = corpus::requests_malformed().into_iter().map(|m| m.1);
        valid.chain(malformed).collect()
    };
    let responses = || {
        let valid = corpus::responses_valid().into_iter().map(|m| m.1);
        let malformed = corpus::responses_malformed().into_iter().map(|m| m.1);
        valid.chain(malformed).collect()
    };
    let cases: Vec<(&[u8], Vec<Vec<u8>>)> = match name {
        "chunked" => vec![(&[0; 8], chunked())],
        "head" => vec![(&[0, 0, 3, 0], requests()), (&[0, 0, 3, 0], responses())],
        "framing" => vec![(&[0; 3], requests()), (&[0; 3], responses())],
        "message" => vec![
            (&[0; 5], requests()),
            // The third choice says that it is a response.
            (&[0, 0, 1, 0, 0], responses()),
        ],
        _ => Vec::new(),
    };
    cases
        .into_iter()
        .flat_map(|(choices, wires)| wires.into_iter().map(move |wire| (choices, wire)))
        .collect()
}

fn check(name: &str) {
    for (choices, wire) in messages(name) {
        must_hold(name, "a corpus message", &[choices, &wire].concat());
    }
    let kept = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../fuzz/corpus")
        .join(name);
    let mut files: Vec<_> = std::fs::read_dir(&kept)
        .unwrap_or_else(|e| panic!("{}: {e}", kept.display()))
        .map(|entry| entry.unwrap().path())
        .collect();
    files.sort();
    assert!(!files.is_empty(), "{} is empty", kept.display());
    for file in files {
        must_hold(
            name,
            &file.display().to_string(),
            &std::fs::read(&file).unwrap(),
        );
    }
    for case in 0..CASES {
        let seed = SEED ^ (case << 32);
        let data = random(&mut SplitMix64::new(seed));
        must_hold(name, &format!("seed {seed:#x}"), &data);
    }
}

macro_rules! properties {
    ($($name:ident)+) => {
        $(#[test] fn $name() { check(stringify!($name)); })+

        #[test]
        fn every_property_is_checked() {
            let named: Vec<&str> = ALL.iter().map(|(name, _)| *name).collect();
            assert_eq!(named, [$(stringify!($name)),+]);
        }
    };
}

properties! {
    chunk_size chunked chunks_written head framing message head_written url userinfo
}
