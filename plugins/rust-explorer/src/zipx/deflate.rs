//! SIMD-accelerated Deflate (`flate2` + `zlib-rs`) with fast random-data Stored bypass
//! and `pigz`-style chunk-parallel Deflate (with 32 KB cross-chunk dictionary seeding).

use flate2::{Compress, Compression, FlushCompress, Status};

pub const CHUNK: usize = 1 << 20; // 1 MiB parallel chunk size
pub(super) const WIN: usize = 32_768; // 32 KiB RFC 1951 sliding window

/// Balanced zlib-rs level: ~2x faster than level 6 while staying within ~0.3% of its ratio.
const LEVEL: u32 = 5;

/// Bytes that look random (already compressed images/video/archives): not worth a match search.
/// Order-0 Shannon entropy of 8 samples of 512 bytes.
pub(super) fn looks_random(d: &[u8]) -> bool {
    if d.len() < 4096 {
        return false;
    }
    let mut count = [0u32; 256];
    let step = d.len() / 8;
    for k in 0..8 {
        for &b in &d[k * step..k * step + 512] {
            count[b as usize] += 1;
        }
    }
    let h: f64 = count
        .iter()
        .filter(|&&c| c > 0)
        .map(|&c| {
            let p = c as f64 / 4096.0;
            -p * p.log2()
        })
        .sum();
    h > 7.8
}

/// Emits RFC 1951 byte-aligned Stored blocks (`BTYPE = 00`) for `raw`.
/// Caller guarantees the stream is currently on a byte boundary; the output also ends on a byte boundary.
/// When `is_last` is true, the final sub-block carries `BFINAL = 1` to terminate the Deflate stream.
pub(super) fn write_stored_blocks(raw: &[u8], is_last: bool, out: &mut Vec<u8>) {
    if raw.is_empty() {
        if is_last {
            // Empty final stored block: BFINAL=1, BTYPE=00, LEN=0, NLEN=0xFFFF
            out.extend_from_slice(&[0x01, 0x00, 0x00, 0xFF, 0xFF]);
        }
        return;
    }
    let total_parts = raw.len().div_ceil(65_535);
    out.reserve(raw.len() + total_parts * 5);
    for (idx, part) in raw.chunks(65_535).enumerate() {
        let final_bit = u8::from(is_last && idx + 1 == total_parts);
        let len = part.len() as u16;
        out.push(final_bit);
        out.extend_from_slice(&len.to_le_bytes());
        out.extend_from_slice(&(!len).to_le_bytes());
        out.extend_from_slice(part);
    }
}

/// Compresses one independent chunk for `pigz`-style parallel streaming into a byte-aligned RFC 1951 fragment:
/// - Pre-seeds the 32 KiB LZ77 sliding window with `prev_tail` (last 32 KiB of the preceding chunk) when present.
/// - Skips LZ77 and emits byte-aligned Stored blocks when `looks_random(chunk)` is true.
/// - Uses `FlushCompress::Sync` for non-final chunks (ends on an exact byte boundary with `BFINAL = 0`)
///   and `FlushCompress::Finish` for the final chunk (`BFINAL = 1`).
pub(super) fn deflate_chunk(prev_tail: Option<&[u8]>, chunk: &[u8], is_last: bool) -> Vec<u8> {
    if chunk.is_empty() {
        return if is_last { vec![0x03, 0x00] } else { Vec::new() };
    }
    if looks_random(chunk) {
        let mut out = Vec::new();
        write_stored_blocks(chunk, is_last, &mut out);
        return out;
    }
    let mut comp = Compress::new(Compression::new(LEVEL), false);
    if let Some(dict) = prev_tail.filter(|d| !d.is_empty()) {
        let tail = if dict.len() > WIN { &dict[dict.len() - WIN..] } else { dict };
        let _ = comp.set_dictionary(tail);
    }
    let mut out = Vec::with_capacity(chunk.len() / 2 + 128);
    let mut consumed = 0usize;
    while consumed < chunk.len() {
        if out.capacity() - out.len() < 4096 {
            out.reserve((chunk.len() - consumed).max(65_536));
        }
        let before = comp.total_in() as usize;
        let _ = comp.compress_vec(&chunk[consumed..], &mut out, FlushCompress::None);
        consumed += comp.total_in() as usize - before;
    }
    let flush = if is_last { FlushCompress::Finish } else { FlushCompress::Sync };
    loop {
        if out.capacity() - out.len() < 65_536 {
            out.reserve(65_536);
        }
        let prev_len = out.len();
        let status = comp.compress_vec(&[], &mut out, flush);
        if is_last {
            if matches!(status, Ok(Status::StreamEnd)) {
                break;
            }
            if out.len() == prev_len && out.capacity() - out.len() >= 65_536 {
                break;
            }
        } else if out.len() < out.capacity() && matches!(status, Ok(Status::Ok | Status::StreamEnd)) {
            break;
        }
    }
    // If compression expanded an incompressible chunk, replace it with compact Stored blocks.
    let stored_size = chunk.len() + chunk.len().div_ceil(65_535) * 5;
    if out.len() >= stored_size {
        out.clear();
        write_stored_blocks(chunk, is_last, &mut out);
    }
    out
}

/// Compresses the whole `data` buffer as one RFC 1951 raw Deflate stream (used for files up to `PAR_MAX`).
pub fn deflate(data: &[u8]) -> Vec<u8> {
    if data.is_empty() {
        return vec![0x03, 0x00];
    }
    if looks_random(data) {
        let mut out = Vec::new();
        write_stored_blocks(data, true, &mut out);
        return out;
    }
    let mut comp = Compress::new(Compression::new(LEVEL), false);
    let mut out = Vec::with_capacity(data.len() / 2 + 128);
    let mut consumed = 0usize;
    while consumed < data.len() {
        if out.capacity() - out.len() < 4096 {
            out.reserve((data.len() - consumed).max(65_536));
        }
        let before = comp.total_in() as usize;
        let _ = comp.compress_vec(&data[consumed..], &mut out, FlushCompress::None);
        consumed += comp.total_in() as usize - before;
    }
    loop {
        if out.capacity() - out.len() < 65_536 {
            out.reserve(65_536);
        }
        let prev_len = out.len();
        match comp.compress_vec(&[], &mut out, FlushCompress::Finish) {
            Ok(Status::StreamEnd) => break,
            Ok(_) if out.len() == prev_len && out.capacity() - out.len() >= 65_536 => break,
            Err(_) => break,
            Ok(_) => {}
        }
    }
    out
}
