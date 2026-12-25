//! One pass over a spooled publish body that decodes its tarball without
//! holding it: the base64 `data` of the one `_attachments` entry streams
//! through a decoder into a tempfile and the hashes npm declares, and every
//! other value is stepped over without being kept.
//!
//! `serde_json` can't do this part: it gathers a whole string before
//! handing it to a visitor, so the attachment (342 MiB of base64 at the
//! default `max_blob_bytes`) would become one `String`. It still parses the rest of the body afterwards, with the
//! attachment skipped (`IgnoredAny` steps over a string without storing
//! it), so this scanner only has to find the attachment in a document that
//! is valid JSON. One that isn't is refused by one or the other, and an
//! entry found here is the one entry `serde_json` sees, because there must
//! be exactly one.

use super::{encoded_len, invalid};
use crate::error::Refused;
use crate::web::error::ApiError;
use anyhow::Context;
use base64::Engine;
use base64::engine::general_purpose::STANDARD;
use base64::read::DecoderReader;
use gitquarry_wire::hex;
use sha1::Sha1;
use sha2::{Digest, Sha256, Sha512};
use std::io::{self, BufRead, BufReader, BufWriter, Read, Write};
use std::path::Path;

const BUF_LEN: usize = 64 * 1024;

/// Longer than any key this looks for (`_attachments`, `data`); a longer
/// one is stepped over instead of decoded, so no key is ever held whole.
const MAX_KEY_LEN: usize = 64;

fn malformed() -> ApiError {
    invalid("the publish body is not an npm publish document")
}

fn read_failed(err: io::Error) -> ApiError {
    anyhow::Error::new(err)
        .context("reading the spooled publish body")
        .into()
}

/// The hashes of the decoded tarball in the forms npm declares them:
/// `dist.shasum` is hex, `dist.integrity` holds
/// [SRI](https://www.w3.org/TR/SRI/#the-integrity-attribute) entries.
pub(super) struct Digests {
    pub(super) shasum: String,
    pub(super) sha1_integrity: String,
    pub(super) sha512_integrity: String,
    pub(super) sha256: String,
}

pub(super) struct Scanned {
    /// The decoded tarball, removed when this drops.
    pub(super) tarball: tempfile::NamedTempFile,
    pub(super) tarball_len: u64,
    pub(super) digests: Digests,
    /// Every byte of the body but the attachment's `data` string.
    pub(super) metadata_bytes: u64,
}

struct Decoded {
    tarball: tempfile::NamedTempFile,
    len: u64,
    digests: Digests,
    /// Body bytes inside the string, escapes included.
    encoded_bytes: u64,
}

/// Decodes the tarball of the publish body at `path`. Its base64 is refused
/// at the first byte past the encoded length of `max_blob_bytes`, before
/// that byte is decoded.
///
/// # Errors
///
/// [`Refused::BlobTooLarge`] for a longer attachment; `invalid_parameter`
/// when the body is not one JSON object, has no `_attachments` or more than
/// one entry in it, the entry has no string `data`, or `data` is not
/// base64; or reading the body or writing the tempfile fails.
pub(super) fn scan(path: &Path, max_blob_bytes: u64) -> Result<Scanned, ApiError> {
    let file = std::fs::File::open(path).context("opening the spooled publish body")?;
    let mut scanner = Scanner {
        input: BufReader::with_capacity(BUF_LEN, file),
        read: 0,
    };
    let mut decoded = None;
    let mut entries = 0usize;
    let mut seen_attachments = false;
    scanner.object(|s, key| {
        if key.as_deref() != Some("_attachments") {
            return s.skip_value();
        }
        if std::mem::replace(&mut seen_attachments, true) {
            return Err(malformed());
        }
        s.object(|s, _| {
            entries += 1;
            if entries > 1 {
                return s.skip_value();
            }
            s.object(|s, field| {
                if field.as_deref() != Some("data") {
                    return s.skip_value();
                }
                if decoded.is_some() {
                    return Err(malformed());
                }
                decoded = Some(s.decode_string(max_blob_bytes)?);
                Ok(())
            })
        })
    })?;
    scanner.skip_ws()?;
    if scanner.peek()?.is_some() {
        return Err(malformed());
    }
    if entries != 1 {
        return Err(invalid("a publish carries exactly one tarball"));
    }
    let decoded = decoded.ok_or_else(malformed)?;
    Ok(Scanned {
        tarball: decoded.tarball,
        tarball_len: decoded.len,
        digests: decoded.digests,
        metadata_bytes: scanner.read - decoded.encoded_bytes,
    })
}

struct Scanner<R> {
    input: R,
    read: u64,
}

impl<R: BufRead> Scanner<R> {
    fn peek(&mut self) -> Result<Option<u8>, ApiError> {
        Ok(self.input.fill_buf().map_err(read_failed)?.first().copied())
    }

    fn consume(&mut self, n: usize) {
        self.input.consume(n);
        self.read += n as u64;
    }

    fn next(&mut self) -> Result<u8, ApiError> {
        let byte = self.peek()?.ok_or_else(malformed)?;
        self.consume(1);
        Ok(byte)
    }

    fn skip_ws(&mut self) -> Result<(), ApiError> {
        while let Some(b' ' | b'\t' | b'\n' | b'\r') = self.peek()? {
            self.consume(1);
        }
        Ok(())
    }

    fn expect(&mut self, wanted: u8) -> Result<(), ApiError> {
        self.skip_ws()?;
        if self.next()? == wanted {
            Ok(())
        } else {
            Err(malformed())
        }
    }

    /// Positioned after a string's opening quote; leaves it after the
    /// closing one.
    fn skip_string(&mut self) -> Result<(), ApiError> {
        loop {
            let buf = self.input.fill_buf().map_err(read_failed)?;
            if buf.is_empty() {
                return Err(malformed());
            }
            let Some(at) = buf.iter().position(|&b| b == b'"' || b == b'\\') else {
                let n = buf.len();
                self.consume(n);
                continue;
            };
            let quote = buf[at] == b'"';
            self.consume(at + 1);
            if quote {
                return Ok(());
            }
            // The escaped byte; a `\u` escape's hex digits are plain bytes.
            self.next()?;
        }
    }

    /// The key, or `None` for one over [`MAX_KEY_LEN`], which is skipped.
    fn key(&mut self) -> Result<Option<String>, ApiError> {
        self.expect(b'"')?;
        let mut raw = Vec::with_capacity(MAX_KEY_LEN + 2);
        raw.push(b'"');
        loop {
            let byte = self.next()?;
            raw.push(byte);
            match byte {
                b'"' => break,
                b'\\' => raw.push(self.next()?),
                _ => {}
            }
            if raw.len() > MAX_KEY_LEN {
                self.skip_string()?;
                return Ok(None);
            }
        }
        serde_json::from_slice(&raw).map(Some).map_err(|_| malformed())
    }

    /// Any JSON value, without checking more of its structure than it takes
    /// to find where it ends; `serde_json` checks the rest.
    fn skip_value(&mut self) -> Result<(), ApiError> {
        self.skip_ws()?;
        match self.next()? {
            b'"' => self.skip_string(),
            b'{' | b'[' => {
                let mut depth = 1u64;
                while depth > 0 {
                    match self.next()? {
                        b'"' => self.skip_string()?,
                        b'{' | b'[' => depth += 1,
                        b'}' | b']' => depth -= 1,
                        _ => {}
                    }
                }
                Ok(())
            }
            _ => {
                while let Some(byte) = self.peek()? {
                    if matches!(byte, b',' | b'}' | b']') || byte.is_ascii_whitespace() {
                        break;
                    }
                    self.consume(1);
                }
                Ok(())
            }
        }
    }

    /// Calls `entry` with each key of the object that starts here, left at
    /// the key's value, which `entry` must consume.
    fn object(
        &mut self,
        mut entry: impl FnMut(&mut Self, Option<String>) -> Result<(), ApiError>,
    ) -> Result<(), ApiError> {
        self.expect(b'{')?;
        self.skip_ws()?;
        if self.peek()? == Some(b'}') {
            self.consume(1);
            return Ok(());
        }
        loop {
            let key = self.key()?;
            self.expect(b':')?;
            entry(self, key)?;
            self.skip_ws()?;
            match self.next()? {
                b',' => {}
                b'}' => return Ok(()),
                _ => return Err(malformed()),
            }
        }
    }

    /// Decodes the base64 string that starts here into a new tempfile.
    fn decode_string(&mut self, max_blob_bytes: u64) -> Result<Decoded, ApiError> {
        self.expect(b'"')?;
        let mut tarball = tempfile::NamedTempFile::new().context("creating the tarball tempfile")?;
        let (len, digests, encoded_bytes) = {
            let mut sink = Digesting {
                out: BufWriter::with_capacity(BUF_LEN, tarball.as_file_mut()),
                sha1: Sha1::new(),
                sha256: Sha256::new(),
                sha512: Sha512::new(),
                len: 0,
            };
            let mut data = StringData {
                scanner: self,
                taken: 0,
                max_taken: encoded_len(max_blob_bytes),
                end: None,
            };
            let copied = io::copy(&mut DecoderReader::new(&mut data, &STANDARD), &mut sink);
            match (data.end, copied) {
                (Some(End::Closed), Ok(_)) => {}
                (Some(End::OverLimit), _) => {
                    return Err(ApiError::refused(&Refused::BlobTooLarge {
                        max_bytes: max_blob_bytes,
                    }));
                }
                (Some(End::Unterminated), _) => return Err(malformed()),
                (Some(End::Escape), _) => return Err(invalid("the attachment is not valid base64")),
                (_, Err(err)) if err.get_ref().is_some_and(|inner| inner.is::<base64::DecodeError>()) => {
                    return Err(invalid("the attachment is not valid base64"));
                }
                (_, Err(err)) => {
                    return Err(anyhow::Error::new(err).context("decoding the tarball").into());
                }
                // The decoder only stops without an error at the reader's end,
                // which sets `end`.
                (None, Ok(_)) => return Err(anyhow::anyhow!("the tarball decoder stopped early").into()),
            }
            let data_taken = data.taken;
            let Digesting {
                out,
                sha1,
                sha256,
                sha512,
                len,
            } = sink;
            out.into_inner()
                .map_err(io::IntoInnerError::into_error)
                .context("writing the tarball tempfile")?;
            let sha1 = sha1.finalize();
            let digests = Digests {
                shasum: hex::encode(&sha1),
                sha1_integrity: format!("sha1-{}", STANDARD.encode(sha1)),
                sha512_integrity: format!("sha512-{}", STANDARD.encode(sha512.finalize())),
                sha256: hex::encode(&sha256.finalize()),
            };
            (len, digests, data_taken)
        };
        Ok(Decoded {
            tarball,
            len,
            digests,
            encoded_bytes,
        })
    }
}

enum End {
    Closed,
    OverLimit,
    Unterminated,
    /// An escape other than `\/`: anything else escaped is not a base64
    /// byte, so the string could not decode anyway.
    Escape,
}

/// The contents of a JSON string, as a reader that ends at its closing
/// quote. Why it ended is in `end`, since the decoder reading it reports
/// every failure as an `io::Error`.
struct StringData<'a, R> {
    scanner: &'a mut Scanner<R>,
    /// Body bytes taken from inside the string.
    taken: u64,
    max_taken: u64,
    end: Option<End>,
}

/// What a read past `end` answers: the decoder may read again after a
/// failure, and must keep getting it.
fn ended(end: &End) -> io::Result<usize> {
    match end {
        End::Closed => Ok(0),
        End::OverLimit | End::Unterminated | End::Escape => Err(io::Error::from(io::ErrorKind::InvalidData)),
    }
}

impl<R: BufRead> StringData<'_, R> {
    fn stop(&mut self, end: End) -> io::Result<usize> {
        let answer = ended(&end);
        self.end = Some(end);
        answer
    }

    fn take(&mut self, n: usize) -> bool {
        self.taken += n as u64;
        self.scanner.consume(n);
        self.taken <= self.max_taken
    }
}

impl<R: BufRead> Read for StringData<'_, R> {
    fn read(&mut self, out: &mut [u8]) -> io::Result<usize> {
        if let Some(end) = &self.end {
            return ended(end);
        }
        if out.is_empty() {
            return Ok(0);
        }
        let buf = self.scanner.input.fill_buf()?;
        let Some(&first) = buf.first() else {
            return self.stop(End::Unterminated);
        };
        match first {
            b'"' => {
                self.scanner.consume(1);
                self.stop(End::Closed)
            }
            b'\\' => {
                if !self.take(1) {
                    return self.stop(End::OverLimit);
                }
                match self.scanner.input.fill_buf()?.first() {
                    Some(b'/') => {}
                    Some(_) => return self.stop(End::Escape),
                    None => return self.stop(End::Unterminated),
                }
                if !self.take(1) {
                    return self.stop(End::OverLimit);
                }
                out[0] = b'/';
                Ok(1)
            }
            _ => {
                let len = buf.len().min(out.len());
                let n = buf[..len].iter().position(|&b| b == b'"' || b == b'\\').unwrap_or(len);
                out[..n].copy_from_slice(&buf[..n]);
                if !self.take(n) {
                    return self.stop(End::OverLimit);
                }
                Ok(n)
            }
        }
    }
}

/// Writes through to `out`, hashing what it writes.
struct Digesting<W> {
    out: W,
    sha1: Sha1,
    sha256: Sha256,
    sha512: Sha512,
    len: u64,
}

impl<W: Write> Write for Digesting<W> {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        let n = self.out.write(buf)?;
        let written = &buf[..n];
        self.sha1.update(written);
        self.sha256.update(written);
        self.sha512.update(written);
        self.len += n as u64;
        Ok(n)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.out.flush()
    }
}
