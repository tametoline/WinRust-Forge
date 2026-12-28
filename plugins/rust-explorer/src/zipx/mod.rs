//! SIMD-accelerated ZIP engine: hardware CRC-32 (`crc32fast`), SIMD Deflate/Inflate (`flate2` + `zlib-rs`),
//! `pigz`-style chunk-parallel streaming, ZIP64 container, and macOS/Linux/Windows safe UNIX+DOS permissions.
#[cfg(test)]
use std::{fs, io, path::{Path, PathBuf}, time::{Duration, UNIX_EPOCH}};

/// Hardware-accelerated CRC-32 of `data` continuing `crc` (start with 0).
pub fn crc32(crc: u32, data: &[u8]) -> u32 {
    let mut h = crc32fast::Hasher::new_with_initial(crc);
    h.update(data);
    h.finalize()
}

mod deflate;
mod inflate;
mod made;
pub use made::Made;
mod names;
mod pick;
pub use pick::size_of;
mod read;
mod write;
#[cfg(test)]
use deflate::{CHUNK, deflate};
#[cfg(test)]
use inflate::inflate;
pub use read::{list_dir, safe_path, split_zip, dos_to_filetime, extract, extract_some, extract_some_with};
pub(crate) use write::{set_mtime, set_worker_below_normal};
pub use write::{Prepared, Writer, dos_time, prepare, prepare_bytes};
#[cfg(test)]
use names::{CP437_HIGH, decode_name};

/// Path relative to the ZIP root and whether it was stored without a './' prefix.
fn entry_path(name: &str) -> (&str, bool) {
    let plain = name.trim_start_matches('/');
    let mut path = plain;
    while let Some(rest) = path.strip_prefix("./") {
        path = rest.trim_start_matches('/');
    }
    (path, path == plain)
}

/// A name from an archive as Windows can store it: other systems allow `a?.txt`, `foo.` and `nul`.
fn plain_name(name: &str) -> String {
    let mut s: String = name.chars().map(|c| if c.is_control() || "<>\"|?*".contains(c) { '_' } else { c }).collect();
    if s.ends_with(['.', ' ']) {
        s.pop();
        s.push('_');
    }
    // Windows 10 also resolves device names followed by an extension, e.g. AUX.h.
    let stem = s.split('.').next().unwrap_or_default().trim_end_matches(' ');
    if winrust_common::files::is_device_name(stem) { s.insert(0, '_'); }
    s
}

/// Entries that differ only in case, repeat or were renamed to one name must not overwrite each other.
pub(crate) fn unused(path: std::path::PathBuf) -> std::path::PathBuf {
    match (path.parent(), path.file_name()) {
        (Some(d), Some(n)) if path.is_file() => crate::jobs::free_name(d, &n.to_string_lossy(), false),
        _ => path,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Read;

    fn sample(n: usize, seed: u32) -> Vec<u8> {
        // text-like data with repeats, so matches and several symbol lengths all occur
        let words = ["alpha", "beta", "gamma", "delta", "epsilon", " ", "\n", "0123456789", "zip"];
        let (mut s, mut v) = (seed, Vec::new());
        while v.len() < n {
            s = s.wrapping_mul(1664525).wrapping_add(1013904223);
            v.extend_from_slice(words[(s >> 24) as usize % words.len()].as_bytes());
            if s >> 20 & 7 == 0 {
                v.push((s >> 8) as u8);
            }
        }
        v.truncate(n);
        v
    }

    fn noise(n: usize) -> Vec<u8> {
        let mut s = 12345u32;
        (0..n).map(|_| { s = s.wrapping_mul(1103515245).wrapping_add(12345); (s >> 16) as u8 }).collect()
    }

    fn round(data: &[u8]) {
        let z = deflate(data);
        let mut back = vec![];
        let (crc, n) = inflate(&z[..], &mut back, &mut |_| true).unwrap();
        assert_eq!(back, data);
        assert_eq!((crc, n), (crc32(0, data), data.len() as u64));
    }

    #[test]
    fn crc_known_value() {
        assert_eq!(crc32(0, b"123456789"), 0xCBF4_3926);
        assert_eq!(crc32(crc32(0, b"1234"), b"56789"), 0xCBF4_3926);
    }

    #[test]
    fn deflate_round_trips() {
        round(b"");
        round(b"a");
        round(b"aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa");
        round(&sample(10_000, 1));
        round(&sample(3_000_000, 2)); // several chunks
        round(&noise(200_000)); // stored blocks
        round(&vec![7u8; 300_000]);
        let mut mixed = sample(100_000, 3);
        mixed.extend(noise(70_000));
        mixed.extend(sample(100_000, 4));
        round(&mixed);
    }

    #[test]
    fn overlapping_matches_repeat_the_last_bytes() {
        let mut runs = vec![];
        for (period, len) in [(1, 5000), (2, 777), (3, 1000), (4, 259), (7, 3), (100, 10_000), (258, 600)] {
            runs.extend((0..len).map(|k| (k % period) as u8 ^ period as u8));
            runs.extend(sample(50, period as u32));
        }
        round(&runs);
    }

    #[test]
    fn compresses_text_and_does_not_grow_noise() {
        let t = sample(1_000_000, 5);
        assert!(deflate(&t).len() < t.len() / 3, "text should shrink a lot");
        let n = noise(1_000_000);
        assert!(deflate(&n).len() < n.len() + 1000, "noise stays near its size");
    }

    fn tmp(tag: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("zipx-{tag}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&d);
        fs::create_dir_all(&d).unwrap();
        d
    }

    #[test]
    fn archive_round_trip_and_sizes() {
        let d = tmp("rt");
        fs::write(d.join("text.txt"), sample(500_000, 6)).unwrap();
        fs::write(d.join("noise.bin"), noise(100_000)).unwrap();
        fs::write(d.join("empty"), b"").unwrap();
        fs::write(d.join("big.txt"), sample(2_500_000, 7)).unwrap();
        let mut w = Writer::new(fs::File::create(d.join("o.zip")).unwrap());
        w.add_dir("dir", (0, 0x21)).unwrap();
        for n in ["text.txt", "noise.bin", "empty"] {
            w.add_prepared(prepare(format!("dir/{n}"), &d.join(n)).unwrap()).unwrap();
        }
        let mut seen = 0;
        w.add_stream("dir/big.txt".into(), &d.join("big.txt"), |n| { seen += n; true }).unwrap();
        assert_eq!(seen, 2_500_000);
        w.finish().unwrap();
        extract(&d.join("o.zip"), &d.join("back"), |_| {}, |_| true).unwrap();
        for n in ["text.txt", "noise.bin", "empty", "big.txt"] {
            assert_eq!(fs::read(d.join(n)).unwrap(), fs::read(d.join("back/dir").join(n)).unwrap(), "{n}");
        }
        let _ = fs::remove_dir_all(&d);
    }

    #[test]
    fn rejects_zip_slip_and_damage() {
        let o = Path::new(r"C:\x\out");
        assert!(safe_path(o, "../evil.txt").is_err());
        assert!(safe_path(o, r"a\..\..\evil.txt").is_err());
        assert!(safe_path(o, "C:/evil.txt").is_err());
        assert!(safe_path(o, "a:b.txt").is_err());
        assert_eq!(safe_path(o, "/abs/ok.txt").unwrap(), Some(o.join("abs").join("ok.txt")));
        assert_eq!(safe_path(o, "").unwrap(), None);
        // a flipped byte in the data is caught by the checksum or by the decoder
        let d = tmp("bad");
        fs::write(d.join("a.txt"), sample(50_000, 8)).unwrap();
        let mut w = Writer::new(fs::File::create(d.join("o.zip")).unwrap());
        w.add_prepared(prepare("a.txt".into(), &d.join("a.txt")).unwrap()).unwrap();
        w.finish().unwrap();
        let mut b = fs::read(d.join("o.zip")).unwrap();
        b[200] ^= 0x55;
        fs::write(d.join("bad.zip"), b).unwrap();
        assert!(extract(&d.join("bad.zip"), &d.join("out"), |_| {}, |_| true).is_err());
        assert!(extract(&d.join("a.txt"), &d.join("out2"), |_| {}, |_| true).is_err(), "not an archive");
        let _ = fs::remove_dir_all(&d);
    }

    #[test]
    fn matches_reach_across_chunks() {
        // the second chunk starts with the 20 KB that ended the first: the window carries over
        let tail = sample(20_000, 11);
        let mut d = sample(CHUNK - tail.len(), 12);
        d.extend(&tail);
        d.extend(&tail);
        d.extend(sample(5000, 13));
        round(&d);
        let (a, b) = (deflate(&d).len(), deflate(&d[..CHUNK]).len() + deflate(&d[CHUNK..]).len());
        assert!(a + 3_000 < b, "{a} vs {b}: the repeat should cost almost nothing");
    }

    #[test]
    fn random_looking_data_is_stored_fast() {
        let n = noise(3_000_000);
        let t = std::time::Instant::now();
        let z = deflate(&n);
        assert!(z.len() < n.len() + 400, "stored blocks add only headers");
        assert!(t.elapsed() < std::time::Duration::from_millis(500));
        round(&n);
    }

    #[test]
    fn stored_blocks_flush_and_cancel_mid_stream() {
        let n = noise(2_000_000);
        let z = deflate(&n);
        let (mut back, mut calls) = (Vec::new(), 0usize);
        let (crc, total) = inflate(&z[..], &mut back, &mut |_| {
            calls += 1;
            true
        }).unwrap();
        assert_eq!(back, n);
        assert_eq!(total, n.len() as u64);
        assert_eq!(crc, crc32(0, &n));
        assert!(calls >= 2, "expected mid-stream flushes for stored blocks, got {calls}");

        let mut seen = 0u64;
        let err = inflate(&z[..], &mut io::sink(), &mut |chunk| {
            seen += chunk;
            false
        }).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::Interrupted);
        assert!(seen > 0 && seen < n.len() as u64, "expected early cancel, saw {seen} bytes");
    }

    #[test]
    fn zip64_fields_with_a_small_limit() {
        let d = tmp("z64");
        fs::write(d.join("a.txt"), sample(5000, 21)).unwrap();
        fs::write(d.join("b.txt"), sample(9000, 22)).unwrap();
        let mut w = Writer::new(fs::File::create(d.join("o.zip")).unwrap()).with_limit(100);
        w.add_dir("dir", (0, 0x21)).unwrap();
        w.add_prepared(prepare("dir/a.txt".into(), &d.join("a.txt")).unwrap()).unwrap();
        w.add_stream("dir/b.txt".into(), &d.join("b.txt"), |_| true).unwrap(); // data descriptor with 8-byte sizes
        w.finish().unwrap();
        extract(&d.join("o.zip"), &d.join("back"), |_| {}, |_| true).unwrap();
        assert_eq!(fs::read(d.join("a.txt")).unwrap(), fs::read(d.join("back/dir/a.txt")).unwrap());
        assert_eq!(fs::read(d.join("b.txt")).unwrap(), fs::read(d.join("back/dir/b.txt")).unwrap());
        // an independent reader finds the same through the ZIP64 directory
        let mut z = zip::ZipArchive::new(fs::File::open(d.join("o.zip")).unwrap()).unwrap();
        for (n, f) in [("dir/a.txt", "a.txt"), ("dir/b.txt", "b.txt")] {
            let mut got = vec![];
            z.by_name(n).unwrap().read_to_end(&mut got).unwrap();
            assert_eq!(got, fs::read(d.join(f)).unwrap(), "{n}");
        }
        let _ = fs::remove_dir_all(&d);
    }

    #[test]
    fn an_archive_after_other_data_opens() {
        let d = tmp("sfx");
        fs::write(d.join("a.txt"), sample(5000, 23)).unwrap();
        for limit in [u32::MAX as u64, 100] { // 100: with a ZIP64 directory
            let mut w = Writer::new(fs::File::create(d.join("o.zip")).unwrap()).with_limit(limit);
            w.add_prepared(prepare("a.txt".into(), &d.join("a.txt")).unwrap()).unwrap();
            w.finish().unwrap();
            fs::write(d.join("sfx.zip"), [noise(3000), fs::read(d.join("o.zip")).unwrap()].concat()).unwrap();
            assert_eq!(list_dir(&d.join("sfx.zip"), "").unwrap().len(), 1, "limit {limit}");
            let out = d.join(format!("back{limit}"));
            extract(&d.join("sfx.zip"), &out, |_| {}, |_| true).unwrap();
            assert_eq!(fs::read(d.join("a.txt")).unwrap(), fs::read(out.join("a.txt")).unwrap(), "limit {limit}");
        }
        let _ = fs::remove_dir_all(&d);
    }

    #[test]
    fn streamed_entry_cd_matches_local_header() {
        let d = tmp("stream_cd");
        let small = sample(4_000, 40);
        let streamed = sample(12_000, 41);
        fs::write(d.join("small.txt"), &small).unwrap();
        fs::write(d.join("streamed.txt"), &streamed).unwrap();
        let mut w = Writer::new(fs::File::create(d.join("o.zip")).unwrap());
        w.add_dir("dir", (0, 0x21)).unwrap();
        w.add_prepared(prepare("dir/small.txt".into(), &d.join("small.txt")).unwrap()).unwrap();
        w.add_stream("dir/streamed.txt".into(), &d.join("streamed.txt"), |_| true).unwrap();
        w.finish().unwrap();

        // strict third-party extraction checks local vs central directory flags and version (#2863)
        let mut z = zip::ZipArchive::new(fs::File::open(d.join("o.zip")).unwrap()).unwrap();
        z.validate_header_consistency().unwrap();
        z.extract(d.join("third")).unwrap();
        assert_eq!(fs::read(d.join("third/dir/small.txt")).unwrap(), small);
        assert_eq!(fs::read(d.join("third/dir/streamed.txt")).unwrap(), streamed);

        // verify central directory version_needed and data descriptor flag directly
        let raw = fs::read(d.join("o.zip")).unwrap();
        let eocd = raw.windows(4).rposition(|w| w == 0x0605_4b50u32.to_le_bytes()).unwrap();
        let cd_start = u32::from_le_bytes(raw[eocd + 16..eocd + 20].try_into().unwrap()) as usize;
        let cd_count = u16::from_le_bytes(raw[eocd + 10..eocd + 12].try_into().unwrap()) as usize;
        let mut pos = cd_start;
        let mut seen = Vec::new();
        for _ in 0..cd_count {
            assert_eq!(&raw[pos..pos + 4], &0x0201_4b50u32.to_le_bytes());
            let ver = u16::from_le_bytes([raw[pos + 6], raw[pos + 7]]);
            let flags = u16::from_le_bytes([raw[pos + 8], raw[pos + 9]]);
            let nl = u16::from_le_bytes([raw[pos + 28], raw[pos + 29]]) as usize;
            let el = u16::from_le_bytes([raw[pos + 30], raw[pos + 31]]) as usize;
            let cl = u16::from_le_bytes([raw[pos + 32], raw[pos + 33]]) as usize;
            let name = std::str::from_utf8(&raw[pos + 46..pos + 46 + nl]).unwrap().to_string();
            seen.push((name, ver, flags));
            pos += 46 + nl + el + cl;
        }
        assert_eq!(seen, vec![
            ("dir/".to_string(), 20, 0x0800),
            ("dir/small.txt".to_string(), 20, 0x0800),
            ("dir/streamed.txt".to_string(), 45, 0x0808),
        ]);

        extract(&d.join("o.zip"), &d.join("back"), |_| {}, |_| true).unwrap();
        assert_eq!(fs::read(d.join("back/dir/small.txt")).unwrap(), small);
        assert_eq!(fs::read(d.join("back/dir/streamed.txt")).unwrap(), streamed);
        let _ = fs::remove_dir_all(&d);
    }

    #[test]
    fn times_survive_a_round_trip() {
        let d = tmp("time");
        fs::create_dir(d.join("sub")).unwrap();
        fs::write(d.join("sub/f.txt"), b"x").unwrap();
        let then = UNIX_EPOCH + Duration::from_secs(1_500_000_000); // 2017-07-14, even seconds
        let f = fs::OpenOptions::new().write(true).open(d.join("sub/f.txt")).unwrap();
        f.set_modified(then).unwrap();
        drop(f);
        set_mtime(&d.join("sub"), then);
        let mut w = Writer::new(fs::File::create(d.join("o.zip")).unwrap());
        w.add_dir("sub", dos_time(&d.join("sub"))).unwrap();
        w.add_prepared(prepare("sub/f.txt".into(), &d.join("sub/f.txt")).unwrap()).unwrap();
        w.finish().unwrap();
        extract(&d.join("o.zip"), &d.join("back"), |_| {}, |_| true).unwrap();
        for p in ["back/sub/f.txt", "back/sub"] {
            let got = fs::metadata(d.join(p)).unwrap().modified().unwrap();
            assert_eq!(got, then, "{p}");
        }
        let _ = fs::remove_dir_all(&d);
    }



    #[cfg(windows)]
    #[test]
    fn unflagged_gbk_names_on_chinese_windows() {
        let gbk = b"\xd7\xee\xd0\xc2\xb0\xe6.txt";
        assert_eq!(decode_name(gbk, 0, 936), "\u{6700}\u{65b0}\u{7248}.txt");
        assert_eq!(decode_name(gbk, 0, 437), "\u{256b}\u{3b5}\u{2568}\u{252c}\u{2591}\u{b5}.txt");
        assert_eq!(decode_name(b"caf\x82.txt", 0, 936), "caf\u{e9}.txt");
        assert_eq!(decode_name("\u{6700}\u{65b0}\u{7248}.txt".as_bytes(), 0x800, 936), "\u{6700}\u{65b0}\u{7248}.txt");
        assert_eq!(decode_name("\u{e9}.txt".as_bytes(), 0, 936), "\u{e9}.txt");
        assert_eq!(decode_name(b"caf\x82.txt", 0x800, 936), "caf\u{fffd}.txt");
    }

    #[cfg(windows)]
    #[test]
    fn unflagged_names_in_the_system_oem_code_page() {
        assert_eq!(decode_name(b"\x8f\xe0\xa8\xa2\xa5\xe2.txt", 0, 866), "Привет.txt");
        assert_eq!(decode_name(b"\xb7 table.txt", 0, 850), "À table.txt");
        assert_eq!(decode_name("Привет.txt".as_bytes(), 0, 866), "Привет.txt");
    }

    #[test]
    fn old_dos_names_and_cancel() {
        assert_eq!(CP437_HIGH.chars().count(), 128);
        assert_eq!(decode_name(&[0x82, b'a', 0x94], 0, 0), "éaö");
        assert_eq!(decode_name("é.txt".as_bytes(), 0, 0), "é.txt");
        assert_eq!(decode_name(&[b'a', 0xFF], 0x800, 0), "a\u{FFFD}");
        let d = tmp("cancel");
        fs::write(d.join("a.txt"), sample(3_000_000, 31)).unwrap();
        let mut w = Writer::new(fs::File::create(d.join("o.zip")).unwrap());
        w.add_prepared(prepare("a.txt".into(), &d.join("a.txt")).unwrap()).unwrap();
        w.finish().unwrap();
        let (mut total, mut seen) = (0, 0);
        let r = extract(&d.join("o.zip"), &d.join("out"), |t| total = t, |n| { seen += n; false });
        assert_eq!(r, Err("cancelled".to_string()));
        assert_eq!(total, 3_000_000);
        assert!(seen > 0 && seen < 3_000_000);
        let mut w = Writer::new(fs::File::create(d.join("p.zip")).unwrap());
        let e = w.add_stream("a.txt".into(), &d.join("a.txt"), |_| false).unwrap_err();
        assert_eq!(e.kind(), io::ErrorKind::Interrupted);
        let _ = fs::remove_dir_all(&d);
    }

    #[test]
    fn browsing_merges_mixed_paths_and_keeps_the_explicit_folder_time() {
        let d = tmp("browse_merge");
        let z = d.join("o.zip");
        let mut w = Writer::new(fs::File::create(&z).unwrap());
        w.add_dir(r"\root\café\one", (1, 0x21)).unwrap();
        w.add_dir("root/café", (2, 0x21)).unwrap();
        w.add_dir("root/café/two", (3, 0x21)).unwrap();
        w.add_dir("rooted/other", (4, 0x21)).unwrap();
        w.finish().unwrap();
        let rows = list_dir(&z, "/root/").unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!((rows[0].name.as_str(), rows[0].dir, rows[0].time), ("café", true, (2, 0x21)));
        assert_eq!(list_dir(&z, "root/café").unwrap().len(), 2);
        let _ = fs::remove_dir_all(&d);
    }

    fn dot_zip(tag: &str, files: &[(&str, &str)]) -> (PathBuf, PathBuf) {
        let d = tmp(tag);
        let z = d.join("o.zip");
        let mut w = Writer::new(fs::File::create(&z).unwrap());
        w.add_dir(".", (0, 0x21)).unwrap();
        for &(name, data) in files {
            fs::write(d.join("x"), data).unwrap();
            w.add_prepared(prepare(name.into(), &d.join("x")).unwrap()).unwrap();
        }
        w.finish().unwrap();
        (d, z)
    }

    #[test]
    fn browses_and_selects_entries_with_a_dot_prefix() {
        let (d, z) = dot_zip("dot_prefix", &[("./.hidden", "-"), (r".\./dir/file.txt", "abc")]);
        let names = |inner| list_dir(&z, inner).unwrap().into_iter().map(|i| i.name).collect::<Vec<_>>();
        assert_eq!(names(""), [".hidden", "dir"]);
        assert_eq!(names("dir"), ["file.txt"]);
        let pick = ["dir/file.txt".to_string()];
        assert_eq!(size_of(&z, &pick), 3);
        extract_some(&z, &pick, &d.join("out")).unwrap();
        assert_eq!(fs::read(d.join("out/file.txt")).unwrap(), b"abc");
        assert!(!d.join("out/.hidden").exists());
        let _ = fs::remove_dir_all(&d);
    }

    #[test]
    fn a_dot_prefix_does_not_shadow_the_exact_file() {
        let (d, z) = dot_zip("dot_alias", &[("./a", "-"), ("a", "AA"), ("b", "BBB"), ("./b", "-")]);
        let rows = list_dir(&z, "").unwrap();
        assert_eq!(rows.iter().map(|r| r.size).collect::<Vec<_>>(), [2, 3]);
        let pick = ["a".to_string(), "b".to_string()];
        assert_eq!(size_of(&z, &pick), 5);
        extract_some(&z, &pick, &d.join("out")).unwrap();
        assert_eq!(fs::read(d.join("out/a")).unwrap(), b"AA");
        assert_eq!(fs::read(d.join("out/b")).unwrap(), b"BBB");
        let _ = fs::remove_dir_all(&d);
    }

    #[test]
    fn browses_an_archive_like_folders() {
        let d = tmp("browse");
        for (n, c) in [("a.txt", "A"), ("b.txt", "BB")] {
            fs::write(d.join(n), c).unwrap();
        }
        let mut w = Writer::new(fs::File::create(d.join("o.zip")).unwrap());
        w.add_prepared(prepare("top.txt".into(), &d.join("a.txt")).unwrap()).unwrap();
        w.add_prepared(prepare("dir/sub/deep.txt".into(), &d.join("b.txt")).unwrap()).unwrap(); // no entry for dir/ or dir/sub/
        w.add_prepared(prepare("dir/mid.txt".into(), &d.join("a.txt")).unwrap()).unwrap();
        w.add_dir("empty", (0, 0x21)).unwrap();
        w.finish().unwrap();
        let z = d.join("o.zip");
        let names = |inner: &str| list_dir(&z, inner).unwrap().into_iter().map(|i| format!("{}{}", i.name, if i.dir { "/" } else { "" })).collect::<Vec<_>>();
        assert_eq!(names(""), ["dir/", "empty/", "top.txt"]);
        assert_eq!(names("dir"), ["mid.txt", "sub/"]);
        assert_eq!(names("dir/sub"), ["deep.txt"]);
        assert!(names("nope").is_empty());
        assert_eq!(list_dir(&z, "dir/sub").unwrap()[0].size, 1 + 1);
        // taking things out: a file, and (as another selection) a folder with what is in it, each under its own name
        extract_some(&z, &["dir/sub/deep.txt".to_string()], &d.join("o1")).unwrap();
        extract_some(&z, &["dir".to_string(), "top.txt".to_string()], &d.join("o2")).unwrap();
        assert_eq!(fs::read_to_string(d.join("o1/deep.txt")).unwrap(), "BB");
        assert_eq!(fs::read_to_string(d.join("o2/dir/sub/deep.txt")).unwrap(), "BB");
        assert!(d.join("o2/dir/mid.txt").is_file() && d.join("o2/top.txt").is_file() && !d.join("o2/empty").exists());
        // paths into the archive
        assert_eq!(split_zip(&z.join("dir").join("sub")), Some((z.clone(), "dir/sub".to_string())));
        assert_eq!(split_zip(&z), Some((z.clone(), String::new())));
        assert_eq!(split_zip(&d), None);
        let _ = fs::remove_dir_all(&d);
    }

    /// By hand: `cargo test -p rust-explorer --release zipx::tests::bench -- --ignored --nocapture`. Ours against the zip crate (miniz_oxide) on the repo's sources.
    #[test]
    #[ignore]
    fn bench() {
        use std::io::Write;
        let mut text = vec![];
        let mut stack = vec![PathBuf::from(r"..\\..\\plugins"), PathBuf::from(r"..\\..\\src")];
        while let Some(d) = stack.pop() {
            for e in fs::read_dir(d).into_iter().flatten().flatten() {
                let p = e.path();
                if p.is_dir() && p.file_name().is_some_and(|n| n != "target") {
                    stack.push(p);
                } else if p.extension().is_some_and(|x| x == "rs") {
                    text.extend(fs::read(p).unwrap());
                }
            }
        }
        let mut exe = fs::read(r"C:\Windows\System32\kernel32.dll").unwrap_or_default();
        exe.truncate(2 << 20);
        for (name, data) in [("sources", text), ("dll", exe), ("noise", noise(2 << 20))] {
            if data.is_empty() {
                continue;
            }
            let t = std::time::Instant::now();
            let ours = deflate(&data);
            let t_ours = t.elapsed();
            let t = std::time::Instant::now();
            let mut w = zip::ZipWriter::new(io::Cursor::new(vec![]));
            w.start_file("a", zip::write::SimpleFileOptions::default().compression_method(zip::CompressionMethod::Deflated)).unwrap();
            w.write_all(&data).unwrap();
            let theirs = w.finish().unwrap().into_inner().len();
            let t_theirs = t.elapsed();
            let t = std::time::Instant::now();
            let mut back = vec![];
            inflate(&ours[..], &mut back, &mut |_| true).unwrap();
            println!("BENCH {name} {} B: ours {} B in {:?} (inflate {:?}), zip crate {} B in {:?}", data.len(), ours.len(), t_ours, t.elapsed(), theirs, t_theirs);
        }
    }

    #[test]
    fn names_windows_cannot_store_are_unpacked_under_another() {
        let d = std::env::temp_dir().join(format!("winrust-zipnames-{}", std::process::id()));
        let _ = fs::remove_dir_all(&d);
        fs::create_dir_all(&d).unwrap();
        let mut w = Writer::new(fs::File::create(d.join("o.zip")).unwrap());
        fs::write(d.join("x"), "x").unwrap();
        for n in ["NUL", "q?.txt", "q*.txt", "dir./foo.", "aux.h", "ok.txt"] {
            w.add_prepared(prepare(n.into(), &d.join("x")).unwrap()).unwrap();
        }
        w.finish().unwrap();
        extract(&d.join("o.zip"), &d.join("out"), |_| {}, |_| true).unwrap();
        for n in ["_NUL", "q_.txt", "q_ (2).txt", "dir_/foo_", "_aux.h", "ok.txt"] {
            assert_eq!(fs::read_to_string(d.join("out").join(n)).unwrap(), "x", "{n}");
        }
        fs::remove_dir_all(&d).unwrap();
    }

    #[test]
    fn macos_safe_unix_permissions_and_dos_attributes() {
        let d = tmp("macos_perms");
        fs::write(d.join("doc.txt"), b"hello macOS").unwrap();
        fs::write(d.join("stream.txt"), sample(2_200_000, 77)).unwrap();
        let zpath = d.join("mac.zip");
        let mut w = Writer::new(fs::File::create(&zpath).unwrap());
        w.add_dir("folder", (0, 0x21)).unwrap();
        w.add_prepared(prepare("folder/doc.txt".into(), &d.join("doc.txt")).unwrap()).unwrap();
        w.add_stream_parallel("folder/stream.txt".into(), &d.join("stream.txt"), 4, |_| true).unwrap();
        w.finish().unwrap();

        // Check via independent zip crate (macOS Archive Utility & unzip read the exact same UNIX mode bits)
        let mut z = zip::ZipArchive::new(fs::File::open(&zpath).unwrap()).unwrap();
        z.validate_header_consistency().unwrap();
        assert_eq!(z.by_name("folder/").unwrap().unix_mode(), Some(0o040_755));
        assert_eq!(z.by_name("folder/doc.txt").unwrap().unix_mode(), Some(0o100_644));
        assert_eq!(z.by_name("folder/stream.txt").unwrap().unix_mode(), Some(0o100_644));

        // Check raw Central Directory: host OS = UNIX (3), UTF-8 flag (0x0800), DOS bits have no read-only (0x01)
        let raw = fs::read(&zpath).unwrap();
        let eocd = raw.windows(4).rposition(|w| w == 0x0605_4b50u32.to_le_bytes()).unwrap();
        let cd_start = u32::from_le_bytes(raw[eocd + 16..eocd + 20].try_into().unwrap()) as usize;
        let cd_count = u16::from_le_bytes(raw[eocd + 10..eocd + 12].try_into().unwrap()) as usize;
        let mut pos = cd_start;
        for _ in 0..cd_count {
            assert_eq!(&raw[pos..pos + 4], &0x0201_4b50u32.to_le_bytes());
            let made_by_os = raw[pos + 5];
            let flags = u16::from_le_bytes([raw[pos + 8], raw[pos + 9]]);
            let ext_attr = u32::from_le_bytes(raw[pos + 38..pos + 42].try_into().unwrap());
            let nl = u16::from_le_bytes([raw[pos + 28], raw[pos + 29]]) as usize;
            let el = u16::from_le_bytes([raw[pos + 30], raw[pos + 31]]) as usize;
            let cl = u16::from_le_bytes([raw[pos + 32], raw[pos + 33]]) as usize;
            let name = std::str::from_utf8(&raw[pos + 46..pos + 46 + nl]).unwrap();
            assert_eq!(made_by_os, 3, "UNIX host OS for {name}");
            assert_ne!(flags & 0x0800, 0, "UTF-8 flag for {name}");
            assert_eq!(ext_attr & 0x01, 0, "DOS read-only bit must never be set for {name}");
            if name.ends_with('/') {
                assert_eq!(ext_attr >> 16, 0o040_755);
                assert_eq!(ext_attr & 0xFFFF, 0x10);
            } else {
                assert_eq!(ext_attr >> 16, 0o100_644);
                assert_eq!(ext_attr & 0xFFFF, 0x20);
            }
            pos += 46 + nl + el + cl;
        }
        let _ = fs::remove_dir_all(&d);
    }

    #[test]
    fn parallel_stream_round_trips_exact_mixed_empty_and_cross_chunk_dict() {
        let d = tmp("par_stream");
        let exact_2m = sample(2 * CHUNK, 91);
        let mut mixed = sample(CHUNK + 123_456, 92);
        mixed.extend(noise(CHUNK + 77_777));
        mixed.extend(sample(CHUNK + 55_555, 93));
        // Cross-chunk dictionary test: last 20 KiB of chunk 0 repeated immediately at start of chunk 1
        let tail = sample(20_000, 94);
        let mut xchunk = sample(CHUNK - tail.len(), 95);
        xchunk.extend(&tail);
        xchunk.extend(&tail);
        xchunk.extend(sample(10_000, 96));

        fs::write(d.join("exact.bin"), &exact_2m).unwrap();
        fs::write(d.join("mixed.bin"), &mixed).unwrap();
        fs::write(d.join("xchunk.bin"), &xchunk).unwrap();
        fs::write(d.join("empty.bin"), b"").unwrap();

        let zpath = d.join("par.zip");
        let mut w = Writer::new(fs::File::create(&zpath).unwrap());
        for (name, file) in [("exact.bin", &exact_2m), ("mixed.bin", &mixed), ("xchunk.bin", &xchunk), ("empty.bin", &Vec::new())] {
            let mut seen = 0u64;
            w.add_stream_parallel(name.into(), &d.join(name), 4, |n| { seen += n; true }).unwrap();
            assert_eq!(seen, file.len() as u64, "{name}");
        }
        w.finish().unwrap();

        // Cross-verify with independent zip crate (strict header consistency + CRC + decompression)
        let mut z = zip::ZipArchive::new(fs::File::open(&zpath).unwrap()).unwrap();
        z.validate_header_consistency().unwrap();
        for (name, want) in [("exact.bin", &exact_2m), ("mixed.bin", &mixed), ("xchunk.bin", &xchunk), ("empty.bin", &Vec::new())] {
            let mut got = Vec::new();
            z.by_name(name).unwrap().read_to_end(&mut got).unwrap();
            assert_eq!(&got, want, "third-party mismatch for {name}");
        }
        // Verify dictionary seeding across chunk boundary shrinks the repeated 20 KiB tail
        let x_csize = z.by_name("xchunk.bin").unwrap().compressed_size() as usize;
        let separate = deflate(&xchunk[..CHUNK]).len() + deflate(&xchunk[CHUNK..]).len();
        assert!(x_csize + 3_000 < separate, "parallel dict seeding should compress cross-chunk repeat: {x_csize} vs {separate}");

        // Verify our own SIMD inflate extracts every file bit-for-bit
        extract(&zpath, &d.join("out"), |_| {}, |_| true).unwrap();
        for (name, want) in [("exact.bin", &exact_2m), ("mixed.bin", &mixed), ("xchunk.bin", &xchunk), ("empty.bin", &Vec::new())] {
            assert_eq!(&fs::read(d.join("out").join(name)).unwrap(), want, "our extract mismatch for {name}");
        }
        let _ = fs::remove_dir_all(&d);
    }
}
