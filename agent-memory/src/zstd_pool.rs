//! Thread-local reusable zstd contexts.
//!
//! Every archive object, SQLite baseline chunk and observation file is stored
//! as one zstd frame. The one-shot helpers (`zstd::stream::encode_all` /
//! `decode_all`) create a fresh `ZSTD_CCtx`/`ZSTD_DCtx` per call, which means a
//! capture of thousands of chunks pays thousands of context allocations and
//! window-table initialisations. This module keeps one `CCtx` and one `DCtx`
//! per thread (the archive is single-writer per thread; the read/scan pipelines
//! fan out over threads, so one context per worker is the natural granularity)
//! and resets the session between frames.
//!
//! # Bit-exactness
//!
//! Compression goes through the *streaming* `Encoder::with_context` path, which
//! is byte-for-byte what `zstd::stream::encode_all` produces for the same input
//! (same `ZSTD_compressStream2` framing, same level). The content address of an
//! object is the sha256 of its *decoded* payload, but keeping the stored frame
//! byte-identical also keeps `object_files()` storage statistics, `compact`
//! projections and dual-build reproducibility stable. Do **not** swap this for
//! `zstd::bulk::Compressor`: it uses `ZSTD_compress2` and emits a different
//! frame header.
//!
//! Decompression keeps the exact `decode_all` semantics (all concatenated
//! frames until EOF) and the same error surface; callers keep their own byte
//! caps (`LimitExceeded`, sliding match windows).

use std::cell::RefCell;
use std::io::{self, BufRead, Read, Write};

use zstd::zstd_safe::{CCtx, CParameter, DCtx, ResetDirective};

thread_local! {
    static COMPRESSOR: RefCell<CCtx<'static>> = RefCell::new(CCtx::create());
    static DECOMPRESSOR: RefCell<DCtx<'static>> = RefCell::new(DCtx::create());
}

fn reset_compressor(context: &mut CCtx<'static>, level: i32) -> io::Result<()> {
    context
        .reset(ResetDirective::SessionOnly)
        .map_err(|code| io::Error::other(format!("zstd CCtx reset: {code}")))?;
    context
        .set_parameter(CParameter::CompressionLevel(level))
        .map_err(|code| io::Error::other(format!("zstd compression level: {code}")))?;
    Ok(())
}

fn reset_decompressor(context: &mut DCtx<'static>) {
    // A failed decode may leave a partial frame; the next call must start
    // from a clean session. Reset failures are not actionable for a decoder
    // and would otherwise mask the real read error.
    let _ = context.reset(ResetDirective::SessionOnly);
}

struct ResetCCtx<'a>(&'a mut CCtx<'static>);

impl Drop for ResetCCtx<'_> {
    fn drop(&mut self) {
        let _ = self.0.reset(ResetDirective::SessionOnly);
    }
}

struct ResetDCtx<'a>(&'a mut DCtx<'static>);

impl Drop for ResetDCtx<'_> {
    fn drop(&mut self) {
        reset_decompressor(self.0);
    }
}

fn with_cctx<T>(f: impl FnOnce(&mut CCtx<'static>) -> T) -> T {
    COMPRESSOR.with(|cell| match cell.try_borrow_mut() {
        Ok(mut guard) => {
            let reset = ResetCCtx(&mut *guard);
            f(reset.0)
        }
        Err(_) => {
            let mut owned = CCtx::create();
            f(&mut owned)
        }
    })
}

fn with_dctx<T>(f: impl FnOnce(&mut DCtx<'static>) -> T) -> T {
    DECOMPRESSOR.with(|cell| match cell.try_borrow_mut() {
        Ok(mut guard) => {
            reset_decompressor(&mut *guard);
            let reset = ResetDCtx(&mut *guard);
            f(reset.0)
        }
        Err(_) => {
            let mut owned = DCtx::create();
            f(&mut owned)
        }
    })
}

/// Compress `bytes` as one frame at `level`, reusing this thread's `CCtx`.
///
/// Byte-identical to `zstd::stream::encode_all(bytes, level)`.
pub(crate) fn compress_all(bytes: &[u8], level: i32) -> io::Result<Vec<u8>> {
    let mut out = Vec::new();
    compress_into(bytes, level, &mut out)?;
    Ok(out)
}

/// Compress `bytes` as one frame at `level` into `writer`, reusing this
/// thread's `CCtx`.
pub(crate) fn compress_into<W: Write>(bytes: &[u8], level: i32, writer: W) -> io::Result<()> {
    with_cctx(|context| {
        reset_compressor(context, level)?;
        let mut encoder = zstd::stream::write::Encoder::with_context(writer, context);
        encoder.write_all(bytes)?;
        encoder.finish().map(|_| ())
    })
}

/// Run `f` over a streaming encoder that borrows this thread's reusable
/// `CCtx` and writes into `writer`. Returns the inner writer (after the frame
/// is finished) and the closure's value.
pub(crate) fn with_encoder<W: Write, T>(
    level: i32,
    writer: W,
    f: impl FnOnce(&mut dyn Write) -> io::Result<T>,
) -> io::Result<(W, T)> {
    with_cctx(|context| {
        reset_compressor(context, level)?;
        let mut encoder = zstd::stream::write::Encoder::with_context(writer, context);
        let value = f(&mut encoder)?;
        let writer = encoder.finish()?;
        Ok((writer, value))
    })
}

/// Stream-compress `reader` into `writer` at `level`, reusing this thread's
/// `CCtx`. Returns the number of decoded bytes consumed.
///
/// Test-only equivalence helper (`compress_all` covers the archive's own
/// one-shot objects); it exists to pin that chunked feeding produces the same
/// frame as a single write.
#[cfg(test)]
pub(crate) fn compress_stream<R: Read, W: Write>(
    reader: &mut R,
    level: i32,
    writer: W,
) -> io::Result<u64> {
    with_cctx(|context| {
        reset_compressor(context, level)?;
        let mut encoder = zstd::stream::write::Encoder::with_context(writer, context);
        let mut buffer = vec![0u8; crate::archive::OBJECT_CHUNK_BYTES];
        let mut total = 0u64;
        loop {
            let read = reader.read(&mut buffer)?;
            if read == 0 {
                break;
            }
            total = total.saturating_add(read as u64);
            encoder.write_all(&buffer[..read])?;
        }
        encoder.finish()?;
        Ok(total)
    })
}

/// Decode every frame in `data`, reusing this thread's `DCtx`.
///
/// Semantics and error surface match `zstd::stream::decode_all`.
pub(crate) fn decompress_all(data: &[u8]) -> io::Result<Vec<u8>> {
    let mut out = Vec::new();
    decompress_into(data, &mut out)?;
    Ok(out)
}

/// Decode every frame in `data`, refusing to allocate more than
/// `max_decoded_bytes` of output (`MEDIUM 7` blind-audit fix: the decoder
/// streams into a counting writer, so an oversized payload fails mid-stream
/// instead of materialising unbounded memory).
///
/// The error is `io::ErrorKind::InvalidData` with a fixed message; callers
/// map it onto their own integrity/limit errors.
pub(crate) fn decompress_all_bounded(data: &[u8], max_decoded_bytes: usize) -> io::Result<Vec<u8>> {
    let mut out = Vec::new();
    let mut remaining = max_decoded_bytes;
    let mut overflow = false;
    let mut limited = LimitedWriter {
        out: &mut out,
        remaining: &mut remaining,
        overflow: &mut overflow,
    };
    {
        decompress_into(data, &mut limited)?;
    }
    if overflow {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("decoded output exceeds {max_decoded_bytes} bytes"),
        ));
    }
    Ok(out)
}

/// Counting sink for [`decompress_all_bounded`]: accepts writes while the
/// running total stays inside `remaining`, flags `overflow` on the first
/// excess byte, and drops everything after it (the caller fails closed).
struct LimitedWriter<'a> {
    out: &'a mut Vec<u8>,
    remaining: &'a mut usize,
    overflow: &'a mut bool,
}

impl io::Write for LimitedWriter<'_> {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        if *self.overflow {
            // Keep consuming so the decoder drains (and errors stay precise),
            // but stop retaining bytes.
            return Ok(buf.len());
        }
        let take = buf.len().min(*self.remaining);
        self.out.extend_from_slice(&buf[..take]);
        *self.remaining -= take;
        if take < buf.len() {
            *self.overflow = true;
        }
        Ok(buf.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

/// Decode every frame in `data` into `writer`, reusing this thread's `DCtx`.
pub(crate) fn decompress_into<W: Write>(data: &[u8], writer: &mut W) -> io::Result<()> {
    let mut reader: &[u8] = data;
    with_decoder(&mut reader, |decoder| io::copy(decoder, writer).map(|_| ()))
}

/// Decode `data` while keeping only the byte window `[skip, skip + take)` of
/// the concatenated decoded output.
///
/// Memory is O(`take`) regardless of the carrier size (`MEDIUM 7` blind
/// audit, round 2): bytes before `skip` are drained and dropped, bytes in the
/// window are retained, bytes after it are consumed and dropped. Both the
/// skip and the window boundaries may fall inside a single frame — the
/// decoder streams through them.
///
/// Overflow of `take` is not an error: bytes past the window are consumed
/// and dropped, so callers that size the window from a record span get
/// exactly that span back.
pub(crate) fn decompress_skip_take(data: &[u8], skip: usize, take: usize) -> io::Result<Vec<u8>> {
    decompress_skip_take_from(io::Cursor::new(data), skip, take)
}

/// [`decompress_skip_take`] over a streaming reader: memory stays O(`take`)
/// even when the compressed carrier is read directly from disk, so callers
/// never need an outer whole-carrier limit (`MEDIUM 7` blind audit, round 3).
pub(crate) fn decompress_skip_take_from<R>(
    reader: R,
    skip: usize,
    take: usize,
) -> io::Result<Vec<u8>>
where
    R: std::io::BufRead,
{
    let mut out = Vec::with_capacity(take.min(64 * 1024));
    let mut skipped = 0usize;
    let mut taken = 0usize;
    let mut window = SkipTakeWriter {
        out: &mut out,
        skipped: &mut skipped,
        taken: &mut taken,
        skip,
        take,
    };
    with_decoder(
        std::io::BufReader::with_capacity(64 * 1024, reader),
        |decoder| std::io::copy(decoder, &mut window).map(|_| ()),
    )?;
    Ok(out)
}

/// Streaming sink that keeps only the `[skip, skip + take)` window of the
/// decoded stream (`MEDIUM 7` round 2).
struct SkipTakeWriter<'a> {
    out: &'a mut Vec<u8>,
    skipped: &'a mut usize,
    taken: &'a mut usize,
    skip: usize,
    take: usize,
}

impl io::Write for SkipTakeWriter<'_> {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        let mut consumed = 0usize;
        // 1. drain bytes before the window start
        let to_skip = (self.skip - *self.skipped).min(buf.len() - consumed);
        *self.skipped += to_skip;
        consumed += to_skip;
        // 2. retain the window
        let to_take = (self.take - *self.taken).min(buf.len() - consumed);
        self.out
            .extend_from_slice(&buf[consumed..consumed + to_take]);
        *self.taken += to_take;
        consumed += to_take;
        // 3. bytes past the window are consumed and dropped
        let _ = consumed;
        Ok(buf.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

/// Run `f` over a streaming decoder that borrows this thread's reusable
/// `DCtx`. The decoder reads every concatenated frame until EOF.
///
/// `reader` must be buffered (`&[u8]`, `BufReader<File>`, `Cursor<Vec<u8>>`);
/// the decode path itself allocates no per-call context.
pub(crate) fn with_decoder<R, T>(
    reader: R,
    f: impl FnOnce(&mut dyn Read) -> io::Result<T>,
) -> io::Result<T>
where
    R: BufRead,
{
    with_dctx(|context| {
        let mut decoder = zstd::stream::read::Decoder::with_context(reader, context);
        f(&mut decoder)
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn compress(raw: &[u8]) -> Vec<u8> {
        let mut compressed = Vec::new();
        {
            let mut encoder = zstd::stream::Encoder::new(&mut compressed, 3).expect("encoder");
            encoder.write_all(raw).expect("write");
            encoder.finish().expect("finish");
        }
        compressed
    }

    #[test]
    fn skip_take_keeps_the_window_across_frames_and_boundaries() {
        let mut compressed = Vec::new();
        for chunk in [&b"0123456789"[..], &b"abcdefghij"[..], &b"KLMNOPQRST"[..]] {
            let mut encoder = zstd::stream::Encoder::new(&mut compressed, 1).expect("encoder");
            encoder.write_all(chunk).expect("write");
            encoder.finish().expect("finish");
        }
        let window = decompress_skip_take(&compressed, 5, 12).expect("window");
        assert_eq!(window, b"56789abcdefg".to_vec());
    }

    #[test]
    fn skip_take_handles_windows_larger_than_any_single_frame() {
        let mut compressed = Vec::new();
        for chunk in [&b"aaaa"[..], &b"bbbb"[..], &b"cccc"[..]] {
            let mut encoder = zstd::stream::Encoder::new(&mut compressed, 1).expect("encoder");
            encoder.write_all(chunk).expect("write");
            encoder.finish().expect("finish");
        }
        let window = decompress_skip_take(&compressed, 2, 8).expect("window");
        assert_eq!(window, b"aabbbbcc".to_vec());
    }

    #[test]
    fn bounded_decode_accepts_payloads_within_the_limit() {
        let raw = vec![0xA5u8; 1024 * 1024];
        let compressed = compress(&raw);
        let decoded = decompress_all_bounded(&compressed, raw.len()).expect("within limit");
        assert_eq!(decoded, raw);
    }

    #[test]
    fn bounded_decode_refuses_payloads_past_the_limit() {
        let raw = vec![0xA5u8; 1024 * 1024];
        let compressed = compress(&raw);
        let error = decompress_all_bounded(&compressed, 1024 * 1024 - 1)
            .expect_err("payload exceeds the declared limit");
        assert_eq!(error.kind(), std::io::ErrorKind::InvalidData);
        assert!(error.to_string().contains("exceeds"));
    }

    #[test]
    fn bounded_decode_accepts_exact_boundaries_and_multi_frame_input() {
        let mut compressed = Vec::new();
        for chunk in [&b"alpha"[..], &b"beta"[..]] {
            let mut encoder = zstd::stream::Encoder::new(&mut compressed, 1).expect("encoder");
            encoder.write_all(chunk).expect("write");
            encoder.finish().expect("finish");
        }
        let decoded = decompress_all_bounded(&compressed, 4096).expect("within limit");
        let mut expected = Vec::new();
        expected.extend_from_slice(b"alpha");
        expected.extend_from_slice(b"beta");
        assert_eq!(decoded, expected);
    }

    fn samples() -> Vec<Vec<u8>> {
        vec![
            b"hello world".to_vec(),
            vec![b'a'; 100_000],
            (0..40_000u32)
                .flat_map(|index| format!("{index} row {}\n", index * 7).into_bytes())
                .collect(),
            (0..3000u32).map(|index| (index % 251) as u8).collect(),
            Vec::new(),
        ]
    }

    #[test]
    fn pooled_frames_are_byte_identical_to_the_one_shot_helpers() {
        for (index, sample) in samples().iter().enumerate() {
            let expected = zstd::stream::encode_all(sample.as_slice(), 3).unwrap();
            // Repeat so a context reused after a prior frame is covered too.
            for round in 0..3 {
                let actual = compress_all(sample, 3).unwrap();
                assert_eq!(actual, expected, "sample {index} round {round}");
                assert_eq!(decompress_all(&actual).unwrap(), *sample);
            }
        }
    }

    #[test]
    fn pooled_streaming_decode_matches_decode_all() {
        let payload: Vec<u8> = (0..200_000u32)
            .flat_map(|index| format!("{index},{}\n", index % 97).into_bytes())
            .collect();
        let frame = compress_all(&payload, 3).unwrap();
        let mut streamed = Vec::new();
        with_decoder(frame.as_slice(), |decoder| {
            io::copy(decoder, &mut streamed).map(|_| ())
        })
        .unwrap();
        assert_eq!(
            streamed,
            zstd::stream::decode_all(frame.as_slice()).unwrap()
        );
        assert_eq!(streamed, payload);
    }

    #[test]
    fn pooled_streaming_encode_matches_encode_all() {
        let payload: Vec<u8> = (0..120_000u32)
            .flat_map(|index| format!("{index}:{}\n", index % 53).into_bytes())
            .collect();
        let mut cursor = payload.as_slice();
        let mut out = Vec::new();
        let consumed = compress_stream(&mut cursor, 3, &mut out).unwrap();
        assert_eq!(consumed, payload.len() as u64);
        assert_eq!(
            out,
            zstd::stream::encode_all(payload.as_slice(), 3).unwrap()
        );
    }

    #[test]
    fn decoder_recovers_cleanly_after_a_caught_mid_frame_panic() {
        let payload = vec![b'z'; 100_000];
        let frame = compress_all(&payload, 3).unwrap();
        let caught = std::panic::catch_unwind(|| {
            let _: io::Result<()> = with_decoder(frame.as_slice(), |decoder| {
                let mut prefix = [0u8; 64];
                decoder.read_exact(&mut prefix)?;
                panic!("simulated mid-frame panic");
            });
        });
        assert!(caught.is_err());
        let decoded = decompress_all(&frame).expect("next decode must start clean");
        assert_eq!(decoded, payload);
    }
}
