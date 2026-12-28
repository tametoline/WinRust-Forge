//! SIMD-accelerated raw Deflate decompressor (`flate2` + `zlib-rs`) with streaming CRC-32 and cancellation.

use std::io::{self, Read, Write};

pub(super) fn bad(m: &str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, m.to_string())
}

/// Decompresses one raw RFC 1951 Deflate stream from `r` into `w`, returning `(crc32, total_bytes)`.
/// Invokes `step(chunk_bytes)` after each 256 KiB output block; returning `false` stops with `ErrorKind::Interrupted`.
pub(super) fn inflate(r: impl Read, w: &mut impl Write, step: &mut impl FnMut(u64) -> bool) -> io::Result<(u32, u64)> {
    let mut dec = flate2::read::DeflateDecoder::new(r);
    let mut buf = vec![0u8; 1 << 18]; // 256 KiB
    let mut hasher = crc32fast::Hasher::new();
    let mut total = 0u64;
    loop {
        let n = dec.read(&mut buf)?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
        w.write_all(&buf[..n])?;
        total += n as u64;
        if !step(n as u64) {
            return Err(io::Error::new(io::ErrorKind::Interrupted, "cancelled"));
        }
    }
    Ok((hasher.finalize(), total))
}
