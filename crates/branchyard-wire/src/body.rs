//! Message bodies: the chunked transfer coding (the only decoder in the
//! workspace), `Content-Length` bodies that must be complete, and one
//! `Body` reader over any framing.

use std::io::{self, BufRead, Read, Write};

use crate::error::WireError;
use crate::head::Framing;

/// The longest chunk-size line (digits, extensions and CRLF) accepted.
const MAX_SIZE_LINE: usize = 4096;
/// The longest single trailer line, and all trailers together.
const MAX_TRAILER_LINE: usize = 8 * 1024;
const MAX_TRAILERS: usize = 64 * 1024;
/// The default cap on one chunk: far above any real one, below what
/// would overflow a 64-bit length arithmetic.
pub const MAX_CHUNK: u64 = 1 << 40;

/// Go on reading one line into `line`, which holds what earlier calls that
/// failed already took of it, until its `\n`, the end of the stream or one
/// byte more than `max`.
fn read_line_bounded<R: BufRead>(reader: &mut R, max: usize, line: &mut Vec<u8>) -> io::Result<()> {
    let room = (max + 1).saturating_sub(line.len()) as u64;
    reader.by_ref().take(room).read_until(b'\n', line)?;
    Ok(())
}

/// Parse a chunk-size line (without its CRLF): hexadecimal digits, then
/// optionally `;extensions`. Blanks may follow the digits, with or without an
/// extension after them (old servers pad the size). Nothing else is a size.
pub fn parse_chunk_size(line: &[u8]) -> Result<u64, WireError> {
    chunk_size(line).ok_or_else(|| WireError::BadChunkSize(lossy(line)))
}

pub(crate) fn chunk_size(line: &[u8]) -> Option<u64> {
    // Extensions are allowed and ignored, but may not hide a line break
    // or other control bytes.
    if line
        .iter()
        .any(|b| (*b < b' ' && *b != b'\t') || *b == 0x7f)
    {
        return None;
    }
    let size = match line.iter().position(|b| *b == b';') {
        Some(i) => &line[..i],
        None => line,
    };
    // Blanks may pad the size after it, not before or inside.
    let end = size.iter().rposition(|b| *b != b' ' && *b != b'\t')?;
    number(&size[..=end], 16)
}

/// The number `digits` spell in `radix`, all of them digits and at least one;
/// `None` for anything else, a sign too, and for one that does not fit.
pub(crate) fn number(digits: &[u8], radix: u32) -> Option<u64> {
    if digits.is_empty() {
        return None;
    }
    digits.iter().try_fold(0u64, |value, byte| {
        value
            .checked_mul(u64::from(radix))?
            .checked_add(u64::from(char::from(*byte).to_digit(radix)?))
    })
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum State {
    /// Expecting a chunk-size line.
    Size,
    /// This many bytes of the current chunk are left.
    Data(u64),
    /// The current chunk's data is read; its CRLF is next.
    Terminator,
    /// After the last chunk: trailer lines, of which this many bytes were
    /// read, up to the blank one.
    Trailers(usize),
    Done,
    Failed,
}

/// Decodes `Transfer-Encoding: chunked`.
///
/// Strict: a chunk size is hex digits only (extensions after `;` are
/// ignored), every line ends CRLF, a chunk's data is followed by CRLF,
/// trailers are `name: value` lines within a cap and end with the blank
/// line, and the stream ending anywhere before that is an error.
///
/// An error of the transport is not one of the body: after a read that timed
/// out, the next one goes on from the same byte, also in the middle of a
/// chunk-size line.
pub struct ChunkedReader<R> {
    reader: R,
    state: State,
    /// What was read so far of the size line, the trailer line or the CRLF
    /// the state is in.
    line: Vec<u8>,
    max_chunk: u64,
    /// Bytes decoded so far, and the most to allow.
    total: u64,
    limit: u64,
}

impl<R: BufRead> ChunkedReader<R> {
    /// Decode the chunked body that `reader` is positioned at.
    pub fn new(reader: R) -> Self {
        ChunkedReader {
            reader,
            state: State::Size,
            line: Vec::new(),
            max_chunk: MAX_CHUNK,
            total: 0,
            limit: u64::MAX,
        }
    }

    /// Refuse a chunk larger than `max`.
    pub fn max_chunk(mut self, max: u64) -> Self {
        self.max_chunk = max;
        self
    }

    /// Refuse a body longer than `limit` bytes.
    pub fn limit(mut self, limit: u64) -> Self {
        self.limit = limit;
        self
    }

    fn fail(&mut self, error: WireError) -> io::Error {
        self.state = State::Failed;
        error.into()
    }

    fn size_line(&mut self) -> io::Result<u64> {
        read_line_bounded(&mut self.reader, MAX_SIZE_LINE, &mut self.line)?;
        let line = std::mem::take(&mut self.line);
        if line.is_empty() {
            return Err(self.fail(WireError::TruncatedBody("no chunk-size line")));
        }
        if line.len() > MAX_SIZE_LINE {
            return Err(self.fail(WireError::BadChunkSize(lossy(&line))));
        }
        let Some(text) = line.strip_suffix(b"\r\n") else {
            return Err(self.fail(match line.last() {
                Some(b'\n') => WireError::BadChunkSize(lossy(&line)),
                _ => WireError::TruncatedBody("the chunk-size line"),
            }));
        };
        let size = parse_chunk_size(text).map_err(|e| self.fail(e))?;
        if size > self.max_chunk {
            let limit = self.max_chunk;
            return Err(self.fail(WireError::ChunkTooLarge { size, limit }));
        }
        Ok(size)
    }

    /// One line after the zero chunk, `before` bytes of trailers already
    /// read: the bytes read with it, or `None` for the blank one that ends
    /// them.
    fn trailer(&mut self, before: usize) -> io::Result<Option<usize>> {
        read_line_bounded(&mut self.reader, MAX_TRAILER_LINE, &mut self.line)?;
        let line = std::mem::take(&mut self.line);
        if line.is_empty() {
            return Err(self.fail(WireError::TruncatedBody("no final CRLF after the trailers")));
        }
        if line.len() > MAX_TRAILER_LINE {
            return Err(self.fail(WireError::BadTrailer("a line is too long".into())));
        }
        let Some(text) = line.strip_suffix(b"\r\n") else {
            return Err(self.fail(match line.last() {
                Some(b'\n') => WireError::BadTrailer("a line ends without CR".into()),
                _ => WireError::TruncatedBody("a trailer line"),
            }));
        };
        if text.is_empty() {
            return Ok(None);
        }
        let total = before + line.len();
        if total > MAX_TRAILERS {
            return Err(self.fail(WireError::BadTrailer("the trailers are too large".into())));
        }
        let named = text
            .iter()
            .position(|b| *b == b':')
            .is_some_and(|i| i > 0 && text[..i].iter().all(is_token_byte));
        if !named {
            return Err(self.fail(WireError::BadTrailer(lossy(text))));
        }
        Ok(Some(total))
    }

    /// Consume the CRLF that ends a chunk's data.
    fn terminator(&mut self) -> io::Result<()> {
        let room = 2usize.saturating_sub(self.line.len()) as u64;
        self.reader
            .by_ref()
            .take(room)
            .read_to_end(&mut self.line)?;
        match std::mem::take(&mut self.line).as_slice() {
            b"\r\n" => Ok(()),
            [_, _] => Err(self.fail(WireError::BadChunkTerminator)),
            _ => Err(self.fail(WireError::TruncatedBody("no CRLF after chunk data"))),
        }
    }
}

fn lossy(bytes: &[u8]) -> String {
    String::from_utf8_lossy(bytes).into_owned()
}

/// A byte allowed in an HTTP token (a header or method name).
pub fn is_token_byte(b: &u8) -> bool {
    b.is_ascii_alphanumeric() || b"!#$%&'*+-.^_`|~".contains(b)
}

impl<R: BufRead> Read for ChunkedReader<R> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        loop {
            match self.state {
                State::Done => return Ok(0),
                State::Failed => {
                    return Err(
                        WireError::MalformedHead("the chunked body already failed".into()).into(),
                    )
                }
                _ if buf.is_empty() => return Ok(0),
                State::Terminator => {
                    self.terminator()?;
                    self.state = State::Size;
                }
                State::Size => match self.size_line()? {
                    0 => self.state = State::Trailers(0),
                    size => {
                        if self.total.saturating_add(size) > self.limit {
                            let limit = self.limit;
                            return Err(self.fail(WireError::BodyTooLarge { limit }));
                        }
                        self.state = State::Data(size);
                    }
                },
                State::Trailers(before) => {
                    self.state = self.trailer(before)?.map_or(State::Done, State::Trailers);
                }
                State::Data(left) => {
                    let want = buf.len().min(usize::try_from(left).unwrap_or(usize::MAX));
                    let n = self.reader.read(&mut buf[..want])?;
                    if n == 0 {
                        return Err(self.fail(WireError::TruncatedBody("inside a chunk")));
                    }
                    self.total += n as u64;
                    self.state = match left - n as u64 {
                        0 => State::Terminator,
                        left => State::Data(left),
                    };
                    return Ok(n);
                }
            }
        }
    }
}

/// A `Content-Length` body: exactly `length` bytes, and the stream
/// ending before them is an error rather than a short body.
pub struct LengthReader<R> {
    reader: R,
    left: u64,
}

impl<R: Read> LengthReader<R> {
    /// Read exactly `length` bytes from `reader`, then end.
    pub fn new(reader: R, length: u64) -> Self {
        LengthReader {
            reader,
            left: length,
        }
    }
}

impl<R: Read> Read for LengthReader<R> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        if self.left == 0 || buf.is_empty() {
            return Ok(0);
        }
        let want = buf
            .len()
            .min(usize::try_from(self.left).unwrap_or(usize::MAX));
        let n = self.reader.read(&mut buf[..want])?;
        if n == 0 {
            return Err(WireError::TruncatedBody("fewer bytes than Content-Length").into());
        }
        self.left -= n as u64;
        Ok(n)
    }
}

/// A message body with its framing undone.
pub enum Body<R> {
    /// No body.
    Empty,
    /// A body of a declared `Content-Length`.
    Length(LengthReader<R>),
    /// A `Transfer-Encoding: chunked` body.
    Chunked(ChunkedReader<R>),
    /// Until the connection closes.
    Eof(R),
}

impl<R: BufRead> Body<R> {
    /// The body `framing` describes, read from `reader`.
    pub fn new(reader: R, framing: Framing) -> Self {
        match framing {
            Framing::None => Body::Empty,
            Framing::Length(length) => Body::Length(LengthReader::new(reader, length)),
            Framing::Chunked => Body::Chunked(ChunkedReader::new(reader)),
            Framing::UntilClose => Body::Eof(reader),
        }
    }
}

impl<R: BufRead> Read for Body<R> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        match self {
            Body::Empty => Ok(0),
            Body::Length(r) => r.read(buf),
            Body::Chunked(r) => r.read(buf),
            Body::Eof(r) => r.read(buf),
        }
    }
}

/// Read a whole body of `framing`, refusing one over `limit` bytes. A body
/// that declares a length over the limit is refused before it is read.
pub fn read_body<R: BufRead>(
    reader: R,
    framing: Framing,
    limit: usize,
) -> Result<Vec<u8>, WireError> {
    let limit = limit as u64;
    let too_large = WireError::BodyTooLarge { limit };
    if matches!(framing, Framing::Length(n) if n > limit) {
        return Err(too_large);
    }
    let mut body = match framing {
        Framing::Chunked => Body::Chunked(ChunkedReader::new(reader).limit(limit)),
        other => Body::new(reader, other),
    };
    let mut out = Vec::new();
    // One byte over the limit is enough to refuse; at `usize::MAX` there is
    // none.
    (&mut body)
        .take(limit.saturating_add(1))
        .read_to_end(&mut out)?;
    match out.len() as u64 > limit {
        true => Err(too_large),
        false => Ok(out),
    }
}

/// Write `bytes` as one chunk; nothing for an empty slice, which would end
/// the body.
pub fn write_chunk<W: Write>(out: &mut W, bytes: &[u8]) -> io::Result<()> {
    if bytes.is_empty() {
        return Ok(());
    }
    out.write_all(format!("{:x}\r\n", bytes.len()).as_bytes())?;
    out.write_all(bytes)?;
    out.write_all(b"\r\n")?;
    out.flush()
}

/// The chunk that ends a chunked body.
pub const LAST_CHUNK: &[u8] = b"0\r\n\r\n";
