//! Bounded proofs of the two numbers that frame a body, for
//! [Kani](https://model-checking.github.io/kani/): for every input up to the
//! stated length, no overflow, no panic, and the value of a reading written
//! here without the crate's. Each bound is past the longest number that fits
//! `u64`, so the refusal of one that does not fit is inside it. How to run
//! them: docs/ci-gates.md, "Fuzzing".

use crate::body::{chunk_size, number};

/// The longest `u64` in hexadecimal is 16 digits, in decimal 20.
const HEX: usize = 18;
const DECIMAL: usize = 21;
/// A size line: room for 17 digits, a blank, `;` and a byte.
const LINE: usize = 20;

fn digit(byte: u8, radix: u128) -> Option<u128> {
    let value = match byte {
        b'0'..=b'9' => byte - b'0',
        b'a'..=b'z' => byte - b'a' + 10,
        b'A'..=b'Z' => byte - b'A' + 10,
        _ => return None,
    };
    (u128::from(value) < radix).then_some(u128::from(value))
}

/// 21 digits of either radix fit `u128`, so nothing here overflows.
fn naive(digits: &[u8], radix: u128) -> Option<u64> {
    let mut value = 0;
    let mut i = 0;
    while i < digits.len() {
        value = value * radix + digit(digits[i], radix)?;
        i += 1;
    }
    if digits.is_empty() || value > u128::from(u64::MAX) {
        return None;
    }
    Some(value as u64)
}

fn any_slice<const N: usize>(bytes: &[u8; N]) -> &[u8] {
    let length: usize = kani::any();
    kani::assume(length <= N);
    &bytes[..length]
}

#[kani::proof]
#[kani::unwind(19)]
fn a_hexadecimal_number_is_its_digits() {
    let bytes: [u8; HEX] = kani::any();
    let digits = any_slice(&bytes);
    assert!(number(digits, 16) == naive(digits, 16));
    kani::cover!(number(digits, 16) == Some(u64::MAX));
}

/// `Content-Length`.
#[kani::proof]
#[kani::unwind(22)]
fn a_decimal_number_is_its_digits() {
    let bytes: [u8; DECIMAL] = kani::any();
    let digits = any_slice(&bytes);
    assert!(number(digits, 10) == naive(digits, 10));
    kani::cover!(number(digits, 10) == Some(u64::MAX));
}

/// `parse_chunk_size`, before a refusal is worded.
#[kani::proof]
#[kani::unwind(21)]
fn a_chunk_size_line_is_a_number_blanks_and_an_extension() {
    let bytes: [u8; LINE] = kani::any();
    let line = any_slice(&bytes);
    let mut end = 0;
    while end < line.len() && line[end] != b';' {
        end += 1;
    }
    let mut control = false;
    let mut i = 0;
    while i < line.len() {
        control |= (line[i] < 0x20 && line[i] != b'\t') || line[i] == 0x7f;
        i += 1;
    }
    while end > 0 && (line[end - 1] == b' ' || line[end - 1] == b'\t') {
        end -= 1;
    }
    let expected = match control {
        true => None,
        false => naive(&line[..end], 16),
    };
    assert!(chunk_size(line) == expected);
    kani::cover!(chunk_size(line) == Some(u64::MAX) && line.len() == LINE);
}
