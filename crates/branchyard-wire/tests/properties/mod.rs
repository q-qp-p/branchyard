//! What must hold of the wire codec for every input, each as a function
//! from bytes to `Ok` or the reason it does not hold.
//!
//! Two callers run these same functions: `tests/every_input.rs`, on seeded
//! random bytes in every test run, and the fuzz targets in `fuzz/`, on the
//! bytes a coverage-guided fuzzer picks (docs/ci-gates.md, "Fuzzing").
//!
//! The oracles here are written from RFC 9112, over the whole message in
//! memory and with no code from the crate, so that a mistake is unlikely to
//! be made twice. Where the codec is documented to be narrower or wider than
//! the RFC, the oracle says so in a comment.

use std::io::{self, BufReader, Cursor, Read};

use branchyard_wire::*;

pub type Outcome = Result<(), String>;
pub type Property = fn(&[u8]) -> Outcome;

/// Every property, with the name of its fuzz target and of its directory
/// under `fuzz/corpus/`.
pub const ALL: &[(&str, Property)] = &[
    ("chunk_size", chunk_size_is_a_plain_hex_number),
    ("chunked", a_chunked_body_has_one_reading),
    ("chunks_written", chunks_written_read_back),
    ("head", a_head_ends_at_its_first_blank_line),
    ("framing", a_message_is_framed_one_way),
    ("message", a_message_takes_its_own_bytes),
    ("head_written", a_head_written_reads_back),
    ("url", a_url_accepted_reads_back_as_itself),
    ("userinfo", a_password_is_never_shown),
];

/// Panics, with the reason and the input, when the property called `name`
/// does not hold for `data`; `what` says where the input came from.
pub fn must_hold(name: &str, what: &str, data: &[u8]) {
    let found = ALL.iter().find(|(named, _)| *named == name);
    let outcome = found.map(|(_, property)| property(data));
    let shown = data.escape_ascii();
    assert_eq!(outcome, Some(Ok(())), "{name}, {what}: {shown}");
}

macro_rules! ensure {
    ($holds:expr, $($why:tt)+) => {
        if !$holds {
            return Err(format!($($why)+));
        }
    };
}

/// The bytes a case is built from. Past their end every choice is zero, so
/// any slice is a complete case.
struct Input<'a>(&'a [u8]);

impl<'a> Input<'a> {
    fn byte(&mut self) -> u8 {
        match self.0.split_first() {
            Some((first, rest)) => {
                self.0 = rest;
                *first
            }
            None => 0,
        }
    }

    fn below(&mut self, n: usize) -> usize {
        usize::from(self.byte()) % n
    }

    fn pick<T: Copy>(&mut self, from: &[T]) -> T {
        from[self.below(from.len())]
    }

    fn take(&mut self, n: usize) -> &'a [u8] {
        let (taken, rest) = self.0.split_at(n.min(self.0.len()));
        self.0 = rest;
        taken
    }

    /// Bytes from `fragments`, literal bytes and long runs, until the input
    /// ends or there are `most`. A run is how a case reaches a limit of thousands of bytes from
    /// a few bytes of input.
    fn message(&mut self, fragments: &[&[u8]], most: usize) -> Vec<u8> {
        let mut out = Vec::new();
        while !self.0.is_empty() && out.len() < most {
            let choice = usize::from(self.byte());
            match choice {
                0..=31 => out.push(self.byte()),
                32..=35 => {
                    let near = self.pick(&[16, 256, 4096, 8192]);
                    let length = near + self.below(16) - 8;
                    let byte = self.byte();
                    out.extend(std::iter::repeat_n(byte, length));
                }
                _ => out.extend_from_slice(fragments[choice % fragments.len()]),
            }
        }
        out
    }

    /// Half the time the input's own bytes, so that a real message is a
    /// case; otherwise one built by [`Input::message`].
    fn wire(&mut self, fragments: &[&[u8]], most: usize) -> Vec<u8> {
        match self.byte() % 2 {
            0 => self.take(usize::MAX).to_vec(),
            _ => self.message(fragments, most),
        }
    }
}

/// A transport that hands over `wire` in the pieces `schedule` says, with
/// reads that are interrupted, or time out, in between.
struct Arrival<'a> {
    wire: &'a [u8],
    schedule: &'a [u8],
    turn: usize,
    timeouts: bool,
    /// The last read failed, so this one must not: a caller that retries
    /// always gets somewhere.
    failed: bool,
}

impl<'a> Arrival<'a> {
    fn new(wire: &'a [u8], schedule: &'a [u8], timeouts: bool) -> Self {
        Arrival {
            wire,
            schedule,
            turn: 0,
            timeouts,
            failed: false,
        }
    }
}

impl Read for Arrival<'_> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let step = match self.schedule.is_empty() {
            true => 1,
            false => self.schedule[self.turn % self.schedule.len()],
        };
        self.turn += 1;
        if !self.failed && step >= 0xe0 {
            self.failed = true;
            return Err(match self.timeouts && step >= 0xf0 {
                true => io::ErrorKind::WouldBlock,
                false => io::ErrorKind::Interrupted,
            }
            .into());
        }
        self.failed = false;
        let n = usize::from(step % 32 + 1)
            .min(buf.len())
            .min(self.wire.len());
        buf[..n].copy_from_slice(&self.wire[..n]);
        self.wire = &self.wire[n..];
        Ok(n)
    }
}

/// Whether a caller that waits may read again after this.
fn try_again(error: &io::Error) -> bool {
    matches!(
        error.kind(),
        io::ErrorKind::Interrupted | io::ErrorKind::WouldBlock
    )
}

/// All that `reader` gives in reads of the sizes in `sizes`, and how it
/// ended.
fn drain(reader: &mut impl Read, sizes: &[u8]) -> (Vec<u8>, Result<(), WireError>) {
    let mut out = Vec::new();
    let mut buf = [0u8; 256];
    for turn in 0.. {
        let size = match sizes.is_empty() {
            true => buf.len(),
            false => usize::from(sizes[turn % sizes.len()]) + 1,
        };
        match reader.read(&mut buf[..size]) {
            Ok(0) => break,
            Ok(n) => out.extend_from_slice(&buf[..n]),
            Err(error) if try_again(&error) => {}
            Err(error) => return (out, Err(error.into())),
        }
    }
    (out, Ok(()))
}

fn is_blank(byte: u8) -> bool {
    byte == b' ' || byte == b'\t'
}

fn trim_blanks(mut text: &[u8]) -> &[u8] {
    while let Some((first, rest)) = text.split_first() {
        if !is_blank(*first) {
            break;
        }
        text = rest;
    }
    while let Some((last, rest)) = text.split_last() {
        if !is_blank(*last) {
            break;
        }
        text = rest;
    }
    text
}

/// RFC 9110 section 5.6.2.
fn is_token(text: &[u8]) -> bool {
    !text.is_empty()
        && text.iter().all(|b| {
            matches!(b, b'0'..=b'9' | b'a'..=b'z' | b'A'..=b'Z')
                || matches!(
                    b,
                    b'!' | b'#'
                        | b'$'
                        | b'%'
                        | b'&'
                        | b'\''
                        | b'*'
                        | b'+'
                        | b'-'
                        | b'.'
                        | b'^'
                        | b'_'
                        | b'`'
                        | b'|'
                        | b'~'
                )
        })
}

/// The number a chunk-size line (without its CRLF) says.
///
/// Wider than the grammar in two documented ways: blanks may follow the
/// size with no extension after them (old servers pad it), and the text of
/// an extension is not looked at beyond refusing control bytes.
fn naive_chunk_size(line: &[u8]) -> Option<u64> {
    for byte in line {
        if (*byte < 0x20 && *byte != b'\t') || *byte == 0x7f {
            return None;
        }
    }
    let mut size = Vec::new();
    for byte in line {
        if *byte == b';' {
            break;
        }
        size.push(*byte);
    }
    while size.last().is_some_and(|b| is_blank(*b)) {
        size.pop();
    }
    if size.is_empty() {
        return None;
    }
    let mut value: u128 = 0;
    for byte in size {
        let digit = match byte {
            b'0'..=b'9' => byte - b'0',
            b'a'..=b'f' => byte - b'a' + 10,
            b'A'..=b'F' => byte - b'A' + 10,
            _ => return None,
        };
        value = value * 16 + u128::from(digit);
        if value > u128::from(u64::MAX) {
            return None;
        }
    }
    u64::try_from(value).ok()
}

const SIZE_FRAGMENTS: &[&[u8]] = &[
    b"0",
    b"1",
    b"5",
    b"a",
    b"F",
    b"ffff",
    b"FFFFFFFFFFFFFFFF",
    b"10000000000000000",
    b" ",
    b"\t",
    b";",
    b"+",
    b"-",
    b"0x",
    b"g",
    b"\r",
    b"_",
];

/// `parse_chunk_size` is a plain hexadecimal number, and nothing else is.
pub fn chunk_size_is_a_plain_hex_number(data: &[u8]) -> Outcome {
    let line = Input(data).wire(SIZE_FRAGMENTS, 64);
    let (got, expected) = (parse_chunk_size(&line), naive_chunk_size(&line));
    ensure!(
        got.as_ref().ok() == expected.as_ref(),
        "{line:?} is {expected:?}, read as {got:?}"
    );
    Ok(())
}

/// One line that ends CRLF and is at most `max` bytes with it: its text and
/// where the next begins.
fn naive_line(wire: &[u8], at: usize, max: usize) -> Option<(&[u8], usize)> {
    let end = at + wire[at..].iter().position(|b| *b == b'\n')?;
    let next = end + 1;
    if next - at > max || end == at || wire[end - 1] != b'\r' {
        return None;
    }
    Some((&wire[at..end - 1], next))
}

/// RFC 9112 section 7.1, over a whole message: the decoded body and how much
/// of `wire` it took. The limits are the codec's: 4096 bytes for a size line,
/// `cap` for a chunk, 8 KiB for a trailer line, 64 KiB for all of them.
fn naive_chunked(wire: &[u8], cap: u64) -> Option<(Vec<u8>, usize)> {
    let mut body = Vec::new();
    let mut at = 0;
    loop {
        let (line, next) = naive_line(wire, at, 4096)?;
        let size = naive_chunk_size(line)?;
        if size > cap {
            return None;
        }
        at = next;
        if size == 0 {
            break;
        }
        let end = at + usize::try_from(size).ok()?;
        body.extend_from_slice(wire.get(at..end)?);
        if wire.get(end..end + 2)? != b"\r\n" {
            return None;
        }
        at = end + 2;
    }
    let trailers = at;
    loop {
        let (line, next) = naive_line(wire, at, 8192)?;
        if line.is_empty() {
            return Some((body, next));
        }
        let colon = line.iter().position(|b| *b == b':')?;
        if next - trailers > 65536 || !is_token(&line[..colon]) {
            return None;
        }
        at = next;
    }
}

const CHUNKED_FRAGMENTS: &[&[u8]] = &[
    b"\r\n",
    b"\r\n",
    b"0\r\n\r\n",
    b"0\r\n",
    b"1\r\nx\r\n",
    b"5\r\nhello\r\n",
    b"a",
    b"3",
    b"10",
    b";ext",
    b";a=\"b\"",
    b" ",
    b"\n",
    b"\r",
    b"X-T: 1\r\n",
    b"X-T",
    b":",
    b"FFFFFFFFFFFFFFFF",
    b"10000000000",
];

/// A body whose lines are about as long as they may be, some over, and as
/// many as may be, or one more.
fn long_lines(input: &mut Input<'_>) -> Vec<u8> {
    let lines = input.pick(&[1, 7, 8]);
    let extra = input.pick(&["", "X:\r\n"]);
    let mut near = |limit: usize| "x".repeat(limit - 6 + input.pick(&[2, 2, 2, 2, 1, 3]));
    let mut out = format!("0;{}\r\n", near(4096));
    for _ in 0..lines {
        out.push_str(&format!("X:{}\r\n", near(8192)));
    }
    out.push_str(extra);
    out.push_str("\r\n");
    out.into_bytes()
}

/// A chunked body decodes to what the RFC says or is refused, whatever
/// pieces it arrives in and whatever sizes it is read in; what follows it is
/// left alone; and no proper prefix of it is a body.
pub fn a_chunked_body_has_one_reading(data: &[u8]) -> Outcome {
    let mut input = Input(data);
    let capacity = input.below(64) + 1;
    let steps = input.below(8);
    let schedule = input.take(steps);
    let reads = input.below(8);
    let sizes = input.take(reads);
    let cut = usize::from(input.byte()) << 8 | usize::from(input.byte());
    let cap = input.pick(&[MAX_CHUNK, 1 << 40, 5, 4]);
    let wire = match input.byte() {
        // Rare: each is 64 KiB, read a few bytes at a time.
        0xff => long_lines(&mut input),
        _ => input.wire(CHUNKED_FRAGMENTS, 20_000),
    };

    let mut whole = Cursor::new(&wire);
    let (body, end) = drain(&mut ChunkedReader::new(&mut whole).max_chunk(cap), &[]);
    let used = usize::try_from(whole.position()).unwrap_or(usize::MAX);
    let expected = naive_chunked(&wire, cap);
    match &expected {
        Some((naive, naive_used)) => ensure!(
            end.is_ok() && &body == naive && used == *naive_used,
            "{:?} is {naive:?} in {naive_used} bytes, read as {body:?} in {used}, ending {end:?}",
            wire.escape_ascii().to_string()
        ),
        None => ensure!(
            end.is_err(),
            "{:?} is not a chunked body, read as {body:?}",
            wire.escape_ascii().to_string()
        ),
    }
    ensure!(
        !matches!(end, Err(WireError::Io { .. })),
        "an untyped error {end:?}"
    );

    let mut arriving = BufReader::with_capacity(capacity, Arrival::new(&wire, schedule, true));
    let arrived = drain(&mut ChunkedReader::new(&mut arriving).max_chunk(cap), sizes);
    ensure!(
        arrived == (body, end.clone()),
        "{:?} in pieces {schedule:?}, buffered {capacity}, read in {sizes:?}, is {arrived:?}, \
         not {end:?}",
        wire.escape_ascii().to_string()
    );
    if end.is_ok() {
        let (rest, _) = drain(&mut arriving, &[]);
        ensure!(
            rest == wire[used..],
            "the body took {} bytes of what follows it",
            wire.len() - used - rest.len()
        );
        let cut = cut % used;
        let (_, end) = drain(&mut ChunkedReader::new(&wire[..cut]), &[]);
        ensure!(
            matches!(end, Err(WireError::TruncatedBody(_))),
            "cut at {cut} of {used} it ends {end:?}"
        );
    }
    Ok(())
}

/// Pieces written as chunks decode to the pieces joined, and `read_body`
/// takes them at exactly their length and not at one less.
pub fn chunks_written_read_back(data: &[u8]) -> Outcome {
    let mut input = Input(data);
    let capacity = input.below(64) + 1;
    let steps = input.below(8);
    let schedule = input.take(steps);
    let mut wire = Vec::new();
    let mut sent = Vec::new();
    while !input.0.is_empty() {
        let length = usize::from(input.byte());
        let piece = input.take(length);
        write_chunk(&mut wire, piece).map_err(|e| e.to_string())?;
        sent.extend_from_slice(piece);
    }
    wire.extend_from_slice(LAST_CHUNK);
    wire.extend_from_slice(b"NEXT");
    let mut arriving = BufReader::with_capacity(capacity, Arrival::new(&wire, schedule, false));
    let read = read_body(&mut arriving, Framing::Chunked, sent.len());
    ensure!(
        read.as_ref() == Ok(&sent),
        "{sent:?} is read back as {read:?}"
    );
    let (rest, _) = drain(&mut arriving, &[]);
    ensure!(rest == b"NEXT", "{rest:?} is left of what follows");
    for framing in [
        Framing::Chunked,
        Framing::Length(sent.len() as u64),
        Framing::UntilClose,
    ] {
        let source = match framing {
            Framing::Chunked => &wire,
            _ => &sent,
        };
        let all = read_body(&source[..], framing, usize::MAX);
        ensure!(
            all.as_ref() == Ok(&sent),
            "{framing:?} with no limit: {sent:?} is read as {all:?}"
        );
        if let Some(limit) = sent.len().checked_sub(1) {
            let over = read_body(&source[..], framing, limit);
            ensure!(
                over == Err(WireError::BodyTooLarge {
                    limit: limit as u64
                }),
                "{framing:?}: {} bytes under a limit of {limit}: {over:?}",
                sent.len()
            );
        }
    }
    Ok(())
}

const HEAD_FRAGMENTS: &[&[u8]] = &[
    b"\r\n",
    b"\r\n",
    b"\n",
    b"\r",
    b"\r\n\r\n",
    b"POST /v1/x HTTP/1.1\r\n",
    b"GET / HTTP/1.0\r\n",
    b"HTTP/1.1 200 OK\r\n",
    b"HTTP/1.0 204\r\n",
    b"Content-Length: 5\r\n",
    b"content-length:5",
    b"Content-Length",
    b"Transfer-Encoding: chunked\r\n",
    b"transfer-encoding:",
    b"chunked",
    b"gzip",
    b", ",
    b",",
    b";",
    b": ",
    b" ",
    b"\t",
    b"\x0b",
    b"\x0c",
    b"\xc2\x85",
    b"\xc2\xa0",
    b"\xe3\x80\x80",
    b"5",
    b"0",
    b"+",
    b"18446744073709551615",
    b"18446744073709551616",
    b"Host: h\r\n",
];

/// A start line, and fields that are about a body's length or nearly so.
fn fields_that_frame(input: &mut Input<'_>, out: &mut Vec<u8>) {
    out.extend_from_slice(input.pick(&[
        &b"POST /x HTTP/1.1\r\n"[..],
        b"POST /x HTTP/1.0\r\n",
        b"HTTP/1.1 200 OK\r\n",
        b"HTTP/1.1 101 Switching Protocols\r\n",
        b"HTTP/1.1 204 No Content\r\n",
        b"HTTP/1.0 304 Not Modified\r\n",
        b"HTTP/1.1 205 Reset Content\r\n",
    ]));
    for _ in 0..input.below(3) + 1 {
        out.extend_from_slice(input.pick(&[
            &b"Content-Length: "[..],
            b"content-length:",
            b"Transfer-Encoding: ",
            b"TRANSFER-ENCODING:\t",
            b"Host: ",
            b"X-Content-Length: ",
        ]));
        for _ in 0..input.below(4) {
            out.extend_from_slice(input.pick(&[
                &b"chunked"[..],
                b"Chunked",
                b", ",
                b"5",
                b"0",
                b"gzip",
                b";",
                b"q=1",
                b" ",
                b"\t",
                b"+",
                b"-",
                b"\xc2\xa0",
                b"\xc2\x85",
                b"\xe3\x80\x80",
                b"\xa0",
                b"\x0b",
                b"18446744073709551615",
                b"18446744073709551616",
            ]));
        }
        out.extend_from_slice(input.pick(&[&b"\r\n"[..], b"\r\n", b"\n"]));
    }
}

/// Where the first blank line ends, a line ending LF or CRLF.
fn naive_head_end(wire: &[u8]) -> Option<usize> {
    let mut line = 0;
    for (at, byte) in wire.iter().enumerate() {
        if *byte == b'\n' {
            if wire[line..at].is_empty() || &wire[line..at] == b"\r" {
                return Some(at + 1);
            }
            line = at + 1;
        }
    }
    None
}

/// `read_head` returns the bytes up to and with the first blank line, leaves
/// the rest, and never more than its limit, whatever pieces they arrive in.
pub fn a_head_ends_at_its_first_blank_line(data: &[u8]) -> Outcome {
    let mut input = Input(data);
    let capacity = input.below(64) + 1;
    let steps = input.below(8);
    let schedule = input.take(steps);
    let max = match input.below(4) {
        0 => input.below(64),
        1 => 256,
        2 => 4096,
        _ => usize::MAX,
    };
    let wire = input.wire(HEAD_FRAGMENTS, 20_000);
    let expected = match naive_head_end(&wire) {
        Some(end) if end <= max => Ok(Some(wire[..end].to_vec())),
        None if wire.is_empty() => Ok(None),
        None if wire.len() <= max => Err(WireError::TruncatedHead),
        _ => Err(WireError::HeadTooLarge { limit: max }),
    };
    let mut arriving = BufReader::with_capacity(capacity, Arrival::new(&wire, schedule, false));
    let got = read_head(&mut arriving, max);
    ensure!(
        got == expected,
        "{:?} within {max} is {expected:?}, read as {got:?}",
        wire.escape_ascii().to_string()
    );
    if let Ok(Some(head)) = &got {
        let (rest, _) = drain(&mut arriving, &[]);
        ensure!(rest == wire[head.len()..], "what follows the head changed");
    }
    Ok(())
}

/// A header field as it stands on the wire.
struct RawField<'a> {
    name: &'a [u8],
    value: &'a [u8],
}

/// The start line and the fields of a head, split by the bytes alone.
fn naive_fields(head: &[u8]) -> Option<(&[u8], Vec<RawField<'_>>)> {
    let mut lines = Vec::new();
    for line in head.split_inclusive(|b| *b == b'\n') {
        let line = line.strip_suffix(b"\n")?;
        lines.push(line.strip_suffix(b"\r").unwrap_or(line));
    }
    lines.pop()?;
    let mut lines = lines.into_iter();
    let start = lines.next()?;
    let mut fields = Vec::new();
    for line in lines {
        let colon = line.iter().position(|b| *b == b':')?;
        fields.push(RawField {
            name: &line[..colon],
            value: trim_blanks(&line[colon + 1..]),
        });
    }
    Some((start, fields))
}

/// RFC 9112 sections 6.1 to 6.3 and 11.2, or `None` for a message a
/// recipient must not guess about.
fn naive_framing(fields: &[RawField<'_>], message: Message) -> Option<Framing> {
    if let Message::Response { status, head_only } = message {
        if head_only || status / 100 == 1 || status == 204 || status == 304 {
            return Some(Framing::None);
        }
    }
    let mut lengths = Vec::new();
    let mut codings = Vec::new();
    let mut transfer_encoding = false;
    for field in fields {
        match field.name.to_ascii_lowercase().as_slice() {
            b"content-length" => lengths.push(field.value),
            b"transfer-encoding" => {
                transfer_encoding = true;
                for coding in field.value.split(|b| *b == b',') {
                    // An empty list element says nothing (RFC 9110, 5.6.1).
                    if !trim_blanks(coding).is_empty() {
                        codings.push(trim_blanks(coding).to_ascii_lowercase());
                    }
                }
            }
            _ => {}
        }
    }
    if transfer_encoding {
        if let Message::Request { minor } = message {
            if !lengths.is_empty() || minor == 0 {
                return None;
            }
        }
        let mut chunked = 0;
        for coding in &codings {
            let mut parts = coding.splitn(2, |b| *b == b';');
            let name = trim_blanks(parts.next()?);
            if !is_token(name) {
                return None;
            }
            if name == b"chunked" {
                chunked += 1;
                if parts.next().is_some() {
                    return None; // It takes no parameters.
                }
            }
        }
        let last = codings.last().is_some_and(|c| c == b"chunked");
        return match (last, chunked, message) {
            (true, 1, _) => Some(Framing::Chunked),
            (false, 0, Message::Response { .. }) => Some(Framing::UntilClose),
            _ => None,
        };
    }
    match (lengths.as_slice(), message) {
        ([], Message::Request { .. }) => Some(Framing::None),
        ([], Message::Response { .. }) => Some(Framing::UntilClose),
        ([one], _) => {
            let mut value: u128 = 0;
            for byte in *one {
                if !byte.is_ascii_digit() {
                    return None;
                }
                value = value * 10 + u128::from(byte - b'0');
                if value > u128::from(u64::MAX) {
                    return None;
                }
            }
            match one.is_empty() {
                true => None,
                false => Some(Framing::Length(u64::try_from(value).ok()?)),
            }
        }
        _ => None,
    }
}

#[derive(Clone, Copy, Debug)]
enum Message {
    Request { minor: u8 },
    Response { status: u16, head_only: bool },
}

/// The fields the codec read are the fields on the wire, byte for byte.
fn same_fields(read: &Headers, raw: &[RawField<'_>], head: &[u8]) -> Outcome {
    let shown = || head.escape_ascii().to_string();
    ensure!(
        read.len() == raw.len(),
        "{} fields of {} in {:?}",
        read.len(),
        raw.len(),
        shown()
    );
    for ((name, value), field) in read.iter().zip(raw) {
        ensure!(
            name.as_bytes() == field.name && is_token(field.name),
            "a field named {name:?} in {:?}",
            shown()
        );
        ensure!(
            *value == String::from_utf8_lossy(field.value),
            "{name} is {value:?} in {:?}",
            shown()
        );
    }
    Ok(())
}

/// A head the codec accepts has the fields its bytes say, and its body is
/// framed the one way the RFC gives; a head that a recipient could frame two
/// ways is refused.
pub fn a_message_is_framed_one_way(data: &[u8]) -> Outcome {
    let mut input = Input(data);
    let head_only = input.byte() % 8 == 7;
    let mut wire = Vec::new();
    match input.below(2) {
        0 => wire.extend(input.wire(HEAD_FRAGMENTS, 20_000)),
        _ => fields_that_frame(&mut input, &mut wire),
    }
    wire.extend_from_slice(b"\r\n\r\n");
    let Ok(Some(raw)) = read_head(&mut &wire[..], 1 << 20) else {
        return Err("a head that ends in a blank line was not read".into());
    };
    let shown = || raw.escape_ascii().to_string();
    if let Ok(head) = parse_request_head(&raw) {
        let (start, fields) = naive_fields(&raw).ok_or_else(|| format!("{}: accepted", shown()))?;
        same_fields(&head.headers, &fields, &raw)?;
        let line = format!("{} {} HTTP/1.{}", head.method, head.target, head.minor);
        ensure!(
            line.as_bytes() == start,
            "{}: the start line is {line:?}",
            shown()
        );
        ensure!(is_token(head.method.as_bytes()), "{}: the method", shown());
        let expected = naive_framing(&fields, Message::Request { minor: head.minor });
        let got = request_framing(&head.headers);
        ensure!(
            got.as_ref().ok() == expected.as_ref(),
            "{}: a request framed {expected:?}, read as {got:?}",
            shown()
        );
    }
    if let Ok(head) = parse_response_head(&raw) {
        let (_, fields) = naive_fields(&raw).ok_or_else(|| format!("{}: accepted", shown()))?;
        same_fields(&head.headers, &fields, &raw)?;
        let message = Message::Response {
            status: head.status,
            head_only,
        };
        let expected = naive_framing(&fields, message);
        let got = response_framing(head.status, &head.headers, head_only);
        ensure!(
            got.as_ref().ok() == expected.as_ref(),
            "{}: a response framed {expected:?}, read as {got:?}",
            shown()
        );
    }
    Ok(())
}

/// The body `framing` describes at the start of `wire`, and its length there.
fn naive_body(wire: &[u8], framing: Framing) -> Option<(Vec<u8>, usize)> {
    match framing {
        Framing::None => Some((Vec::new(), 0)),
        Framing::Length(length) => {
            let length = usize::try_from(length).ok()?;
            Some((wire.get(..length)?.to_vec(), length))
        }
        Framing::Chunked => naive_chunked(wire, MAX_CHUNK),
        Framing::UntilClose => Some((wire.to_vec(), wire.len())),
    }
}

/// One message read from a connection, head, framing and body, takes the
/// bytes that are its own and no more, in whatever pieces they arrive, so
/// that the next message is not one a sender hid in it; or it is refused,
/// and stays refused.
pub fn a_message_takes_its_own_bytes(data: &[u8]) -> Outcome {
    let mut input = Input(data);
    let capacity = input.below(64) + 1;
    let steps = input.below(8);
    let schedule = input.take(steps);
    let response = input.byte() % 2 == 1;
    let mut wire = Vec::new();
    if input.byte() % 2 == 1 {
        fields_that_frame(&mut input, &mut wire);
        wire.extend_from_slice(b"\r\n");
    }
    wire.extend(input.wire(CHUNKED_FRAGMENTS, 20_000));
    let shown = || wire.escape_ascii().to_string();

    let read = |start: usize| {
        let end = start + naive_head_end(&wire[start..])?;
        let (_, fields) = naive_fields(&wire[start..end])?;
        let message = match response {
            true => Message::Response {
                status: parse_response_head(&wire[start..end]).ok()?.status,
                head_only: false,
            },
            false => Message::Request {
                minor: parse_request_head(&wire[start..end]).ok()?.minor,
            },
        };
        Some((message, naive_framing(&fields, message), end))
    };
    let mut found = read(0);
    // Interim responses come before the one that answers.
    while let Some((Message::Response { status, .. }, _, end)) = found {
        if status / 100 != 1 || status == 101 {
            break;
        }
        found = read(end);
    }
    let expected = found.and_then(|(_, framing, end)| {
        let (body, length) = naive_body(&wire[end..], framing?)?;
        Some((body, end + length))
    });

    let mut arriving = BufReader::with_capacity(capacity, Arrival::new(&wire, schedule, false));
    let framing = match response {
        true => read_response_head(&mut arriving, 4096)
            .and_then(|head| response_framing(head.status, &head.headers, false)),
        false => read_request_head(&mut arriving, 4096)
            .and_then(|head| request_framing(&head.ok_or(WireError::ConnectionClosed)?.headers)),
    };
    let got = framing.and_then(|framing| {
        let mut body = Body::new(&mut arriving, framing);
        let (bytes, end) = drain(&mut body, &[]);
        if end.is_err() && drain(&mut body, &[]).1.is_ok() {
            return Ok((b"a refused body that went on".to_vec(), false));
        }
        end.map(|()| (bytes, true))
    });
    match (got, expected) {
        (Ok((body, true)), Some((naive, end))) => {
            let (rest, _) = drain(&mut arriving, &[]);
            ensure!(body == naive, "{}: the body is {body:?}", shown());
            ensure!(rest == wire[end..], "{}: {rest:?} is left", shown());
        }
        (Err(_), None) => {}
        // The oracle has no limit on a head.
        (Err(WireError::HeadTooLarge { .. }), _) => {}
        (got, expected) => {
            return Err(format!("{}: {got:?}, not {expected:?}", shown()));
        }
    }
    Ok(())
}

/// A head `request_head` writes is one `read_request_head` takes, with the
/// same method, target and fields: what is written cannot add a field, end
/// the head early or change how the body is framed.
pub fn a_head_written_reads_back(data: &[u8]) -> Outcome {
    let mut input = Input(data);
    let mut text = |telling: &[&str]| {
        let mut out = String::new();
        for _ in 0..input.below(3) + 1 {
            match input.below(8) {
                0 => {
                    let length = input.below(8);
                    out.push_str(&String::from_utf8_lossy(input.take(length)));
                }
                _ => out.push_str(input.pick(telling)),
            }
        }
        out
    };
    let method = text(&["GET", "", "M-SEARCH", ""]);
    let target = text(&["/", "a?b=c", "", "%20", "\u{e9}"]);
    let field = |text: &mut dyn FnMut(&[&str]) -> String| {
        let name = text(&["X-A", "", "Host", "Content-Length", "Transfer-Encoding", ""]);
        let value = text(&[
            "v", " ", "\t", "\r", "\n", "\r\nX: y", "\0", "\x0b", "\x1f", "\x7f", "\u{a0}", "",
        ]);
        (name, value)
    };
    let fields: Vec<(String, String)> = (0..text(&["", "", "x", "xx"]).len() % 4)
        .map(|_| field(&mut text))
        .collect();
    let length = (input.byte() % 2 == 1).then_some(u64::from(input.byte()));
    let borrowed = fields.iter().map(|(n, v)| (n.as_str(), v.as_str()));
    let Ok(head) = request_head(&method, &target, borrowed, length) else {
        return Ok(());
    };
    let shown = head.escape_ascii().to_string();
    let read = read_request_head(&mut &head[..], usize::MAX)
        .map_err(|e| format!("{shown}: written, then refused: {e}"))?
        .ok_or("nothing was written")?;
    ensure!(
        (&read.method, &read.target, read.minor) == (&method, &target, 1),
        "{shown}: read as {read:?}"
    );
    let mut expected: Headers = fields
        .iter()
        .map(|(n, v)| (n.clone(), v.trim_matches([' ', '\t']).to_owned()))
        .collect();
    expected.extend(length.map(|n| ("Content-Length".to_owned(), n.to_string())));
    ensure!(read.headers == expected, "{shown}: read as {read:?}");
    ensure!(
        request_framing(&read.headers) == Ok(length.map_or(Framing::None, Framing::Length)),
        "{shown}: framed otherwise than asked"
    );
    Ok(())
}

const URL_FRAGMENTS: &[&[u8]] = &[
    b"http://",
    b"https://",
    b"://",
    b"/",
    b"//",
    b"?",
    b"#",
    b"@",
    b":",
    b"[",
    b"]",
    b"::1",
    b"[::1]",
    b":80",
    b":443",
    b":0",
    b":65535",
    b":65536",
    b"h",
    b"by.example",
    b"127.0.0.1",
    b"%",
    b"..",
    b"\\",
    b" ",
    b"\xc3\xa9",
    b"HTTP://",
    b"user:pw@",
];

/// A URL that is accepted is written back from its parts as the same URL,
/// names one host, and is shown as it is; one that is not accepted says so
/// without a control byte in the message.
pub fn a_url_accepted_reads_back_as_itself(data: &[u8]) -> Outcome {
    let mut input = Input(data);
    let wire = match input.below(2) {
        0 => input.wire(URL_FRAGMENTS, 64),
        _ => {
            let scheme = input.pick(&["http://", "https://"]);
            let host = input.pick(&[
                "h",
                "[::1]",
                "[127.0.0.1]",
                "[80]",
                "[]",
                "[::1",
                "::1",
                "[fe80::1%25]",
                "a@b",
                "a]",
                "127.0.0.1",
                "",
                "[::1]x",
                "h\\x",
            ]);
            let port = input.pick(&["", "", ":80", ":443", ":8080", ":080", ":", ":65536", ":+1"]);
            let mut url = format!("{scheme}{host}{port}").into_bytes();
            url.extend(input.message(URL_FRAGMENTS, 32));
            url
        }
    };
    let text = String::from_utf8_lossy(&wire).into_owned();
    let url = match HttpUrl::parse(&text) {
        Ok(url) => url,
        Err(error) => {
            let error = error.to_string();
            ensure!(
                !error.chars().any(char::is_control),
                "a control byte in {error:?}"
            );
            return Ok(());
        }
    };
    let query = url
        .query
        .iter()
        .map(|q| format!("?{q}"))
        .collect::<String>();
    let written = format!("{}{}{query}", url.origin(), url.path);
    ensure!(
        HttpUrl::parse(&written).as_ref() == Ok(&url),
        "{text:?} is {url:?}, written as {written:?}"
    );
    let requested = format!("{}{}", url.origin(), url.target());
    let slash = match url.path.is_empty() {
        true => "/".to_owned(),
        false => url.path.clone(),
    };
    ensure!(
        HttpUrl::parse(&requested)
            == Ok(HttpUrl {
                path: slash,
                ..url.clone()
            }),
        "{text:?} is requested as {requested:?}"
    );
    // The authority as the text has it, and nothing in it but host and port.
    let rest = text.split_once("://").map_or("", |(_, rest)| rest);
    let authority = rest.split(['/', '?']).next().unwrap_or("");
    let bracketed = authority.starts_with('[');
    ensure!(
        bracketed == url.host.contains(':'),
        "{text:?} has the host {:?}, an IPv6 address or not",
        url.host
    );
    let host = match bracketed {
        true => format!("[{}]", url.host),
        false => url.host.clone(),
    };
    let port = authority
        .strip_prefix(&host)
        .ok_or(format!("{text:?}: {host:?}"))?;
    ensure!(
        port.is_empty() || port.strip_prefix(':').and_then(|p| p.parse().ok()) == Some(url.port),
        "{text:?} has the port {}",
        url.port
    );
    ensure!(
        !url.host.contains(['@', '/', '?', '#', '\\', ' ']),
        "{text:?} has the host {:?}",
        url.host
    );
    ensure!(
        without_userinfo(&text) == text,
        "{text:?} is shown as {:?}",
        without_userinfo(&text)
    );
    Ok(())
}

/// No piece of a user name and password written into an address is in what
/// `without_userinfo` shows or in the refusal of [`HttpUrl::parse`],
/// whatever separators are in it and however the scheme is miswritten.
///
/// One shape is left out, and `without_userinfo` documents it: a raw `@`
/// followed by a raw `/` in the password. `http://user:a@b/c@host/` is, by
/// the grammar, the host `b` and a path with an `@`, as npm registries have.
pub fn a_password_is_never_shown(data: &[u8]) -> Outcome {
    let mut input = Input(data);
    let scheme = input.pick(&[
        "http://",
        "https://",
        "ssh://",
        "",
        "http:/",
        "http:",
        "http//",
        "//",
        "HTTP://",
        "http:///",
        "https:\\\\",
        "git+ssh://",
    ]);
    let mut userinfo = "SECRET-user:SECRET-0".to_owned();
    for _ in 0..input.below(5) {
        let after_at = userinfo.contains('@');
        let separator = match input.below(12) {
            0..=2 if after_at => ":",
            0 => "/",
            1 => "://",
            2 => "/@",
            3 => "@",
            4 => "?",
            5 => "#",
            6 => ":",
            7 => "%40",
            8 => " ",
            9 => "\\",
            10 => "\u{e9}",
            _ => "[",
        };
        userinfo.push_str(separator);
        // The password may end in its separator.
        if input.byte() % 4 != 3 {
            userinfo.push_str("SECRET-1");
        }
        if separator == "/@" {
            break;
        }
    }
    let host = input.pick(&["host", "h:80", "h:x", "[::1]", "[::1", "", "127.0.0.1:1"]);
    let tail = input.pick(&["", "/", "/p/q", "/p?q=1", "?q", "#f", "/p#f", "/ x"]);
    let url = format!("{scheme}{userinfo}@{host}{tail}");
    let shown = without_userinfo(&url);
    ensure!(!shown.contains("SECRET"), "{url:?} is shown as {shown:?}");
    match HttpUrl::parse(&url) {
        Ok(parsed) => return Err(format!("{url:?} is accepted as {parsed:?}")),
        Err(error) => ensure!(
            !error.to_string().contains("SECRET"),
            "{url:?} is refused with {error}"
        ),
    }
    if let Ok(parsed) = HttpUrl::parse(&shown) {
        ensure!(
            !parsed.host.contains("SECRET"),
            "{url:?} is shown as {shown:?}"
        );
    }
    Ok(())
}
