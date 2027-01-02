//! The AV1 copy of the CI fixtures (`tests/fixtures/make.sh`), checked structurally: the copy
//! parses back, holds the kept frames at their source times, at the expected size and level,
//! key frames at every fragment start with the one sequence header, inter frames between them,
//! and the metadata OBUs. vidgate is the real gate; these checks stay small. Needs
//! `VIDCOPY_FIXTURES` (the directory `make.sh` wrote) and fails without it.
//!
//! A counting global allocator measures the peak heap, so a test that reads it runs alone
//! (`alone`): another test's allocations would count too. The other tests run in parallel
//! (`serial`).

use std::alloc::{GlobalAlloc, Layout, System};
use std::io::{self, Cursor, Read, Seek, SeekFrom};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{OnceLock, RwLock, RwLockReadGuard, RwLockWriteGuard};

use dovi::rpu::Rpu;
use dovi::rpu::ext::ExtMetadataBlock;
use vidcopy::{
    Error, Keep, KeepStage, Limits, Params, Pre, Unsupported, encode_av1, encode_av1_depth,
    encode_av1_unchecked, encode_av1_with, rate,
};

/// The heap in use and its peak, in bytes.
static CURRENT: AtomicUsize = AtomicUsize::new(0);
static PEAK: AtomicUsize = AtomicUsize::new(0);

struct Counting;

fn grew(n: usize) {
    let now = CURRENT.fetch_add(n, Ordering::Relaxed) + n;
    PEAK.fetch_max(now, Ordering::Relaxed);
}

// SAFETY: every call goes to `System` unchanged; the counters only observe it.
unsafe impl GlobalAlloc for Counting {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        let p = unsafe { System.alloc(layout) };
        if !p.is_null() {
            grew(layout.size());
        }
        p
    }

    unsafe fn alloc_zeroed(&self, layout: Layout) -> *mut u8 {
        let p = unsafe { System.alloc_zeroed(layout) };
        if !p.is_null() {
            grew(layout.size());
        }
        p
    }

    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        unsafe { System.dealloc(ptr, layout) };
        CURRENT.fetch_sub(layout.size(), Ordering::Relaxed);
    }

    unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, new_size: usize) -> *mut u8 {
        let p = unsafe { System.realloc(ptr, layout, new_size) };
        if !p.is_null() {
            if new_size >= layout.size() {
                grew(new_size - layout.size());
            } else {
                CURRENT.fetch_sub(layout.size() - new_size, Ordering::Relaxed);
            }
        }
        p
    }
}

#[global_allocator]
static ALLOC: Counting = Counting;

static SERIAL: RwLock<()> = RwLock::new(());

/// Held by every test that does not read the heap counters (a failed test does not stop the
/// others).
fn serial() -> RwLockReadGuard<'static, ()> {
    SERIAL.read().unwrap_or_else(|e| e.into_inner())
}

/// No other test runs: for a test that reads the heap counters.
fn alone() -> RwLockWriteGuard<'static, ()> {
    SERIAL.write().unwrap_or_else(|e| e.into_inner())
}

fn fixture(name: &str) -> Vec<u8> {
    let dir = std::env::var_os("VIDCOPY_FIXTURES").expect(
        "VIDCOPY_FIXTURES is not set: the fixtures are made in CI (tests/fixtures/make.sh)",
    );
    std::fs::read(PathBuf::from(dir).join(name)).expect(name)
}

/// The test cap of the milestone 4 input: short side 360.
fn cap360() -> Params {
    Params {
        short_side_cap: Some(360),
        ..Params::default()
    }
}

/// `encode_av1_unchecked` of `src`: what it returns and the body it wrote. The reported size is
/// the stored length.
fn unchecked(src: &[u8], params: &Params) -> Result<(vidcopy::Copied, Vec<u8>), Error> {
    let mut body = Vec::new();
    let c = encode_av1_unchecked(
        Cursor::new(src),
        &mut body,
        params,
        &Limits::default(),
        &AtomicBool::new(false),
    )?;
    let len = (c.head.len() + body.len()) as u64;
    assert_eq!(c.bytes, len, "reported bytes");
    Ok((c, body))
}

/// The stored copy of `src`: head, then body, without the keep check ([`unchecked`]): these tests
/// check the structure of a copy, and a small source's copy may save less than 20%
/// (`keep_original_under_20_percent`).
fn copy(src: &[u8], params: &Params) -> Result<Vec<u8>, Error> {
    let (c, body) = unchecked(src, params)?;
    Ok([c.head, body].concat())
}

/// The kept presentation times of the source's video track, by `rate::plan`.
fn kept(src: &[u8], params: &Params) -> Vec<i64> {
    let cancel = AtomicBool::new(false);
    let lim = isobmff::Limits::default();
    let movie = isobmff::parse_movie(src, &lim, &cancel).unwrap();
    let t = movie.video_track().unwrap();
    let pts: Vec<i64> = t
        .samples(Cursor::new(src), &lim, &cancel)
        .map(|s| s.unwrap().pts())
        .collect();
    let plan = rate::plan(
        pts.iter().map(|&p| i128::from(p)),
        t.timescale,
        params.full_frame_rate,
    )
    .unwrap();
    let mut sorted = pts;
    sorted.sort();
    sorted
        .into_iter()
        .zip(plan.kept)
        .filter_map(|(p, k)| k.then_some(p))
        .collect()
}

/// The first OBU of a sample (the sequence header in every key frame sample of a copy).
fn first_obu(s: &[u8]) -> &[u8] {
    let (mut size, mut shift, mut i) = (0usize, 0, 1);
    loop {
        let b = s[i];
        size |= usize::from(b & 0x7f) << shift;
        shift += 7;
        i += 1;
        if b & 0x80 == 0 {
            break;
        }
    }
    &s[..i + size]
}

/// `base_q_idx` of quality `q` (at most 85, av1's default quality) for 4:2:0 at `depth` bits:
/// `255 - (255 - k) * q / 85`, `k` 45 at 8 bits and 51 at 10 (av1 `src/enc/api.rs`). At the
/// default `q` 75: 70 and 75; at 60: 107 and 111; at 45: 144 and 147.
fn base_q_idx(q: u32, depth: u8) -> u8 {
    let k = if depth > 8 { 51 } else { 45 };
    (255 - (255 - k) * q / 85) as u8
}

/// The decoded frames, each frame's `base_q_idx` and the copy.
type Checked = (Vec<av1::Frame>, Vec<u8>, Vec<u8>);

/// Copies `name`, checks the structure and returns the decoded frames, each frame's
/// `base_q_idx` and the copy.
///
/// Prints one line for the CI log, `copy <name>: bytes <copy> source <source> lowered <n>
/// ratecap 0`: `lowered` counts the frames the encoder's rate cap coded below `q` (at `q - 15`
/// or `q - 30`, read from each frame's `base_q_idx`). A copy refused with `RateCap` prints
/// `bytes 0 ... lowered 0 ratecap 1` and fails.
fn check(name: &str, size: (u32, u32), level: u8) -> Checked {
    check_with(name, name, &cap360(), size, level)
}

/// [`check`] at `params`, the copy kept under `stem` ([`keep`]).
fn check_with(name: &str, stem: &str, params: &Params, size: (u32, u32), level: u8) -> Checked {
    let src = fixture(name);
    let want = kept(&src, params);
    let file = match copy(&src, params) {
        Err(Error::Unsupported(Unsupported::RateCap)) => {
            eprintln!(
                "copy {name}: bytes 0 source {} lowered 0 ratecap 1",
                src.len()
            );
            panic!("{name}: RateCap");
        }
        r => r.unwrap(),
    };
    let cancel = AtomicBool::new(false);
    let lim = isobmff::Limits::default();
    let movie = isobmff::parse_movie(&file, &lim, &cancel).unwrap();
    assert!(movie.fragmented);
    let source = isobmff::parse_movie(&src, &lim, &cancel).unwrap();
    assert_eq!(movie.tracks.len(), source.tracks.len(), "tracks");
    let t = movie.video_track().unwrap();
    let entry = &t.entries[0];
    assert_eq!(&entry.kind.0, b"av01");
    assert_eq!(entry.size, Some((size.0 as u16, size.1 as u16)));
    let av1c = entry.config().unwrap().range;
    assert_eq!(
        file[av1c.offset as usize + 1] & 0x1f,
        level,
        "seq_level_idx"
    );
    // The `configOBUs` after the four bytes: the sequence header OBU.
    let config = &bytes(&file, av1c)[4..];

    let samples: Vec<isobmff::Sample> = t
        .samples(Cursor::new(&file), &lim, &cancel)
        .map(Result::unwrap)
        .collect();
    assert_eq!(samples.len(), want.len(), "kept frames");
    assert!(samples[0].sync, "first sample");
    for (s, &p) in samples.iter().zip(&want) {
        assert_eq!(s.cto, 0);
        // A key frame: sample_depends_on 2, sample_is_depended_on 1, sync. An inter frame:
        // sample_depends_on 1, sample_is_depended_on 1, non-sync.
        let flags = if s.sync { 0x0240_0000 } else { 0x0141_0000 };
        assert_eq!(s.flags, Some(flags), "sample flags");
        assert_eq!(s.dts - samples[0].dts, p - want[0], "pts");
    }
    // Every fragment starts with a key frame.
    for (k, &m) in moofs(&file).iter().enumerate() {
        let first = samples.iter().find(|s| s.range.offset > m);
        assert!(first.expect("fragment without video").sync, "fragment {k}");
    }

    let mut dec = av1::Decoder::new(av1::Options::default(), av1::Limits::default());
    let mut reader = av1::HeaderReader::new(&av1::Limits::default());
    let mut frames = Vec::new();
    let mut q_idx = Vec::new();
    for s in &samples {
        let data = bytes(&file, s.range);
        let facts = reader
            .read_unit(data, av1::Format::Section5, &cancel)
            .unwrap();
        assert_eq!(facts.frames.len(), 1, "frames per sample");
        let fact = &facts.frames[0];
        q_idx.push(fact.base_q_idx);
        // Only a key frame carries the sequence header, the `av1C`'s.
        assert_eq!(facts.sequence_headers.len(), usize::from(s.sync));
        if s.sync {
            assert_eq!(first_obu(data), config, "sequence header");
        } else {
            // It refreshes a reference slot, so a later frame may depend on it.
            assert_ne!(fact.refresh_frame_flags, 0, "refresh_frame_flags");
        }
        let frame_type = u8::from(!s.sync);
        assert_eq!(fact.info.frame_type, frame_type, "frame type");
        let mut f = dec
            .decode_temporal_unit(data, av1::Format::Section5, &cancel)
            .unwrap();
        assert_eq!(f.len(), 1);
        let f = f.remove(0);
        assert_eq!((f.width, f.height), size);
        assert_eq!(f.frame_type, frame_type, "decoded frame type");
        frames.push(f);
    }
    // The rate cap codes a frame at `q`, `q - 15` or `q - 30`.
    let q = u32::from(params.q);
    let depth = frames[0].bit_depth;
    let steps = [q, q - 15, q - 30].map(|q| base_q_idx(q, depth));
    for (f, v) in q_idx.iter().enumerate() {
        assert!(steps.contains(v), "frame {f}: base_q_idx {v}");
    }
    let lowered = q_idx.iter().filter(|&&v| v != steps[0]).count();
    eprintln!(
        "copy {name}: bytes {} source {} lowered {lowered} ratecap 0",
        file.len(),
        src.len()
    );
    keep(stem, &file);
    (frames, q_idx, file)
}

/// Every checked copy is kept in `VIDCOPY_OUT` as `<stem>.av1.mp4`, for tools that read real
/// copies (the SSIMULACRA2 measurement, tests/fixtures/score.sh, and other checkers).
fn keep(name: &str, file: &[u8]) {
    if let Some(dir) = std::env::var_os("VIDCOPY_OUT") {
        let dir = PathBuf::from(dir);
        std::fs::create_dir_all(&dir).unwrap();
        let stem = name.split('.').next().unwrap();
        std::fs::write(dir.join(format!("{stem}.av1.mp4")), file).unwrap();
    }
}

/// x265's user data unregistered SEI (its version string), carried as private metadata `[5] ++`.
fn has_udu(f: &av1::Frame) -> bool {
    f.metadata
        .iter()
        .any(|m| m.metadata_type == 6 && m.payload.first() == Some(&5))
}

#[test]
fn m4_inter_with_b_frames() {
    let _g = serial();
    // 1280x720 at 60 to 640x360 at 30: AV1 level 2.1.
    let (frames, ..) = check("m4.mov", (640, 360), 1);
    assert_eq!(frames.len(), 60);
    assert!(has_udu(&frames[0]));
    assert_eq!(frames[0].color.color_primaries, 1);
    assert_eq!(frames[0].color.transfer_characteristics, 1);
    assert_eq!(frames[0].bit_depth, 8);
}

#[test]
fn m4a_all_intra() {
    let _g = serial();
    let (frames, ..) = check("m4a.mov", (640, 360), 1);
    assert_eq!(frames.len(), 60);
    assert!(has_udu(&frames[0]));
}

/// A gate retry `r` codes the copy at `q - 15r`: every frame's `base_q_idx` is that quality's
/// or the rate cap's 15 or 30 below it, and at least one frame is at `q - 15r` itself.
#[test]
fn gate_retry_codes_at_q_minus_15r() {
    let _g = serial();
    // 320x180 at 30, 8 bits, three frames.
    let src = fixture("unspec.mov");
    let (cancel, lim) = (AtomicBool::new(false), isobmff::Limits::default());
    for r in [1, 2] {
        let params = Params { r, ..cap360() };
        let file = copy(&src, &params).unwrap();
        let movie = isobmff::parse_movie(&file, &lim, &cancel).unwrap();
        let t = movie.video_track().unwrap();
        let mut reader = av1::HeaderReader::new(&av1::Limits::default());
        let q_idx: Vec<u8> = t
            .samples(Cursor::new(&file), &lim, &cancel)
            .map(|s| {
                let data = bytes(&file, s.unwrap().range);
                let facts = reader
                    .read_unit(data, av1::Format::Section5, &cancel)
                    .unwrap();
                facts.frames[0].base_q_idx
            })
            .collect();
        let q = u32::from(params.q) - 15 * r;
        let steps = [q, q - 15, q - 30].map(|q| base_q_idx(q, 8));
        for (f, v) in q_idx.iter().enumerate() {
            assert!(steps.contains(v), "r {r} frame {f}: base_q_idx {v}");
        }
        assert!(q_idx.contains(&steps[0]), "r {r}: {q_idx:?}");
    }
}

#[test]
fn hdr_hlg_metadata_on_every_frame() {
    let _g = serial();
    // 640x360 at 30 at cap 360: identity size, 10 bits, every frame kept.
    let (frames, ..) = check("hdr.mov", (640, 360), 1);
    assert_eq!(frames.len(), 30);
    // The BT.2020 1000/0.005 cd/m2 vector of docs/pipeline.md, and max-cll 1000,400.
    let mdcv: Vec<u8> = [46399u16, 19137, 11141, 52232, 8585, 3015, 20493, 21561]
        .iter()
        .flat_map(|v| v.to_be_bytes())
        .chain(256_000u32.to_be_bytes())
        .chain(82u32.to_be_bytes())
        .collect();
    for f in &frames {
        assert_eq!(f.bit_depth, 10);
        assert_eq!(f.color.transfer_characteristics, 18);
        let md = |t: u64| f.metadata.iter().find(|m| m.metadata_type == t);
        assert_eq!(md(2).unwrap().payload, mdcv);
        assert_eq!(md(1).unwrap().payload, [0x03, 0xe8, 0x01, 0x90]);
    }
}

#[test]
fn colour_codes_copied() {
    let _g = serial();
    // 320x180 at 30 at cap 360: identity size, level 2.0, every frame kept; the codes as the
    // source VUI gives them (2, 2, 2 as no colour description, which AV1 reads as 2).
    for (name, codes, depth) in [
        ("unspec.mov", (2, 2, 2), 8),
        ("bt601_625.mov", (5, 6, 5), 8),
        ("bt601_525.mov", (6, 6, 6), 8),
        ("pq.mov", (9, 16, 9), 10),
    ] {
        let (frames, _, file) = check(name, (320, 180), 0);
        assert_eq!(frames.len(), 3, "{name}");
        // The copy's `colr`: `nclx`, then primaries, transfer and matrix as `u16`.
        let (colr, _) = entry_child(&file, b"colr");
        assert_eq!(&file[colr + 8..colr + 12], b"nclx", "{name}");
        let code = |at: usize| u16::from_be_bytes([file[colr + at], file[colr + at + 1]]);
        let want = (u16::from(codes.0), u16::from(codes.1), u16::from(codes.2));
        assert_eq!((code(12), code(14), code(16)), want, "{name}");
        for f in &frames {
            let c = &f.color;
            assert_eq!(
                (
                    c.color_primaries,
                    c.transfer_characteristics,
                    c.matrix_coefficients
                ),
                codes,
                "{name}"
            );
            assert_eq!(f.bit_depth, depth, "{name}");
            // No mastering display (2) or content light level (1) in these sources.
            assert!(f.metadata.iter().all(|m| m.metadata_type > 2), "{name}");
        }
    }
}

#[test]
fn pq_hdr10_metadata() {
    let _g = serial();
    // The BT.2020 1000/0.005 cd/m2 vector of docs/pipeline.md, and max-cll 1000,400.
    let mdcv: Vec<u8> = [46399u16, 19137, 11141, 52232, 8585, 3015, 20493, 21561]
        .iter()
        .flat_map(|v| v.to_be_bytes())
        .chain(256_000u32.to_be_bytes())
        .chain(82u32.to_be_bytes())
        .collect();
    for name in ["pq_sei.mov", "pq_boxes.mov"] {
        let (frames, _, file) = check(name, (320, 180), 0);
        assert_eq!(frames.len(), 3, "{name}");
        for f in &frames {
            assert_eq!(f.color.transfer_characteristics, 16, "{name}");
            let md = |t: u64| f.metadata.iter().find(|m| m.metadata_type == t);
            assert_eq!(md(2).unwrap().payload, mdcv, "{name}");
            assert_eq!(md(1).unwrap().payload, [0x03, 0xe8, 0x01, 0x90], "{name}");
        }
        // x265 repeat-headers: the info SEI of the hvcC and of access unit 0 is one message.
        let udu = frames[0]
            .metadata
            .iter()
            .filter(|m| m.metadata_type == 6 && m.payload.first() == Some(&5))
            .count();
        assert_eq!(udu, 1, "{name}");
        if name == "pq_boxes.mov" {
            let src = entry_hdr_boxes(&fixture(name));
            assert_eq!(src[1][8..], [0x03, 0xe8, 0x01, 0x90], "source clli");
            assert_eq!(entry_hdr_boxes(&file), src, "copy");
        }
    }
}

/// The whole `mdcv` and `clli` boxes of the video sample entry of `file`.
fn entry_hdr_boxes(file: &[u8]) -> [Vec<u8>; 2] {
    let cancel = AtomicBool::new(false);
    let lim = isobmff::Limits::default();
    let m = isobmff::parse_movie(file, &lim, &cancel).unwrap();
    let entry = m.video_track().unwrap().entries[0].range;
    let kids = isobmff::children(Cursor::new(file), entry, &lim, &cancel).unwrap();
    [b"mdcv", b"clli"].map(|k| {
        let (_, e) = kids.iter().find(|(c, _)| &c.0 == k).expect("mdcv or clli");
        bytes(file, *e).to_vec()
    })
}

#[test]
fn hdr_boxes_kept_whole() {
    let _g = serial();
    let (frames, _, file) = check("hdr_boxes.mov", (640, 360), 1);
    assert_eq!(frames.len(), 3);
    // The recipe's values: G(13250,34500) B(7500,3000) R(34000,16000) WP(15635,16450), 1000
    // and 0.0001 cd/m2; MaxCLL 1000, MaxFALL 400.
    let mdcv: Vec<u8> = [0u8, 0, 0, 32]
        .into_iter()
        .chain(*b"mdcv")
        .chain(
            [13250u16, 34500, 7500, 3000, 34000, 16000, 15635, 16450]
                .iter()
                .flat_map(|v| v.to_be_bytes()),
        )
        .chain(10_000_000u32.to_be_bytes())
        .chain(1u32.to_be_bytes())
        .collect();
    let clli = vec![
        0u8, 0, 0, 12, b'c', b'l', b'l', b'i', 0x03, 0xe8, 0x01, 0x90,
    ];
    let src = entry_hdr_boxes(&fixture("hdr_boxes.mov"));
    assert_eq!(src, [mdcv, clli], "source");
    assert_eq!(entry_hdr_boxes(&file), src, "copy");
}

#[test]
fn audio_sample_tables_refused() {
    let _g = serial();
    // The audio `sgpd` (ffmpeg's AAC `roll` group) renamed to each sample table the copy does
    // not carry: the size is unchanged, so the file stays whole.
    let src = fixture("m4a_full.mp4");
    let cancel = AtomicBool::new(false);
    let lim = isobmff::Limits::default();
    let m = isobmff::parse_movie(&src, &lim, &cancel).unwrap();
    let a = m.tracks.iter().find(|t| &t.handler.0 == b"soun").unwrap();
    let (_, sgpd) = a
        .other_boxes
        .iter()
        .find(|(k, _)| &k.0 == b"sgpd")
        .expect("ffmpeg's AAC sgpd");
    let at = sgpd.offset as usize + 4;
    for kind in [
        b"sdtp", b"padb", b"stdp", b"subs", b"stps", b"stsh", b"saiz", b"saio",
    ] {
        let mut f = src.clone();
        f[at..at + 4].copy_from_slice(kind);
        let r = copy(&f, &cap360());
        assert_eq!(
            r.err(),
            Some(Error::Unsupported(Unsupported::SampleTable)),
            "{kind:?}"
        );
    }
}

#[test]
fn refused() {
    let _g = serial();
    let cases = [
        ("pq_mdcv_differ.mov", Unsupported::Colour),
        ("pq_boxes_differ.mov", Unsupported::Colour),
        ("two_video.mov", Unsupported::VideoTrackCount),
        ("audio.mov", Unsupported::AudioCodec("sample entry")),
    ];
    for (name, code) in cases {
        let r = copy(&fixture(name), &cap360());
        assert_eq!(r.err(), Some(Error::Unsupported(code)), "{name}");
    }
}

#[test]
fn malformed_sei_refused() {
    let _g = serial();
    // x265's user data unregistered SEI: prefix SEI NAL header 4E 01, payloadType 5. Each copy
    // (in the hvcC with a 2-byte length, in a sample with a 4-byte one) ends with the 0x80
    // trailing byte; 0x81 leaves the messages without exactly rbsp_trailing_bits.
    let mut f = fixture("m4a.mov");
    let mut patched = 0;
    for p in 4..f.len().saturating_sub(3) {
        if f[p..p + 3] != [0x4E, 0x01, 0x05] {
            continue;
        }
        let len2 = usize::from(u16::from_be_bytes([f[p - 2], f[p - 1]]));
        let len4 = u32::from_be_bytes([f[p - 4], f[p - 3], f[p - 2], f[p - 1]]) as usize;
        for len in [len2, len4] {
            if len > 3 && f.get(p + len - 1) == Some(&0x80) {
                f[p + len - 1] = 0x81;
                patched += 1;
                break;
            }
        }
    }
    assert!(patched > 0);
    let r = copy(&f, &cap360());
    assert_eq!(r.err(), Some(Error::Unsupported(Unsupported::Sei)));
}

const SEI: Option<Error> = Some(Error::Unsupported(Unsupported::Sei));

/// A suffix SEI NAL unit (type 40) with one message, after its 4-byte length.
fn suffix_sei(kind: u8, payload: &[u8]) -> Vec<u8> {
    sei_nal(40, kind, payload)
}

/// An SEI NAL unit of `nal_type` (39 prefix, 40 suffix) with one message, after its 4-byte
/// length.
fn sei_nal(nal_type: u8, kind: u8, payload: &[u8]) -> Vec<u8> {
    let mut nal = vec![nal_type << 1, 1, kind];
    nal.resize(nal.len() + payload.len() / 255, 0xFF);
    nal.push((payload.len() % 255) as u8);
    nal.extend(payload);
    nal.push(0x80);
    [&(nal.len() as u32).to_be_bytes()[..], &nal].concat()
}

/// A decoded picture hash SEI: `hash_type` (0 MD5, 1 CRC, 2 checksum), then `n` bytes of `v`.
/// Three planes take 6 bytes of CRC or 12 of checksum.
fn hash(hash_type: u8, n: usize, v: u8) -> Vec<u8> {
    suffix_sei(132, &[&[hash_type][..], &vec![v; n]].concat())
}

/// The error of a copy of `unspec.mov` after `edit` of sample `k` ([`edited_src`]).
fn edited(k: usize, edit: impl Fn(&mut Vec<u8>)) -> Option<Error> {
    copy(&edited_src(k, edit), &cap360()).err()
}

/// `unspec.mov` (3 pictures, each with the MD5 hash x265 writes) after `edit` of sample `k`.
/// The samples go into a new `mdat` at the end of the file.
fn edited_src(k: usize, edit: impl Fn(&mut Vec<u8>)) -> Vec<u8> {
    edited_file("unspec.mov", k, edit)
}

/// [`edited_src`] of `name`, a MOV of 3 video samples in one chunk and `moov` last.
fn edited_file(name: &str, k: usize, edit: impl Fn(&mut Vec<u8>)) -> Vec<u8> {
    let mut f = fixture(name);
    let cancel = AtomicBool::new(false);
    let lim = isobmff::Limits::default();
    let movie = isobmff::parse_movie(&f, &lim, &cancel).unwrap();
    let mut samples: Vec<Vec<u8>> = movie
        .video_track()
        .unwrap()
        .samples(Cursor::new(&f), &lim, &cancel)
        .map(|s| bytes(&f, s.unwrap().range).to_vec())
        .collect();
    edit(&mut samples[k]);

    // The payloads of `stsz` (version and flags, sample_size 0, 3 samples, their sizes) and
    // `stco` (version and flags, 1 chunk, its offset). `moov` is after the media data.
    let payload = |kind: &[u8; 4]| f.windows(4).rposition(|w| w == kind).unwrap() + 4;
    let (stsz, stco) = (payload(b"stsz"), payload(b"stco"));
    assert_eq!(f[stsz + 4..stsz + 12], [0, 0, 0, 0, 0, 0, 0, 3]);
    assert_eq!(f[stco + 4..stco + 8], [0, 0, 0, 1]);
    for (i, s) in samples.iter().enumerate() {
        let at = stsz + 12 + 4 * i;
        f[at..at + 4].copy_from_slice(&(s.len() as u32).to_be_bytes());
    }
    let data = samples.concat();
    let start = f.len() as u32 + 8;
    f[stco + 8..stco + 12].copy_from_slice(&start.to_be_bytes());
    f.extend((data.len() as u32 + 8).to_be_bytes());
    f.extend(b"mdat");
    f.extend(data);
    f
}

/// [`edited`] with `nals` after the second picture.
fn appended(nals: &[Vec<u8>]) -> Option<Error> {
    edited(1, |s| s.extend(nals.concat()))
}

/// Each video sample of the copy `file`: whether it is a sync sample, and whether it carries the
/// private metadata OBU (type 6) `private`.
fn sync_and_private(file: &[u8], private: &[u8]) -> Vec<(bool, bool)> {
    let cancel = AtomicBool::new(false);
    let lim = isobmff::Limits::default();
    let m = isobmff::parse_movie(file, &lim, &cancel).unwrap();
    let mut reader = av1::HeaderReader::new(&av1::Limits::default());
    let walk = m
        .video_track()
        .unwrap()
        .samples(Cursor::new(file), &lim, &cancel);
    walk.map(|s| {
        let s = s.unwrap();
        let data = bytes(file, s.range);
        let facts = reader
            .read_unit(data, av1::Format::Section5, &cancel)
            .unwrap();
        let carried = |m: &av1::Metadata| m.metadata_type == 6 && m.payload == private;
        (s.sync, facts.metadata.iter().any(carried))
    })
    .collect()
}

/// A persisting SEI message that changes makes the next kept frame a key frame. The copy of
/// `unspec.mov` (3 frames, all kept) has one key frame. With an alternative transfer
/// characteristics message (147) in band before the slices of sample 1, the picture of that
/// sample is a key frame and carries the message, as every later frame does; a frame after it
/// is an inter frame again.
#[test]
fn key_frame_on_a_persisting_change() {
    let _g = serial();
    let src = fixture("unspec.mov");
    let plain = copy(&src, &cap360()).unwrap();
    let none = [(true, false), (false, false), (false, false)];
    assert_eq!(sync_and_private(&plain, &[147, 18]), none);
    // The place of sample 1 (decode order) in presentation order.
    let cancel = AtomicBool::new(false);
    let lim = isobmff::Limits::default();
    let m = isobmff::parse_movie(&src, &lim, &cancel).unwrap();
    let walk = m
        .video_track()
        .unwrap()
        .samples(Cursor::new(&src), &lim, &cancel);
    let mut pts: Vec<i64> = walk.map(|s| s.unwrap().pts()).collect();
    let p1 = pts[1];
    pts.sort();
    let j = pts.iter().position(|&p| p == p1).unwrap();
    assert!(j > 0);
    let sei = sei_nal(39, 147, &[18]);
    let f = edited_src(1, |s| *s = [&sei[..], s.as_slice()].concat());
    let want: Vec<(bool, bool)> = (0..3).map(|i| (i == 0 || i == j, i >= j)).collect();
    let changed = copy(&f, &cap360()).unwrap();
    assert_eq!(sync_and_private(&changed, &[147, 18]), want);
}

/// `file` with the video `mdhd` timescale times `num / den`; nothing moves.
fn retimed(file: &[u8], num: u32, den: u32) -> Vec<u8> {
    let lim = isobmff::Limits::default();
    let m = isobmff::parse_movie(file, &lim, &AtomicBool::new(false)).unwrap();
    let mdhd = m.video_track().unwrap().mdhd.offset as usize;
    // The payload: version and flags, the creation and modification times (32 or 64 bits each),
    // then the timescale.
    let at = mdhd + if file[mdhd] == 0 { 12 } else { 20 };
    let ts = u32::from_be_bytes(file[at..at + 4].try_into().unwrap());
    assert!(ts.is_multiple_of(den), "timescale {ts}");
    let mut out = file.to_vec();
    out[at..at + 4].copy_from_slice(&(ts / den * num).to_be_bytes());
    out
}

/// `m4_8s.mov` read at 50 fps, and its copy at cap 360 ([`unchecked`]), made once.
fn retimed_copy() -> &'static (Vec<u8>, vidcopy::Copied, Vec<u8>) {
    static COPY: OnceLock<(Vec<u8>, vidcopy::Copied, Vec<u8>)> = OnceLock::new();
    COPY.get_or_init(|| {
        let src = retimed(&fixture("m4_8s.mov"), 5, 6);
        let (c, body) = unchecked(&src, &cap360()).unwrap();
        (src, c, body)
    })
}

/// Every fragment starts with a key frame, also where the key interval (60 frames) does not
/// reach: `m4_8s.mov` read at 50 fps keeps 25 fps, so each 2 s fragment holds 50 frames. The
/// key frames are the first frames of the 5 fragments and no others.
#[test]
fn key_frame_at_every_fragment_start() {
    let _g = serial();
    let (_, c, body) = retimed_copy();
    let file = [&c.head[..], body].concat();
    assert_eq!(fragments(&file), 5);
    let frames = sync_and_private(&file, &[]);
    assert_eq!(frames.len(), 240);
    for (i, &(sync, _)) in frames.iter().enumerate() {
        assert_eq!(sync, i.is_multiple_of(50), "frame {i}");
    }
}

/// The pre-check inputs (pipeline.md, Pre-check) of a copy at cap 360: `video_bytes` is the sum
/// of the source's video sample sizes, `copy_pixels` the copy's width x height x its sample
/// count, which is the rate plan's kept frames (`kept`), and `bit_depth` the source's. `pq.mov`
/// keeps every frame; `m4_8s.mov` read at 50 fps keeps 25 fps.
#[test]
fn pre_check_inputs() {
    let _g = serial();
    let cancel = AtomicBool::new(false);
    let lim = isobmff::Limits::default();
    let pq = fixture("pq.mov");
    let (pq_c, pq_body) = unchecked(&pq, &cap360()).unwrap();
    let (m4, m4_c, m4_body) = retimed_copy();
    for (name, src, c, body, depth) in [
        ("pq.mov", &pq, &pq_c, &pq_body, 10),
        ("m4_8s.mov x5/6", m4, m4_c, m4_body, 8),
    ] {
        let movie = isobmff::parse_movie(src, &lim, &cancel).unwrap();
        let video_bytes: u64 = movie
            .video_track()
            .unwrap()
            .samples(Cursor::new(src), &lim, &cancel)
            .map(|s| s.unwrap().range.length)
            .sum();
        let file = [&c.head[..], body].concat();
        let movie = isobmff::parse_movie(&file, &lim, &cancel).unwrap();
        let t = movie.video_track().unwrap();
        let (w, h) = t.entries[0].size.unwrap();
        let frames = t.samples(Cursor::new(&file), &lim, &cancel).count() as u64;
        // The rate plan's kept frames, counted apart from the pipeline.
        assert_eq!(frames, kept(src, &cap360()).len() as u64, "{name}");
        let want = Pre {
            video_bytes,
            copy_pixels: u64::from(w) * u64::from(h) * frames,
            bit_depth: depth,
        };
        eprintln!("{name}: {want:?}");
        assert_eq!(c.pre, want, "{name}");
    }
}

/// `unspec.mov` cut to its first sample in decode order: one-sample `stts`, `stsc`, `stsz` and
/// `stco`, and `ctts` and `stss` when it has them. `moov` is after the media data, so the sample
/// does not move.
fn one_frame() -> Vec<u8> {
    let mut f = fixture("unspec.mov");
    let cancel = AtomicBool::new(false);
    let lim = isobmff::Limits::default();
    let m = isobmff::parse_movie(&f, &lim, &cancel).unwrap();
    let t = m.video_track().unwrap();
    let s = t.samples(Cursor::new(&f), &lim, &cancel).next().unwrap();
    let s = s.unwrap();
    // After the version and flags of each table: its one entry, with the entry count.
    let entry = |kind: &[u8; 4]| -> Vec<u32> {
        match kind {
            b"stts" => vec![1, 1, s.duration],
            b"stsc" => vec![1, 1, 1, 1],
            b"stsz" => vec![0, 1, s.range.length as u32],
            b"stco" => vec![1, s.range.offset as u32],
            b"ctts" => vec![1, 1, s.cto as u32],
            b"stss" => vec![1, 1],
            _ => panic!("table {kind:?}"),
        }
    };
    // From the last, so the earlier tables do not move.
    for &(kind, e) in t.tables.iter().rev() {
        let at = e.offset as usize;
        let mut new = f[at..at + 12].to_vec();
        new.extend(entry(&kind.0).iter().flat_map(|w| w.to_be_bytes()));
        let size = new.len() as u32;
        new[..4].copy_from_slice(&size.to_be_bytes());
        f = replace_entry(&f, e, &new);
    }
    f
}

/// One kept frame: the encoder's timing then takes a gap of 1 s, which gives the level of no
/// gap. `unspec.mov` cut to one sample copies as one key frame at AV1 2.0, the level of 320x180.
#[test]
fn one_frame_copies() {
    let _g = serial();
    let file = copy(&one_frame(), &cap360()).unwrap();
    assert_eq!(sync_and_private(&file, &[]), [(true, false)]);
    let lim = isobmff::Limits::default();
    let m = isobmff::parse_movie(&file, &lim, &AtomicBool::new(false)).unwrap();
    let av1c = m.video_track().unwrap().entries[0].config().unwrap().range;
    assert_eq!(file[av1c.offset as usize + 1] & 0x1f, 0, "seq_level_idx");
}

#[test]
fn hashes_that_can_be_checked_copy() {
    let _g = serial();
    // Next to the MD5: the two other types, and an exact repeat.
    let crc = hash(1, 6, 7);
    assert_eq!(appended(&[crc.clone(), hash(2, 12, 7), crc]), None);
}

#[test]
fn two_hash_values_of_one_type_refused() {
    let _g = serial();
    assert_eq!(appended(&[hash(1, 6, 7), hash(1, 6, 7)]), None);
    assert_eq!(appended(&[hash(1, 6, 7), hash(1, 6, 8)]), SEI);
}

#[test]
fn hash_without_a_picture_refused() {
    let _g = serial();
    let crc = hash(1, 6, 7);
    // Before the first slice of a sample; after its picture it copies.
    assert_eq!(appended(std::slice::from_ref(&crc)), None);
    assert_eq!(edited(1, |s| *s = [&crc[..], s.as_slice()].concat()), SEI);
    // After an end of sequence NAL unit (type 36) on the last sample; before it, it copies.
    let eos = [0u8, 0, 0, 2, 36 << 1, 1];
    assert_eq!(edited(2, |s| s.extend([&crc[..], &eos].concat())), None);
    assert_eq!(edited(2, |s| s.extend([&eos[..], &crc].concat())), SEI);
}

#[test]
fn hash_of_a_wrong_length_refused() {
    let _g = serial();
    assert_eq!(appended(&[hash(1, 6, 7)]), None);
    // Part of a value, and one value for three planes.
    assert_eq!(appended(&[hash(1, 5, 7)]), SEI);
    assert_eq!(appended(&[hash(1, 2, 7)]), SEI);
}

#[test]
fn reserved_hash_type_refused() {
    let _g = serial();
    assert_eq!(appended(&[hash(2, 12, 7)]), None);
    assert_eq!(appended(&[hash(3, 12, 7)]), SEI);
}

/// A prefix or suffix SEI NAL unit of 40,000 empty filler messages (type 3): 80 KB that pass
/// hevc's default `max_metadata` of 1 MiB, which counts a `SeiMessage` for each.
fn fillers(nal_type: u8) -> Vec<u8> {
    let nal = [&[nal_type << 1, 1][..], &[3, 0].repeat(40_000), &[0x80]].concat();
    [&(nal.len() as u32).to_be_bytes()[..], &nal].concat()
}

#[test]
fn hash_past_1_mib_of_messages_checked() {
    let _g = serial();
    // The hash after the fillers is still read.
    assert_eq!(appended(&[fillers(40), hash(1, 6, 7)]), None);
    assert_eq!(appended(&[fillers(40), hash(1, 5, 7)]), SEI);
}

/// More than 1 MiB of SEI NAL units on a picture is refused, whatever the messages.
#[test]
fn sei_over_the_cap_refused() {
    let _g = serial();
    assert_eq!(appended(&[suffix_sei(3, &vec![0xFF; 1 << 20])]), SEI);
}

/// T.35 messages (type 4) the copy refuses: HDR10+, and the Dolby Vision prefix.
const HDR10_PLUS: [u8; 9] = [0xB5, 0x00, 0x3C, 0x00, 0x01, 0x04, 0x01, 0x55, 0x55];
const DOLBY_T35: [u8; 5] = [0xB5, 0x00, 0x3B, 0x01, 0x01];

/// 1 MiB of messages on a picture (hevc's default `max_metadata`) does not hide the ones after
/// it: a type outside the table is still refused, and a persisting one is still carried.
#[test]
fn sei_past_the_metadata_cap_is_not_dropped() {
    let _g = serial();
    let filler = fillers(39);
    // Without its MD5 hash (the last NAL unit), as most sources are: `strict_sei` refuses a hash
    // past the cap, which hides the drop.
    let before = |extra: &[&[u8]]| {
        let front = extra.concat();
        edited_src(1, |s| {
            let (at, _) = *nals(s).last().unwrap();
            assert_eq!(s[at] >> 1, 40, "suffix SEI");
            *s = [&front[..], &s[..at - 4]].concat();
        })
    };
    let transfer = sei_nal(39, 147, &[18]);
    let carried = |nals: &[&[u8]]| {
        let c = copy(&before(nals), &cap360()).unwrap();
        sync_and_private(&c, &[147, 18])
    };
    let refused = |nals: &[&[u8]]| copy(&before(nals), &cap360()).err();
    let (plus, dolby) = (sei_nal(39, 4, &HDR10_PLUS), sei_nal(39, 4, &DOLBY_T35));
    let dv = Some(Error::Unsupported(Unsupported::DolbyVision));
    assert_eq!(refused(&[&filler]), None);
    assert_eq!((refused(&[&plus]), refused(&[&dolby])), (SEI, dv));
    let hidden = (
        refused(&[&filler, &plus]),
        refused(&[&filler, &dolby]),
        carried(&[&filler, &transfer]),
    );
    assert_eq!(hidden, (SEI, dv, carried(&[&transfer])));
}

#[test]
fn hash_in_the_hvcc_copies() {
    let _g = serial();
    let mut f = fixture("unspec.mov");
    let (hvcc, _) = entry_child(&f, b"hvcC");
    let end = hvcc + u32::from_be_bytes([f[hvcc], f[hvcc + 1], f[hvcc + 2], f[hvcc + 3]]) as usize;
    // One more array at the end of the record: its type, one NAL unit, the 2-byte length.
    let sei = hash(1, 6, 7);
    let array = [&[0x80 | 40, 0, 1][..], &sei[2..]].concat();
    // numOfArrays, then the sizes of the box and its parents. `moov` is after the media data, so
    // no chunk moves.
    f[hvcc + 8 + 22] += 1;
    let mut at = hvcc + 8;
    for kind in [
        b"hvcC", b"hvc1", b"stsd", b"stbl", b"minf", b"mdia", b"trak", b"moov",
    ] {
        at = f[..at].windows(4).rposition(|w| w == kind).unwrap();
        let size = u32::from_be_bytes([f[at - 4], f[at - 3], f[at - 2], f[at - 1]]);
        let size = size + array.len() as u32;
        f[at - 4..at].copy_from_slice(&size.to_be_bytes());
    }
    f.splice(end..end, array);
    assert_eq!(copy(&f, &cap360()).err(), None);
}

/// The whole extent of the first `kind` child of the video sample entry of `file`, and the
/// entry's.
fn entry_child(file: &[u8], kind: &[u8; 4]) -> (usize, usize) {
    let cancel = AtomicBool::new(false);
    let lim = isobmff::Limits::default();
    let m = isobmff::parse_movie(file, &lim, &cancel).unwrap();
    let entry = m.video_track().unwrap().entries[0].range;
    let kids = isobmff::children(Cursor::new(file), entry, &lim, &cancel).unwrap();
    let (_, e) = kids.iter().find(|(c, _)| &c.0 == kind).expect("child");
    (e.offset as usize, entry.offset as usize)
}

/// `src` with `tail` after the last child of its video sample entry, the entry and its parents
/// grown to hold it (`moov` is after the media data, so no chunk moves). `config` is a child the
/// entry has.
fn grown(src: &[u8], config: &[u8; 4], tail: &[u8]) -> Vec<u8> {
    let (_, entry) = entry_child(src, config);
    let mut f = src.to_vec();
    let end = entry + u32::from_be_bytes(f[entry..entry + 4].try_into().unwrap()) as usize;
    resize_entry(&mut f, entry, tail.len() as i64);
    f.splice(end..end, tail.iter().copied());
    f
}

/// Adds `by` to the size of the video sample entry at `entry` and of each of its parents.
fn resize_entry(f: &mut [u8], entry: usize, by: i64) {
    let be = |f: &[u8], at: usize| u32::from_be_bytes(f[at..at + 4].try_into().unwrap());
    let mut at = entry + 8;
    let codec: [u8; 4] = f[entry + 4..entry + 8].try_into().unwrap();
    for kind in [&codec, b"stsd", b"stbl", b"minf", b"mdia", b"trak", b"moov"] {
        at = f[..at].windows(4).rposition(|w| w == kind).unwrap();
        let size = (i64::from(be(f, at - 4)) + by) as u32;
        f[at - 4..at].copy_from_slice(&size.to_be_bytes());
    }
}

/// The bytes after the last child of the video sample entry of `unspec.mov` (its `hvcC`): the
/// QuickTime terminator (exactly 4 zero bytes) copies; 4 non-zero bytes, and 1, 3, 5 or 7 bytes,
/// are `SampleEntryBox`.
#[test]
fn entry_tail() {
    let _g = serial();
    let src = fixture("unspec.mov");
    let with = |tail: &[u8]| copy(&grown(&src, b"hvcC", tail), &cap360()).err();
    assert_eq!(with(&[0; 4]), None);
    let refused = Some(Error::Unsupported(Unsupported::SampleEntryBox));
    assert_eq!(with(&[0, 0, 0, 1]), refused);
    for n in [1, 3, 5, 7] {
        assert_eq!(with(&vec![0; n]), refused, "{n}");
    }
}

// H.264 (`avc1`) sources.

/// `h264_full.mp4` is `m4_full.mp4` with H.264: B-frames, 120 of 240 frames kept, two fragments.
#[test]
fn h264_b_frames_with_audio() {
    let _g = serial();
    audio_and_raw("h264_full.mp4", 120, 2);
}

/// Two slices a picture, cropped, the codes from the VUI.
#[test]
fn h264_cropped_multi_slice() {
    let _g = serial();
    let (frames, ..) = check("h264_slices.mov", (320, 180), 0);
    assert_eq!(frames.len(), 3);
    assert!(has_udu(&frames[0]));
    for f in &frames {
        let c = &f.color;
        assert_eq!(
            (
                c.color_primaries,
                c.transfer_characteristics,
                c.matrix_coefficients
            ),
            (1, 1, 1)
        );
        assert_eq!(f.bit_depth, 8);
    }
}

/// The matrix of the first `tkhd` (version 0).
fn tkhd_matrix(file: &[u8]) -> &[u8] {
    let at = file.windows(4).position(|w| w == b"tkhd").unwrap() + 4;
    assert_eq!(file[at], 0, "tkhd version");
    &file[at + 40..at + 76]
}

#[test]
fn h264_rotation_kept() {
    let _g = serial();
    let (_, _, file) = check("h264_rot.mov", (320, 180), 0);
    let src = fixture("h264_rot.mov");
    assert_eq!(tkhd_matrix(&file), tkhd_matrix(&src));
    let plain = fixture("h264_slices.mov");
    assert_ne!(tkhd_matrix(&src), tkhd_matrix(&plain), "rotated");
}

#[test]
fn h264_refused() {
    let _g = serial();
    let code = |f: &[u8]| copy(f, &cap360()).err();
    // High 10 is a profile of its own.
    assert_eq!(
        code(&fixture("h264_hi10.mov")),
        Some(Error::Unsupported(Unsupported::ChromaOrDepth))
    );
    // vidcopy refuses interlace, the decoder takes it: an interlaced `fiel`, if the muxer wrote
    // one, is made progressive here, so the probe does not refuse the entry first.
    let mut f = fixture("h264_i.mov");
    if let Some(at) = f.windows(4).rposition(|w| w == b"fiel") {
        f[at + 4..at + 6].copy_from_slice(&[1, 0]);
    }
    assert_eq!(code(&f), Some(Error::Unsupported(Unsupported::Codec)));
    // A progressive SPS before it in the record, with the same id: the probe reads that one and
    // the decoder the interlaced one, so the pictures are refused.
    let avcc = child_box(&f, b"avcC");
    let (at, entry) = entry_child(&f, b"avcC");
    let slices = child_box(&fixture("h264_slices.mov"), b"avcC");
    // The box header (8), the record's first 5 bytes, the SPS count, then the first SPS's length.
    let sps = 16 + usize::from(u16::from_be_bytes([slices[14], slices[15]]));
    let mut both = [&avcc[..14], &slices[14..sps], &avcc[14..]].concat();
    both[13] += 1;
    let n = both.len() as u32;
    both[..4].copy_from_slice(&n.to_be_bytes());
    resize_entry(&mut f, entry, both.len() as i64 - avcc.len() as i64);
    f.splice(at..at + avcc.len(), both);
    assert_eq!(code(&f), Some(Error::Unsupported(Unsupported::Codec)));
    // The second picture without its second slice: not copied with a hole.
    let f = edited_file("h264_slices.mov", 1, |s| {
        let (at, _) = *nals(s).last().unwrap();
        s.truncate(at - 4);
    });
    assert_eq!(
        code(&f),
        Some(Error::Malformed("picture not covered by its slices"))
    );
}

/// The whole `kind` child of the video sample entry of `file`.
fn child_box(file: &[u8], kind: &[u8; 4]) -> Vec<u8> {
    let (at, _) = entry_child(file, kind);
    let n = u32::from_be_bytes(file[at..at + 4].try_into().unwrap()) as usize;
    file[at..at + n].to_vec()
}

/// Each entry takes its own codec record only: an `hvc1` entry with an `avcC` as well, and an
/// `avc1` entry with an `hvcC` as well, are `SampleEntryBox`; an `avc1` entry with a Dolby
/// Vision record is `DolbyVision`.
#[test]
fn codec_record_of_the_other_codec_refused() {
    let _g = serial();
    let (hevc, avc) = (fixture("unspec.mov"), fixture("h264_slices.mov"));
    let (avcc, hvcc) = (child_box(&avc, b"avcC"), child_box(&hevc, b"hvcC"));
    let dvvc = boxed(b"dvvC", &[0; 24]);
    let code = |f: Vec<u8>| copy(&f, &cap360()).err();
    let entry = Some(Error::Unsupported(Unsupported::SampleEntryBox));
    assert_eq!(code(grown(&hevc, b"hvcC", &avcc)), entry);
    assert_eq!(code(grown(&avc, b"avcC", &hvcc)), entry);
    assert_eq!(
        code(grown(&avc, b"avcC", &dvvc)),
        Some(Error::Unsupported(Unsupported::DolbyVision))
    );
}

/// `name` (a video-only MOV with `moov` last) with the video samples `gone` (decode numbers from
/// 0) taken out of its media data and sample tables. The others keep their decode and
/// presentation times, but the first one kept is decoded at 0.
fn without_samples(name: &str, gone: std::ops::Range<usize>) -> Vec<u8> {
    let mut f = fixture(name);
    let cancel = AtomicBool::new(false);
    let lim = isobmff::Limits::default();
    let movie = isobmff::parse_movie(&f, &lim, &cancel).unwrap();
    let kept: Vec<isobmff::Sample> = movie
        .video_track()
        .unwrap()
        .samples(Cursor::new(&f), &lim, &cancel)
        .map(Result::unwrap)
        .enumerate()
        .filter_map(|(i, s)| (!gone.contains(&i)).then_some(s))
        .collect();
    let n = kept.len() as u32;
    // A box of version 0, no flags, and `words`.
    let table = |kind: &[u8; 4], words: Vec<u32>| {
        let words: Vec<u8> = words.iter().flat_map(|w| w.to_be_bytes()).collect();
        boxed(kind, &[&[0; 4][..], &words].concat())
    };
    let (mut stts, mut ctts, mut stss) = (vec![n], vec![n], vec![0]);
    let mut stsz = vec![0, n];
    for (i, s) in kept.iter().enumerate() {
        let delta = kept
            .get(i + 1)
            .map_or(s.duration, |next| (next.dts - s.dts) as u32);
        stts.extend([1, delta]);
        ctts.extend([1, s.cto as u32]);
        stsz.push(s.range.length as u32);
        if s.sync {
            stss.push(i as u32 + 1);
        }
    }
    stss[0] = stss.len() as u32 - 1;
    let data: Vec<u8> = kept
        .iter()
        .flat_map(|s| bytes(&f, s.range).to_vec())
        .collect();

    let at = |f: &[u8], kind: &[u8; 4]| f.windows(4).rposition(|w| w == kind).unwrap() - 4;
    let size = |f: &[u8], at: usize| u32::from_be_bytes(f[at..at + 4].try_into().unwrap()) as usize;
    let (stbl, stsd) = (at(&f, b"stbl"), at(&f, b"stsd"));
    let new = boxed(
        b"stbl",
        &[
            f[stsd..stsd + size(&f, stsd)].to_vec(),
            table(b"stts", stts),
            table(b"ctts", ctts),
            table(b"stsc", vec![1, 1, n, 1]),
            table(b"stsz", stsz),
            table(b"stco", vec![1, 0]),
            table(b"stss", stss),
        ]
        .concat(),
    );
    let old = size(&f, stbl);
    for kind in [b"moov", b"trak", b"mdia", b"minf"] {
        let p = at(&f, kind);
        let resized = (size(&f, p) + new.len() - old) as u32;
        f[p..p + 4].copy_from_slice(&resized.to_be_bytes());
    }
    f.splice(stbl..stbl + old, new);
    let stco = at(&f, b"stco") + 16;
    let start = f.len() as u32 + 8;
    f[stco..stco + 4].copy_from_slice(&start.to_be_bytes());
    f.extend(boxed(b"mdat", &data));
    f
}

/// A reference picture lost from the media data and the sample tables: every sample left gives
/// one picture in presentation order, and the B picture would be decoded from the wrong one.
#[test]
fn h264_lost_reference_refused() {
    let _g = serial();
    let code = |gone| copy(&without_samples("h264_gap.mov", gone), &cap360()).err();
    assert_eq!(code(0..0), None);
    // Decode order I P B: the P picture.
    assert_eq!(code(1..2), Some(Error::Malformed("frame_num gap")));
}

/// An open GOP cut at its second I picture: the B picture before it in presentation order refers
/// to a picture that is gone.
#[test]
fn h264_open_gop_start_refused() {
    let _g = serial();
    let src = fixture("h264_open.mov");
    let cancel = AtomicBool::new(false);
    let lim = isobmff::Limits::default();
    let movie = isobmff::parse_movie(&src, &lim, &cancel).unwrap();
    let samples: Vec<isobmff::Sample> = movie
        .video_track()
        .unwrap()
        .samples(Cursor::new(&src), &lim, &cancel)
        .map(Result::unwrap)
        .collect();
    let cut = (1..samples.len()).find(|&i| samples[i].sync).unwrap();
    let first = bytes(&src, samples[cut].range);
    assert!(
        nals(first).iter().all(|&(at, _)| first[at] & 0x1F != 5),
        "not an IDR picture"
    );
    assert!(
        samples[cut..].iter().any(|s| s.pts() < samples[cut].pts()),
        "a leading picture"
    );
    let code = |gone| copy(&without_samples("h264_open.mov", gone), &cap360()).err();
    assert_eq!(code(0..0), None);
    assert_eq!(code(0..cut), Some(Error::Unsupported(Unsupported::Codec)));
}

/// A sample aspect ratio other than 1:1 in the VUI is kept only by a `pasp` of the same ratio.
#[test]
fn h264_sample_aspect_ratio() {
    let _g = serial();
    let src = fixture("h264_sar.mov");
    let file = copy(&src, &cap360()).unwrap();
    assert_eq!(child_box(&file, b"pasp"), child_box(&src, b"pasp"));
    let refused = Some(Error::Unsupported(Unsupported::SampleEntryBox));
    let (at, entry) = entry_child(&src, b"pasp");
    // A `pasp` of 1:1, not the VUI's ratio.
    let mut square = src.clone();
    square[at + 8..at + 16].copy_from_slice(&[0, 0, 0, 1, 0, 0, 0, 1]);
    assert_eq!(copy(&square, &cap360()).err(), refused);
    // No `pasp`.
    let mut none = src.clone();
    let n = child_box(&src, b"pasp").len();
    resize_entry(&mut none, entry, -(n as i64));
    none.drain(at..at + n);
    assert_eq!(copy(&none, &cap360()).err(), refused);
}

/// The same for HEVC, where walk C also checks the SPS in the samples: `tapt.mov` (4:3 in the VUI
/// and `pasp`) without a `pasp` of that ratio, or with a 3:2 SPS in band, is refused.
#[test]
fn hevc_sample_aspect_ratio() {
    let _g = serial();
    let src = fixture("tapt.mov");
    assert_eq!(copy(&src, &cap360()).err(), None);
    let refused = Some(Error::Unsupported(Unsupported::SampleEntryBox));
    let (at, entry) = entry_child(&src, b"pasp");
    // A `pasp` of 1:1, not the VUI's ratio.
    let mut square = src.clone();
    square[at + 8..at + 16].copy_from_slice(&[0, 0, 0, 1, 0, 0, 0, 1]);
    assert_eq!(copy(&square, &cap360()).err(), refused);
    // No `pasp`.
    let mut none = src.clone();
    let n = child_box(&src, b"pasp").len();
    resize_entry(&mut none, entry, -(n as i64));
    none.drain(at..at + n);
    assert_eq!(copy(&none, &cap360()).err(), refused);
    // The `hvcC` SPS agrees with the `pasp`, one before the first slice does not. It is the
    // `hvcC` SPS with `aspect_ratio_idc` 14 made 15: the one bit flip that reads that way.
    let hvcc = child_box(&src, b"hvcC")[8..].to_vec();
    let at = hvcc.windows(2).position(|w| w == [0x42, 0x01]).unwrap();
    let len = usize::from(u16::from_be_bytes([hvcc[at - 2], hvcc[at - 1]]));
    let ratio = |f: &[u8]| {
        let info = hevc::probe_hvcc(f, &hevc::Limits::default()).ok()?;
        Some(((info.width, info.height), info.vui?.aspect_ratio_idc))
    };
    assert_eq!(ratio(&hvcc), Some(((640, 360), 14)));
    let sps = (0..len * 8)
        .find_map(|bit| {
            let mut f = hvcc.clone();
            f[at + bit / 8] ^= 0x80 >> (bit % 8);
            (ratio(&f) == Some(((640, 360), 15))).then(|| f[at..at + len].to_vec())
        })
        .unwrap();
    let sps = [&(len as u32).to_be_bytes()[..], &sps].concat();
    let f = edited_file("tapt.mov", 0, |s| *s = [&sps[..], s.as_slice()].concat());
    assert_eq!(copy(&f, &cap360()).err(), refused);
}

#[test]
fn source_entry_disagrees() {
    let _g = serial();
    // The MOV `colr` is nclc (1, 1, 1), the MP4 one nclx (1, 1, 1, limited); the VUI is the same.
    // Payload after the 8-byte header: colour type, primaries, transfer, matrix, nclx range.
    let src = fixture("m4a.mov");
    let (colr, entry) = entry_child(&src, b"colr");
    assert_eq!(&src[colr + 8..colr + 12], b"nclc");
    for at in [12, 14, 16] {
        let mut f = src.clone();
        f[colr + at + 1] = 9;
        let r = copy(&f, &cap360());
        assert_eq!(
            r.err(),
            Some(Error::Unsupported(Unsupported::Colour)),
            "{at}"
        );
    }
    // VisualSampleEntry width and height at 32 and 34 of the whole box: 1282 and 722.
    for at in [32, 34] {
        let mut f = src.clone();
        f[entry + at + 1] = f[entry + at + 1].wrapping_add(2);
        let r = copy(&f, &cap360());
        assert_eq!(
            r.err(),
            Some(Error::Unsupported(Unsupported::SampleEntryBox)),
            "{at}"
        );
    }
    // hvcC payload (after the 8-byte header) bytes 1..13 against the SPS: x265 keyint=1 Main
    // Intra, idc 4, flag[4] only, constraints from 0x9FA8. Setting flag[3], idc 4 to 1, or
    // clearing the intra constraint bit (37) in the hvcC only, is SampleEntryBox.
    let (hvcc, _) = entry_child(&src, b"hvcC");
    assert_eq!(src[hvcc + 9], 0x04);
    assert_eq!(src[hvcc + 10], 0x08);
    assert_eq!(&src[hvcc + 14..hvcc + 16], [0x9F, 0xA8]);
    for (at, byte) in [
        (10, src[hvcc + 10] | 0x10),
        (9, 1),
        (15, src[hvcc + 15] & !0x20),
    ] {
        let mut f = src.clone();
        f[hvcc + at] = byte;
        let r = copy(&f, &cap360());
        assert_eq!(
            r.err(),
            Some(Error::Unsupported(Unsupported::SampleEntryBox)),
            "{at}"
        );
    }
    let src = fixture("m4a_full.mp4");
    let (colr, _) = entry_child(&src, b"colr");
    assert_eq!(&src[colr + 8..colr + 12], b"nclx");
    let mut f = src.clone();
    f[colr + 18] |= 0x80;
    let r = copy(&f, &cap360());
    assert_eq!(
        r.err(),
        Some(Error::Unsupported(Unsupported::Colour)),
        "full range"
    );
}

#[test]
fn small_budget_is_limit_exceeded() {
    let _g = serial();
    let src = fixture("m4a.mov");
    let mut body = Vec::new();
    let limits = Limits {
        max_alloc: 600 << 20,
        ..Limits::default()
    };
    let r = encode_av1(
        Cursor::new(&src),
        &mut body,
        &cap360(),
        &limits,
        &AtomicBool::new(false),
    );
    assert_eq!(r, Err(Error::LimitExceeded));
    assert!(body.is_empty());
}

/// The whole bytes of `e` in `file`.
fn bytes(file: &[u8], e: isobmff::Extent) -> &[u8] {
    &file[e.offset as usize..][..e.length as usize]
}

/// The boxes of one level that the copy carries (`udta`, `uuid`, and `meta` outside a `udta`),
/// whole, in file order.
fn raw_level(file: &[u8], level: &isobmff::RawBoxes) -> Vec<Vec<u8>> {
    let mut at: Vec<isobmff::Extent> = level
        .udta
        .iter()
        .chain(&level.uuid)
        .copied()
        .chain(level.meta.iter().filter(|m| !m.in_udta).map(|m| m.whole))
        .collect();
    at.sort_by_key(|e| e.offset);
    at.iter().map(|&e| bytes(file, e).to_vec()).collect()
}

/// The fragments of a copy: after `sidx` the file is `moof`/`mdat` pairs, and `sidx` has one
/// reference per pair, covering it exactly and starting with a SAP of type 1. The count.
fn fragments(file: &[u8]) -> usize {
    let mut boxes: Vec<(&[u8], usize)> = Vec::new();
    let mut at = 0;
    while at < file.len() {
        let size = u32::from_be_bytes(file[at..at + 4].try_into().unwrap()) as usize;
        assert!(size >= 8, "box size");
        boxes.push((&file[at + 4..at + 8], size));
        at += size;
    }
    let i = boxes.iter().position(|b| b.0 == b"sidx").expect("sidx");
    let sidx = &file[boxes[..i].iter().map(|b| b.1).sum::<usize>()..][..boxes[i].1];
    // Box header, version and flags, reference_ID, timescale, earliest_presentation_time and
    // first_offset (32 or 64 bits each), reserved.
    let n_at = 8 + 4 + 4 + 4 + if sidx[8] == 0 { 8 } else { 16 } + 2;
    let count = usize::from(u16::from_be_bytes([sidx[n_at], sidx[n_at + 1]]));
    let (pairs, rest) = boxes[i + 1..].as_chunks::<2>();
    assert!(rest.is_empty(), "moof without mdat");
    assert_eq!(count, pairs.len(), "sidx reference count");
    for (k, [moof, mdat]) in pairs.iter().enumerate() {
        assert_eq!((moof.0, mdat.0), (&b"moof"[..], &b"mdat"[..]));
        let r = &sidx[n_at + 2 + 12 * k..][..12];
        let size = u32::from_be_bytes([r[0], r[1], r[2], r[3]]);
        assert_eq!(size >> 31, 0, "reference_type");
        assert_eq!(size as usize, moof.1 + mdat.1, "referenced_size");
        assert_eq!(r[8] >> 4, 0b1001, "starts_with_SAP 1, SAP_type 1");
    }
    count
}

/// The offsets of the top-level `moof` boxes of a copy.
fn moofs(file: &[u8]) -> Vec<u64> {
    let mut out = Vec::new();
    let mut at = 0;
    while at < file.len() {
        let size = u32::from_be_bytes(file[at..at + 4].try_into().unwrap()) as usize;
        assert!(size >= 8, "box size");
        if &file[at + 4..at + 8] == b"moof" {
            out.push(at as u64);
        }
        at += size;
    }
    out
}

/// The shown frames, the kind of each sample and the copy of a depth 1 copy.
type Depth1 = (Vec<av1::Frame>, Vec<Kind>, Vec<u8>);

/// What a sample of a depth 1 copy holds.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Kind {
    /// A key frame.
    Key,
    /// A hidden frame, then a shown one (unit A); the next sample is a `Show`.
    Group,
    /// A `show_existing_frame` of the hidden frame (unit B).
    Show,
    /// One shown inter frame: the frame held when a key frame or the end came.
    Lone,
}

/// Copies `name` at depth 1 (`encode_av1_depth`) and checks the units as samples: the `av1C`
/// level `level`; one sample per kept frame, at its source time; every fragment starts with a
/// key frame; each sample's kind, flags and shown frame; every kept frame decoded once. Returns
/// the shown frames, the kind of each sample and the copy, kept as `<stem>.av1.mp4`.
fn check_depth1(name: &str, stem: &str, size: (u32, u32), level: u8) -> Depth1 {
    let src = fixture(name);
    let params = cap360();
    let want = kept(&src, &params);
    let mut body = Vec::new();
    let c = encode_av1_depth(
        Cursor::new(&src),
        &mut body,
        &params,
        &Limits::default(),
        &AtomicBool::new(false),
        1,
    )
    .unwrap();
    let file = [c.head, body].concat();
    let cancel = AtomicBool::new(false);
    let lim = isobmff::Limits::default();
    let movie = isobmff::parse_movie(&file, &lim, &cancel).unwrap();
    let t = movie.video_track().unwrap();
    let av1c = t.entries[0].config().unwrap().range;
    assert_eq!(
        file[av1c.offset as usize + 1] & 0x1f,
        level,
        "seq_level_idx"
    );
    let samples: Vec<isobmff::Sample> = t
        .samples(Cursor::new(&file), &lim, &cancel)
        .map(Result::unwrap)
        .collect();
    assert_eq!(samples.len(), want.len(), "one sample per kept frame");
    for (s, &p) in samples.iter().zip(&want) {
        assert_eq!(s.cto, 0);
        assert_eq!(s.dts - samples[0].dts, p - want[0], "pts");
    }
    // Every fragment starts with a key frame.
    for (k, &m) in moofs(&file).iter().enumerate() {
        let first = samples.iter().find(|s| s.range.offset > m);
        assert!(first.expect("fragment without video").sync, "fragment {k}");
    }
    let mut dec = av1::Decoder::new(av1::Options::default(), av1::Limits::default());
    let mut reader = av1::HeaderReader::new(&av1::Limits::default());
    let (mut frames, mut kinds, mut decoded) = (Vec::new(), Vec::new(), 0);
    for (i, s) in samples.iter().enumerate() {
        let data = bytes(&file, s.range);
        let facts = reader
            .read_unit(data, av1::Format::Section5, &cancel)
            .unwrap();
        let (kind, flags) = match facts.frames.as_slice() {
            [f] if s.sync => {
                assert!(f.info.show_frame, "sample {i}");
                (Kind::Key, 0x0240_0000)
            }
            [f] if f.info.show_existing_frame => (Kind::Show, 0x0181_0000),
            [f] => {
                assert!(f.info.show_frame, "sample {i}");
                (Kind::Lone, 0x0141_0000)
            }
            [hidden, f] => {
                assert!(!hidden.info.show_frame, "sample {i}");
                assert!(f.info.show_frame, "sample {i}");
                (Kind::Group, 0x0141_0000)
            }
            n => panic!("sample {i}: {} frames", n.len()),
        };
        assert_eq!(s.flags, Some(flags), "sample {i} flags");
        // A group is followed by the sample that shows its hidden frame, and only by it.
        let after_group = kinds.last() == Some(&Kind::Group);
        assert_eq!(kind == Kind::Show, after_group, "sample {i}: {kind:?}");
        decoded += facts
            .frames
            .iter()
            .filter(|f| !f.info.show_existing_frame)
            .count();
        let mut f = dec
            .decode_temporal_unit(data, av1::Format::Section5, &cancel)
            .unwrap();
        assert_eq!(f.len(), 1, "shown frames of sample {i}");
        let f = f.remove(0);
        assert_eq!((f.width, f.height), size);
        frames.push(f);
        kinds.push(kind);
    }
    assert_ne!(kinds.last(), Some(&Kind::Group), "a group without its show");
    assert_eq!(decoded, want.len(), "decoded frames");
    keep(stem, &file);
    (frames, kinds, file)
}

/// The Dolby Vision 8.4 source at depth 1 (kept as `dv84_h1.av1.mp4`): 48 frames of one fragment,
/// the last inter frame (the 47th is odd) coded alone at the end flush. Each shown frame carries
/// its own source RPU in the unit that shows it, so the T.35 payloads are the depth 0 copy's.
#[test]
fn depth1_dolby_vision() {
    let _g = serial();
    let (frames, kinds, file) = check_depth1("dv84.mp4", "dv84_h1", (256, 144), 0);
    assert_eq!(frames.len(), 48);
    assert!(kinds.contains(&Kind::Group));
    assert_eq!(kinds.last(), Some(&Kind::Lone));
    let rpus = source_rpus(&fixture("dv84.mp4"));
    assert_eq!(t35s(&frames), expected(&rpus, &[true; 48], None).0);
    assert_eq!(copy_dvvc(&file), dvvc_l1());
}

/// `m4_8s.mov` at depth 1: 240 frames in 4 fragments at level 3.0 (the depth lifts 640x360 at 30
/// fps from 2.1 to 3.0, `levels_at_depth`). The frame held when a fragment's key frame comes is
/// coded alone, first: no group is left open before a key frame, and a lone frame comes out.
#[test]
fn depth1_key_boundaries_and_level() {
    let _g = serial();
    let (frames, kinds, file) = check_depth1("m4_8s.mov", "m4_8s_h1", (640, 360), 4);
    assert_eq!(frames.len(), 240);
    assert_eq!(fragments(&file), 4);
    assert!(kinds.contains(&Kind::Group));
    assert!(kinds.contains(&Kind::Lone));
}

/// The AAC and raw-box copy of `name`: the video as for the video-only fixtures; the audio
/// samples, `mp4a` entry and raw boxes byte for byte; the audio edit the source's; the
/// audio interleaved at each of the `frags` fragment cuts.
fn audio_and_raw(name: &str, n_frames: usize, frags: usize) {
    let (frames, _, file) = check(name, (640, 360), 1);
    assert_eq!(frames.len(), n_frames);
    assert!(has_udu(&frames[0]));
    let src = fixture(name);
    let cancel = AtomicBool::new(false);
    let lim = isobmff::Limits::default();
    let s = isobmff::parse_movie(&src, &lim, &cancel).unwrap();
    let c = isobmff::parse_movie(&file, &lim, &cancel).unwrap();
    assert_eq!(c.tracks.len(), 2);
    let soun = |m: &isobmff::Movie| m.tracks.iter().position(|t| &t.handler.0 == b"soun");
    let sa = &s.tracks[soun(&s).unwrap()];
    let ca = &c.tracks[soun(&c).unwrap()];
    assert_eq!(ca.id, sa.id);
    assert_eq!(&ca.entries[0].kind.0, b"mp4a");
    assert_eq!(
        bytes(&file, ca.entries[0].range),
        bytes(&src, sa.entries[0].range),
        "mp4a entry"
    );
    let walk = |t: &isobmff::Track, f: &[u8]| -> Vec<isobmff::Sample> {
        t.samples(Cursor::new(f), &lim, &cancel)
            .map(Result::unwrap)
            .collect()
    };
    let (ss, cs) = (walk(sa, &src), walk(ca, &file));
    assert!(!ss.is_empty());
    assert_eq!(cs.len(), ss.len(), "audio samples");
    for (x, y) in cs.iter().zip(&ss) {
        assert_eq!(bytes(&file, x.range), bytes(&src, y.range), "audio sample");
        assert_eq!(x.duration, y.duration);
    }
    // One edit with the length of the source's: an end trim stays.
    assert_eq!(sa.edits.len(), 1);
    assert!(sa.edits[0].segment_duration > 0);
    assert_eq!(ca.edits, sa.edits, "audio edit");
    assert!(!s.moov.udta.is_empty(), "ffmpeg's MP4 udta");
    assert_eq!(raw_level(&file, &c.top), raw_level(&src, &s.top), "top");
    assert_eq!(raw_level(&file, &c.moov), raw_level(&src, &s.moov), "moov");
    for t in &s.tracks {
        let ct = c.track(t.id).unwrap();
        assert_eq!(raw_level(&file, &ct.raw), raw_level(&src, &t.raw), "trak");
    }
    // Each fragment starts with a sync sample (`check`); a fragment is 2 s from the first kept
    // frame.
    assert_eq!(fragments(&file), frags);
    let at = moofs(&file);
    assert_eq!(at.len(), frags);
    let frag = |x: &isobmff::Sample| {
        at.partition_point(|&m| m <= x.range.offset)
            .checked_sub(1)
            .expect("sample before the first moof")
    };
    // The source pts of each fragment's first video sample (copy sample i is kept frame i).
    let want = kept(&src, &cap360());
    let cv = walk(c.video_track().unwrap(), &file);
    assert_eq!(cv.len(), want.len());
    let mut first: Vec<Option<i64>> = vec![None; frags];
    for (x, &p) in cv.iter().zip(&want) {
        first[frag(x)].get_or_insert(p);
    }
    let first: Vec<i64> = first.into_iter().map(|p| p.expect("no video")).collect();
    // The interleave rule on source times: an audio sample in fragment f decodes before the
    // first video pts of fragment f + 1, and not before that of fragment f.
    let vts = i128::from(s.video_track().unwrap().timescale);
    let ats = i128::from(sa.timescale);
    let before = |dts: i64, pts: i64| i128::from(dts) * vts < i128::from(pts) * ats;
    for (x, y) in cs.iter().zip(&ss) {
        let f = frag(x);
        if let Some(&p) = first.get(f + 1) {
            assert!(before(y.dts, p), "audio after the cut, fragment {f}");
        }
        if f > 0 {
            assert!(
                !before(y.dts, first[f]),
                "audio before the cut, fragment {f}"
            );
        }
    }
}

#[test]
fn m4_full_audio_and_raw_boxes() {
    let _g = serial();
    // 240 frames at 60 in 4 s: 120 kept at 30, two fragments.
    audio_and_raw("m4_full.mp4", 120, 2);
}

#[test]
fn m4a_full_audio_and_raw_boxes() {
    let _g = serial();
    audio_and_raw("m4a_full.mp4", 60, 1);
}

/// `m4a_full.mp4` with a second audio track, as an iPhone spatial audio video has one: the AAC
/// `trak` again with id 9, the entry type `apac` and no `esds` (no real `apac` file is at hand,
/// and only the entry's version is read). Without `apac_first` it follows the AAC track, which has
/// a `fall` reference to it; with it, the layout reported for camera files: the `apac` track comes
/// first and has the `fall` reference to the AAC track.
fn with_apac(src: &[u8], apac_first: bool) -> Vec<u8> {
    let size = |f: &[u8], p: usize| u32::from_be_bytes(f[p..p + 4].try_into().unwrap()) as usize;
    let find = |f: &[u8], k: &[u8; 4]| f.windows(4).position(|w| w == k).unwrap();
    let mut moov = 0;
    while &src[moov + 4..moov + 8] != b"moov" {
        moov += size(src, moov);
    }
    assert_eq!(moov + size(src, moov), src.len(), "moov is last");
    let mut p = moov + 8;
    let (at, mut aac) = loop {
        let trak = &src[p..p + size(src, p)];
        if &trak[4..8] == b"trak" && trak.windows(4).any(|w| w == b"soun") {
            break (p, trak.to_vec());
        }
        p += trak.len();
    };
    let old_len = aac.len();
    let mut apac = aac.clone();
    let tkhd = find(&apac, b"tkhd");
    assert_eq!(apac[tkhd + 4], 0, "tkhd version");
    let aac_id = apac[tkhd + 16..tkhd + 20].to_vec();
    apac[tkhd + 16..tkhd + 20].copy_from_slice(&9u32.to_be_bytes());
    let entry = find(&apac, b"mp4a");
    apac[entry..entry + 4].copy_from_slice(b"apac");
    let esds = find(&apac, b"esds");
    apac[esds..esds + 4].copy_from_slice(b"dapa");
    let (referrer, id) = if apac_first {
        (&mut apac, aac_id)
    } else {
        (&mut aac, 9u32.to_be_bytes().to_vec())
    };
    referrer.extend_from_slice(&boxed(b"tref", &boxed(b"fall", &id)));
    let n = referrer.len() as u32;
    referrer[..4].copy_from_slice(&n.to_be_bytes());
    let traks = if apac_first { [apac, aac] } else { [aac, apac] };
    let mut out = src.to_vec();
    out.splice(at..at + old_len, traks.concat());
    let n = (out.len() - moov) as u32;
    out[moov..moov + 4].copy_from_slice(&n.to_be_bytes());
    out
}

#[test]
fn apac_track_is_copied() {
    check_apac_copy(false);
}

#[test]
fn apac_first_track_is_copied() {
    check_apac_copy(true);
}

#[test]
fn apac_version_2_refused() {
    let _g = serial();
    let mut src = with_apac(&fixture("m4a_full.mp4"), true);
    // The version is 12 bytes after the entry type.
    let entry = src.windows(4).position(|w| w == b"apac").unwrap();
    src[entry + 12..entry + 14].copy_from_slice(&2u16.to_be_bytes());
    let refused = Error::Unsupported(Unsupported::AudioCodec("apac version"));
    assert_eq!(copy(&src, &cap360()).err(), Some(refused));
}

fn check_apac_copy(apac_first: bool) {
    let _g = serial();
    let src = with_apac(&fixture("m4a_full.mp4"), apac_first);
    let file = copy(&src, &cap360()).unwrap();
    let cancel = AtomicBool::new(false);
    let lim = isobmff::Limits::default();
    let s = isobmff::parse_movie(&src, &lim, &cancel).unwrap();
    let c = isobmff::parse_movie(&file, &lim, &cancel).unwrap();
    assert_eq!(trefs(&file, &c), trefs(&src, &s), "tref");
    type Sound = (u32, u32, Vec<u8>, Vec<Vec<u8>>);
    let sounds = |m: &isobmff::Movie, f: &[u8]| -> Vec<Sound> {
        let walk = |t: &isobmff::Track| -> Vec<Vec<u8>> {
            t.samples(Cursor::new(f), &lim, &cancel)
                .map(|x| bytes(f, x.unwrap().range).to_vec())
                .collect()
        };
        m.tracks
            .iter()
            .filter(|t| &t.handler.0 == b"soun")
            .map(|t| {
                let entry = bytes(f, t.entries[0].range).to_vec();
                (t.id, t.flags, entry, walk(t))
            })
            .collect()
    };
    let (ss, cs) = (sounds(&s, &src), sounds(&c, &file));
    assert_eq!(cs, ss);
    let kinds: Vec<&[u8]> = cs.iter().map(|(_, _, entry, _)| &entry[4..8]).collect();
    let mut want = [b"mp4a", b"apac"];
    if apac_first {
        want.reverse();
        assert_eq!(cs[0].1 & 1, 1, "apac enabled");
    }
    assert_eq!(kinds, want);
}

/// `file` with the bytes of the box `e` (the audio sample entry) replaced by `new`, and the size of
/// every box around it corrected. The media data must not move: `moov` is last, or the file is
/// fragmented with offsets from each `moof`.
fn replace_entry(file: &[u8], e: isobmff::Extent, new: &[u8]) -> Vec<u8> {
    let (at, len) = (e.offset as usize, e.length as usize);
    let mut out = file.to_vec();
    let mut p = 0;
    while p < at {
        let size = u32::from_be_bytes(file[p..p + 4].try_into().unwrap()) as usize;
        assert!(size >= 8, "box size");
        if p + size <= at {
            p += size;
            continue;
        }
        let grown = (size + new.len() - len) as u32;
        out[p..p + 4].copy_from_slice(&grown.to_be_bytes());
        // The `stsd` children follow its version, flags and entry count.
        p += if &file[p + 4..p + 8] == b"stsd" {
            16
        } else {
            8
        };
    }
    assert_eq!(p, at);
    out.splice(at..at + len, new.iter().copied());
    out
}

/// The only audio track of `m`.
fn sound(m: &isobmff::Movie) -> &isobmff::Track {
    let mut t = m.tracks.iter().filter(|t| &t.handler.0 == b"soun");
    let first = t.next().expect("audio track");
    assert!(t.next().is_none());
    first
}

/// The audio sample entry of `file`, whole, and where it is.
fn sound_entry(file: &[u8]) -> (Vec<u8>, isobmff::Extent) {
    let lim = isobmff::Limits::default();
    let m = isobmff::parse_movie(file, &lim, &AtomicBool::new(false)).unwrap();
    let e = sound(&m).entries[0].range;
    (bytes(file, e).to_vec(), e)
}

/// A whole box.
fn boxed(kind: &[u8; 4], payload: &[u8]) -> Vec<u8> {
    [&(payload.len() as u32 + 8).to_be_bytes()[..], kind, payload].concat()
}

/// The QuickTime version 2 sound description of the version 1 `mp4a` entry `v1`, for 48 kHz and
/// `channels`, with the same children (the 72 fixed bytes of QTFF's `SoundDescriptionV2`).
fn version_2(v1: &[u8], channels: u32) -> Vec<u8> {
    assert_eq!(v1[16..18], [0, 1], "version");
    let mut p = v1[8..16].to_vec();
    // Version, revision, vendor, then the fixed channel count, sample size, compression ID, packet
    // size and sample rate.
    p.extend([0, 2, 0, 0, 0, 0, 0, 0]);
    p.extend([0, 3, 0, 16, 0xFF, 0xFE, 0, 0, 0, 1, 0, 0]);
    p.extend(72u32.to_be_bytes());
    p.extend(48000f64.to_be_bytes());
    p.extend(channels.to_be_bytes());
    p.extend(0x7F00_0000u32.to_be_bytes());
    // Bits per channel, format flags, bytes per packet, frames per packet.
    for v in [0u32, 0, 0, 1024] {
        p.extend(v.to_be_bytes());
    }
    p.extend(&v1[52..]);
    boxed(b"mp4a", &p)
}

/// The ISO entry of a QuickTime entry at 48 kHz whose children start at `kids`: the fixed fields of
/// version 0, then the children with `wave` replaced by the `esds` it holds.
fn version_0(qt: &[u8], kids: usize, channels: u16) -> Vec<u8> {
    let children = |b: &[u8]| -> Vec<Vec<u8>> {
        let (mut out, mut p) = (Vec::new(), 0);
        while p < b.len() {
            let size = u32::from_be_bytes(b[p..p + 4].try_into().unwrap()) as usize;
            out.push(b[p..p + size].to_vec());
            p += size;
        }
        out
    };
    let mut p = qt[8..16].to_vec();
    p.extend([0; 8]);
    p.extend(channels.to_be_bytes());
    p.extend([0, 16, 0, 0, 0, 0]);
    p.extend((48000u32 << 16).to_be_bytes());
    let mut waves = 0;
    for c in children(&qt[kids..]) {
        if &c[4..8] == b"wave" {
            waves += 1;
            let inner = children(&c[8..]);
            p.extend(inner.iter().find(|k| &k[4..8] == b"esds").unwrap());
        } else {
            p.extend(c);
        }
    }
    assert_eq!(waves, 1, "wave");
    boxed(b"mp4a", &p)
}

/// The copy of a QuickTime AAC source `name`, kept with its source for the macOS job: the entry is
/// the version 0 rewrite, and the samples, their durations and the presented times are the
/// source's.
fn quicktime_copy(name: &str, src: &[u8], kids: usize, channels: u16) {
    let file = copy(src, &cap360()).unwrap();
    keep(name, &file);
    let (entry, _) = sound_entry(src);
    let (got, _) = sound_entry(&file);
    assert_eq!(got, version_0(&entry, kids, channels), "{name}: entry");
    let cancel = AtomicBool::new(false);
    let lim = isobmff::Limits::default();
    let s = isobmff::parse_movie(src, &lim, &cancel).unwrap();
    let c = isobmff::parse_movie(&file, &lim, &cancel).unwrap();
    let (sa, ca) = (sound(&s), sound(&c));
    let walk = |t: &isobmff::Track, f: &[u8]| -> Vec<isobmff::Sample> {
        t.samples(Cursor::new(f), &lim, &cancel)
            .map(Result::unwrap)
            .collect()
    };
    let (ss, cs) = (walk(sa, src), walk(ca, &file));
    assert_eq!(cs.len(), ss.len(), "{name}: samples");
    for (x, y) in cs.iter().zip(&ss) {
        assert_eq!(bytes(&file, x.range), bytes(src, y.range), "{name}: sample");
        assert_eq!(x.duration, y.duration, "{name}: duration");
    }
    // The edit list is the source's, an empty edit included, and the samples keep their times.
    assert_eq!(s.timescale, c.timescale, "{name}: movie timescale");
    assert_eq!(ca.edits, sa.edits, "{name}: edits");
    assert_eq!(cs[0].dts, ss[0].dts, "{name}: start");
    eprintln!("{name}: edits {:?}, {} samples", sa.edits, ss.len());
}

/// Writes `file` to `VIDCOPY_OUT` (the macOS job reads it).
fn keep_raw(name: &str, file: &[u8]) {
    if let Some(dir) = std::env::var_os("VIDCOPY_OUT") {
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(PathBuf::from(dir).join(name), file).unwrap();
    }
}

#[test]
fn quicktime_aac_entries_rewritten() {
    let _g = serial();
    for name in ["aac_v1.mov", "aac_late.mov"] {
        let src = fixture(name);
        assert_eq!(sound_entry(&src).0[16..18], [0, 1], "{name}: version");
        quicktime_copy(name, &src, 52, 2);
    }
    let late = fixture("aac_late.mov");
    let lim = isobmff::Limits::default();
    let m = isobmff::parse_movie(&late, &lim, &AtomicBool::new(false)).unwrap();
    let e = &sound(&m).edits;
    assert_eq!((e.len(), e[0].media_time, e[1].media_time), (2, -1, 0));
    assert_eq!(e[0].segment_duration, 500);

    // The 5.1 source carries a `chan` bitmap (0x3F, L R C LFE Ls Rs) that disagrees with the
    // `esds` order (C L R Ls Rs LFE): refused, as version 1 and as version 2 (which this ffmpeg
    // writes only above 65535 Hz: the entry replaced).
    let chan = Some(Error::Unsupported(Unsupported::AudioCodec("chan")));
    let src = fixture("aac6_v1.mov");
    assert_eq!(copy(&src, &cap360()).err(), chan, "aac6_v1.mov");
    let (v1, at) = sound_entry(&src);
    let v2 = version_2(&v1, 6);
    let src = replace_entry(&src, at, &v2);
    assert_eq!(copy(&src, &cap360()).err(), chan, "aac6_v2.mov");
}

/// The fragmented MOVs as a raw copy would be, the QuickTime entry kept under an ISO brand: the
/// macOS job reports how its readers take them.
#[test]
fn raw_quicktime_entries_for_the_report() {
    let _g = serial();
    let iso = |mut f: Vec<u8>| {
        assert_eq!(&f[4..8], b"ftyp");
        let size = u32::from_be_bytes(f[..4].try_into().unwrap()) as usize;
        let mut n = 0;
        for at in (8..size).step_by(4) {
            if &f[at..at + 4] == b"qt  " {
                f[at..at + 4].copy_from_slice(b"iso5");
                n += 1;
            }
        }
        assert!(n > 0, "no qt brand");
        f
    };
    keep_raw("raw_v1.mp4", &iso(fixture("raw_v1.mov")));
    let six = fixture("raw6_v1.mov");
    let (v1, at) = sound_entry(&six);
    keep_raw(
        "raw6_v2.mp4",
        &iso(replace_entry(&six, at, &version_2(&v1, 6))),
    );
    keep_raw("raw6_v1.mp4", &iso(six));
}

#[test]
fn quicktime_aac_entry_refused() {
    let _g = serial();
    // Bytes of the version 1 entry: the vendor (20), the packet size (30), the sample rate's
    // fraction (34), and the tag of the `ES_Descriptor` in the `esds`, which then does not read:
    // the `chan` rule reads the `esds` first, so it refuses; with the `chan` renamed `free`,
    // vidcopy's own `esds` check refuses.
    let src = fixture("aac_v1.mov");
    let (entry, e) = sound_entry(&src);
    let at = e.offset as usize;
    let esds = entry.windows(4).position(|w| w == b"esds").unwrap();
    let chan = entry.windows(4).position(|w| w == b"chan").unwrap();
    let mut free = src.clone();
    free[at + chan..at + chan + 4].copy_from_slice(b"free");
    for (f, byte, value, what) in [
        (&src, 20, b'a', "mp4a vendor"),
        (&src, 31, 1, "mp4a packet size"),
        (&src, 35, 1, "mp4a rate"),
        (&src, esds + 8, 9, "chan"),
        (&free, esds + 8, 9, "esds"),
    ] {
        let mut f = f.clone();
        f[at + byte] = value;
        let r = copy(&f, &cap360());
        assert_eq!(
            r.err(),
            Some(Error::Unsupported(Unsupported::AudioCodec(what))),
            "{what}"
        );
    }
}

/// The track of `m` with handler `kind`, the only one.
fn handled<'a>(m: &'a isobmff::Movie, kind: &[u8; 4]) -> &'a isobmff::Track {
    let mut t = m.tracks.iter().filter(|t| &t.handler.0 == kind);
    let first = t.next().expect("track");
    assert!(t.next().is_none());
    first
}

/// The `tref` boxes of every track of `m`, whole, by track id.
fn trefs(file: &[u8], m: &isobmff::Movie) -> Vec<(u32, Vec<Vec<u8>>)> {
    let tref = |t: &isobmff::Track| -> Vec<Vec<u8>> {
        t.raw
            .tref
            .iter()
            .map(|&e| bytes(file, e).to_vec())
            .collect()
    };
    m.tracks.iter().map(|t| (t.id, tref(t))).collect()
}

/// `src` copies, and its non-video track of handler `kind` is in the copy as it is in the source:
/// the same ids, handlers and track order, the `hdlr`, entry and media header bytes, the samples
/// and durations, the edits and the start, and the `tref` of every track.
fn other_track_copy(name: &str, src: &[u8], kind: &[u8; 4]) {
    let file = copy(src, &cap360()).unwrap();
    keep(name, &file);
    let cancel = AtomicBool::new(false);
    let lim = isobmff::Limits::default();
    let s = isobmff::parse_movie(src, &lim, &cancel).unwrap();
    let c = isobmff::parse_movie(&file, &lim, &cancel).unwrap();
    let ids = |m: &isobmff::Movie| -> Vec<(u32, [u8; 4])> {
        m.tracks.iter().map(|t| (t.id, t.handler.0)).collect()
    };
    assert_eq!(ids(&c), ids(&s), "{name}: tracks");
    assert_eq!(trefs(&file, &c), trefs(src, &s), "{name}: tref");
    let (st, ct) = (handled(&s, kind), handled(&c, kind));
    assert_eq!(bytes(&file, ct.hdlr), bytes(src, st.hdlr), "{name}: hdlr");
    assert_eq!(ct.entries.len(), 1, "{name}: entries");
    assert_eq!(
        bytes(&file, ct.entries[0].range),
        bytes(src, st.entries[0].range),
        "{name}: entry"
    );
    let header = |f: &[u8], t: &isobmff::Track| -> Vec<Vec<u8>> {
        t.other_boxes
            .iter()
            .filter(|(k, _)| matches!(&k.0, b"gmhd" | b"nmhd" | b"sthd"))
            .map(|&(_, e)| bytes(f, e).to_vec())
            .collect()
    };
    assert_eq!(header(&file, ct), header(src, st), "{name}: media header");
    let walk = |t: &isobmff::Track, f: &[u8]| -> Vec<isobmff::Sample> {
        t.samples(Cursor::new(f), &lim, &cancel)
            .map(Result::unwrap)
            .collect()
    };
    let (ss, cs) = (walk(st, src), walk(ct, &file));
    // The source track as ffmpeg writes it (a box dump of the source time code track).
    eprintln!(
        "{name}: {} edits {:?}, mdhd timescale {}, movie timescale {}, samples {:?}",
        String::from_utf8_lossy(kind),
        st.edits,
        st.timescale,
        s.timescale,
        ss.iter()
            .map(|x| (x.dts, x.duration, x.range.length))
            .collect::<Vec<_>>()
    );
    assert_eq!(cs.len(), ss.len(), "{name}: samples");
    for (x, y) in cs.iter().zip(&ss) {
        assert_eq!(bytes(&file, x.range), bytes(src, y.range), "{name}: sample");
        assert_eq!(x.duration, y.duration, "{name}: duration");
        assert_eq!(x.dts, y.dts, "{name}: dts");
    }
    assert_eq!(ct.edits, st.edits, "{name}: edits");
}

/// `tc.mov` with its `tmcd` track's `hdlr` subtype and entry type set.
fn retyped(src: &[u8], handler: &[u8; 4], entry: &[u8; 4]) -> Vec<u8> {
    let lim = isobmff::Limits::default();
    let m = isobmff::parse_movie(src, &lim, &AtomicBool::new(false)).unwrap();
    let t = handled(&m, b"tmcd");
    let mut out = src.to_vec();
    let h = t.hdlr.offset as usize + 16;
    out[h..h + 4].copy_from_slice(handler);
    let e = t.entries[0].range.offset as usize + 4;
    out[e..e + 4].copy_from_slice(entry);
    out
}

#[test]
fn time_code_and_timed_metadata_copied() {
    let _g = serial();
    let src = fixture("tc.mov");
    let lim = isobmff::Limits::default();
    let m = isobmff::parse_movie(&src, &lim, &AtomicBool::new(false)).unwrap();
    let video = handled(&m, b"vide");
    assert_eq!(video.raw.tref.len(), 1, "the video tref");
    let tref = bytes(&src, video.raw.tref[0]);
    assert_eq!(&tref[12..16], b"tmcd", "the reference type");
    assert_eq!(handled(&m, b"tmcd").entries[0].kind.0, *b"tmcd");
    other_track_copy("tc.mov", &src, b"tmcd");
    // The same track as timed metadata: handler `meta`, a `mebx` entry.
    let mebx = retyped(&src, b"meta", b"mebx");
    other_track_copy("tc_mebx.mov", &mebx, b"meta");
}

#[test]
fn other_tracks_refused() {
    let _g = serial();
    let src = fixture("tc.mov");
    let lim = isobmff::Limits::default();
    let m = isobmff::parse_movie(&src, &lim, &AtomicBool::new(false)).unwrap();
    // The video tref names track 99, which the source does not have.
    let mut missing = src.clone();
    let at = handled(&m, b"vide").raw.tref[0].offset as usize + 16;
    missing[at..at + 4].copy_from_slice(&99u32.to_be_bytes());
    // A rate-2 edit on the audio track (the first edit of its `elst`), which isobmff alone
    // would refuse as `"edit list"`.
    let aac = fixture("aac_v1.mov");
    let a = isobmff::parse_movie(&aac, &lim, &AtomicBool::new(false)).unwrap();
    let t = sound(&a);
    let (from, to) = (t.tkhd.offset as usize, t.hdlr.offset as usize);
    let p = from + aac[from..to].windows(4).position(|w| w == b"elst").unwrap();
    let mut rate2 = aac.clone();
    let r = p + if aac[p + 4] == 1 { 28 } else { 20 };
    rate2[r..r + 2].copy_from_slice(&2u16.to_be_bytes());
    let cases = [
        (retyped(&src, b"meta", b"mett"), Unsupported::TrackType),
        (retyped(&src, b"tmcd", b"tc64"), Unsupported::TrackType),
        (retyped(&src, b"text", b"tmcd"), Unsupported::TrackType),
        (missing, Unsupported::Container),
        (rate2, Unsupported::EditListRate),
    ];
    for (i, (f, code)) in cases.into_iter().enumerate() {
        assert_eq!(
            copy(&f, &cap360()).err(),
            Some(Error::Unsupported(code)),
            "case {i}"
        );
    }
}

#[test]
fn tapt_scaled_with_the_picture() {
    let _g = serial();
    let src = fixture("tapt.mov");
    // 640x360 at a cap of 180: 320x180, every tapt width and height halved, rounded half up.
    let params = Params {
        short_side_cap: Some(180),
        ..Params::default()
    };
    let file = copy(&src, &params).unwrap();
    keep("tapt.mov", &file);
    let cancel = AtomicBool::new(false);
    let lim = isobmff::Limits::default();
    let s = isobmff::parse_movie(&src, &lim, &cancel).unwrap();
    let c = isobmff::parse_movie(&file, &lim, &cancel).unwrap();
    let (st, ct) = (s.video_track().unwrap(), c.video_track().unwrap());
    assert_eq!(ct.entries[0].size, Some((320, 180)));
    assert_eq!(st.raw.tapt.len(), 1, "ffmpeg wrote no tapt");
    assert_eq!(ct.raw.tapt.len(), 1, "the copy has no tapt");
    let (sc, cc) = (&st.raw.tapt[0].children, &ct.raw.tapt[0].children);
    assert_eq!(sc.len(), 3);
    assert_eq!(cc.len(), sc.len());
    for (x, y) in cc.iter().zip(sc) {
        assert_eq!(x.kind, y.kind);
        let (v, f, w, h) = y.dims.unwrap();
        let w = (2 * u64::from(w) * 320 + 640) / 1280;
        let h = (2 * u64::from(h) * 180 + 360) / 720;
        assert_eq!(x.dims, Some((v, f, w as u32, h as u32)), "{:?}", y.kind.0);
    }
}

/// A reader that sets the cancel flag when the copy seeks to `at` (a video sample's offset).
struct CancelAt<'a> {
    inner: Cursor<&'a [u8]>,
    at: u64,
    cancel: &'a AtomicBool,
}

impl Read for CancelAt<'_> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        self.inner.read(buf)
    }
}

impl Seek for CancelAt<'_> {
    fn seek(&mut self, pos: SeekFrom) -> io::Result<u64> {
        let p = self.inner.seek(pos)?;
        if p == self.at {
            self.cancel.store(true, Ordering::Relaxed);
        }
        Ok(p)
    }
}

#[test]
fn cancel_after_three_frames() {
    let _g = serial();
    let src = fixture("m4_full.mp4");
    let cancel = AtomicBool::new(false);
    let lim = isobmff::Limits::default();
    let movie = isobmff::parse_movie(&src, &lim, &cancel).unwrap();
    let third = movie
        .video_track()
        .unwrap()
        .samples(Cursor::new(&src), &lim, &cancel)
        .nth(2)
        .unwrap()
        .unwrap()
        .range
        .offset;
    let reader = CancelAt {
        inner: Cursor::new(src.as_slice()),
        at: third,
        cancel: &cancel,
    };
    let r = encode_av1(reader, io::sink(), &cap360(), &Limits::default(), &cancel);
    assert_eq!(r, Err(Error::Cancelled));
}

/// A reader that counts the bytes the copy reads.
struct ReadCount<'a> {
    inner: Cursor<&'a [u8]>,
    n: usize,
}

impl Read for ReadCount<'_> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let k = self.inner.read(buf)?;
        self.n += k;
        Ok(k)
    }
}

impl Seek for ReadCount<'_> {
    fn seek(&mut self, pos: SeekFrom) -> io::Result<u64> {
        self.inner.seek(pos)
    }
}

/// av1's rate cap at 1,000 bytes a second breaks the first 1 s window of the 8 s source at every
/// quality tried: `RateCap`. The writer writes a fragment only at a cut (the first at 2 s) or at
/// the end, so the body is empty; and the copy stops there, having read less than half the
/// source (a whole copy reads every sample).
#[test]
fn rate_cap_stops_early() {
    let _g = serial();
    let src = fixture("m4_8s.mov");
    let mut reader = ReadCount {
        inner: Cursor::new(src.as_slice()),
        n: 0,
    };
    let mut body = Vec::new();
    let (limits, cancel) = (Limits::default(), AtomicBool::new(false));
    let r = encode_av1_with(
        &mut reader,
        &mut body,
        &cap360(),
        &limits,
        &cancel,
        Some(1000),
        av1::Speed::Fast,
    );
    assert_eq!(r, Err(Error::Unsupported(Unsupported::RateCap)));
    assert!(body.is_empty(), "{} body bytes", body.len());
    let (read, len) = (reader.n, src.len());
    assert!(read < len / 2, "read {read} of {len} bytes");
}

/// `encode_av1_with` at `Speed::Fast` with no rate cap gives the copy of `encode_av1_unchecked`
/// (the level's cap does not fire on `m4_8s.mov`), and with a cap of 1,000 bytes a second it is
/// `RateCap`.
#[test]
fn encode_with_knobs() {
    // The `encode_av1_unchecked` copy is `peak_8s`'s, filled under `alone`. That guard drops
    // before `serial`: a read guard cannot be upgraded.
    let want = {
        let _g = alone();
        &peak_8s().1
    };
    let _g = serial();
    let src = fixture("m4_8s.mov");
    let (params, limits, cancel) = (cap360(), Limits::default(), AtomicBool::new(false));
    let fast = av1::Speed::Fast;
    let mut body = Vec::new();
    let w = encode_av1_with(
        Cursor::new(&src),
        &mut body,
        &params,
        &limits,
        &cancel,
        None,
        fast,
    );
    assert_eq!(w.map(|w| [w.head, body].concat()).as_ref(), Ok(want));
    let r = encode_av1_with(
        Cursor::new(&src),
        Vec::new(),
        &params,
        &limits,
        &cancel,
        Some(1000),
        fast,
    );
    assert_eq!(
        r.map(|c| c.bytes),
        Err(Error::Unsupported(Unsupported::RateCap))
    );
}

/// The encoder on its own thread (`max_threads` above 1) gives the copy of one thread: an
/// 8-bit copy through the scaler and a 10-bit one at its source size.
#[test]
fn one_thread_gives_the_same_copy() {
    let _g = serial();
    for name in ["m4.mov", "hdr.mov"] {
        let src = fixture(name);
        let at = |max_threads| {
            let limits = Limits {
                max_threads,
                ..Limits::default()
            };
            let (mut body, cancel) = (Vec::new(), AtomicBool::new(false));
            let c = encode_av1_unchecked(Cursor::new(&src), &mut body, &cap360(), &limits, &cancel)
                .unwrap();
            [c.head, body].concat()
        };
        assert!(at(1) == at(4), "{name}");
    }
}

/// The peak heap of a copy of `name` above the heap in use before it, and the copy. The body
/// goes to a buffer reserved up front, so it adds nothing.
fn peak(name: &str) -> (usize, Vec<u8>) {
    let src = fixture(name);
    let (params, limits, cancel) = (cap360(), Limits::default(), AtomicBool::new(false));
    let mut body = Vec::with_capacity(32 << 20);
    let cap = body.capacity();
    let base = CURRENT.load(Ordering::Relaxed);
    PEAK.store(base, Ordering::Relaxed);
    let c = encode_av1_unchecked(Cursor::new(&src), &mut body, &params, &limits, &cancel).unwrap();
    let peak = PEAK.load(Ordering::Relaxed).saturating_sub(base);
    assert_eq!(body.capacity(), cap, "the body buffer grew");
    (peak, [c.head, body].concat())
}

/// `peak("m4_8s.mov")`, made once. Call it only under [`alone`]: the peak counts every thread's
/// allocations.
fn peak_8s() -> &'static (usize, Vec<u8>) {
    static PEAK_8S: OnceLock<(usize, Vec<u8>)> = OnceLock::new();
    PEAK_8S.get_or_init(|| peak("m4_8s.mov"))
}

#[test]
fn peak_heap_does_not_grow_with_length() {
    let _g = alone();
    let (p2, _) = peak("m4.mov");
    let (p8, file) = peak_8s();
    eprintln!("peak heap: 2 s {p2} B, 8 s {p8} B");
    assert!(p8.abs_diff(p2) * 10 <= p2, "2 s {p2} B, 8 s {p8} B");
    // 240 kept frames at 30 fps from the first: cuts at 2, 4 and 6 s.
    assert_eq!(fragments(file), 4);
}

/// The largest copy at the default short side of 1080 is 2184x1080 (AV1 4.1, the highest level a
/// copy may use, allows 2,359,296 luma samples a frame; 2184 x 1080 = 2,358,720). Its video
/// encoder at 10 bits, a key frame, two inter frames and a forced key frame while the references
/// are held, fits the 160 MiB encode share of `docs/pipeline.md` with the most threads the
/// pipeline gives. The test covers 2184x1080 only: av1 books the reference frames at sides
/// rounded up to 128 (`stream_charge`), 2304x1152 here, so a copy whose rounded area is larger
/// books more, and if that is over the share the copy fails with `LimitExceeded`, not a panic.
/// The chroma follows the luma with a sign that differs between neighbour 8x8 blocks, and one
/// chroma-from-luma block has one sign, so the encoder splits down to 8x8 and keeps the most
/// block records; each frame moves the picture 2 samples left. No rate cap: noise could break
/// it, and its ring is 16 bytes a frame.
#[test]
fn encode_share_at_2184x1080() {
    let _g = alone();
    let (w, h) = (2184usize, 1080usize);
    let (cw, ch) = (w / 2, h / 2);
    let mut x = 0x9e37_79b9_7f4a_7c15_u64;
    let noise: Vec<u16> = (0..cw * ch)
        .map(|_| {
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            352 + (x % 320) as u16
        })
        .collect();
    // Frame `f`: the noise moved `f` chroma samples left.
    let frame = |f: usize| -> [Vec<u16>; 3] {
        let at = |i: usize| noise[i / cw * cw + (i % cw + f) % cw];
        let luma: Vec<u16> = (0..w * h).map(|i| at(i / w / 2 * cw + i % w / 2)).collect();
        let chroma = |odd: fn(usize, usize) -> bool| -> Vec<u16> {
            (0..cw * ch)
                .map(|i| {
                    if odd(i % cw / 4, i / cw / 4) {
                        1024 - at(i)
                    } else {
                        at(i)
                    }
                })
                .collect()
        };
        [
            luma,
            chroma(|x, y| (x + y) & 1 == 1),
            chroma(|x, _| x & 1 == 1),
        ]
    };
    let frames: Vec<[Vec<u16>; 3]> = (0..4).map(frame).collect();
    let color = av1::ColorInfo {
        color_primaries: 1,
        transfer_characteristics: 1,
        matrix_coefficients: 1,
        color_range: false,
        chroma_sample_position: 1,
    };
    let format = av1::VideoFormat {
        width: 2184,
        height: 1080,
        bit_depth: 10,
        layout: av1::Layout::Yuv420,
        color,
    };
    let opts = av1::VideoOptions {
        quality: 75,
        speed: av1::Speed::Fast,
        timing: av1::VideoTiming {
            timescale: 600,
            min_gap: Some(20),
            max_frames_per_second: 30,
        },
        key_interval: 60,
        rate_cap: None,
    };
    let lim = av1::Limits {
        max_alloc: 160 << 20,
        max_threads: 8,
        ..av1::Limits::default()
    };
    let cancel = AtomicBool::new(false);
    let base = CURRENT.load(Ordering::Relaxed);
    PEAK.store(base, Ordering::Relaxed);
    let mut enc = av1::VideoEncoder::new(&format, &opts, &lim).unwrap();
    let mut sizes = Vec::with_capacity(frames.len());
    for (f, [y, u, v]) in frames.iter().enumerate() {
        let image = av1::Image {
            width: 2184,
            height: 1080,
            bit_depth: 10,
            layout: av1::Layout::Yuv420,
            planes: [y, u, v],
            strides: [w, cw, cw],
            color,
        };
        let frame = av1::VideoFrame {
            image,
            pts: 20 * f as u64,
            force_key: f == 3,
            metadata: &[],
        };
        let units = enc.encode(&frame, &lim, &cancel).unwrap();
        assert_eq!(units.len(), 1, "frame {f}");
        let unit = &units[0];
        assert_eq!(unit.key, f == 0 || f == 3, "frame {f}");
        sizes.push(unit.sample().len());
    }
    drop(enc);
    let peak = PEAK.load(Ordering::Relaxed).saturating_sub(base);
    eprintln!("2184x1080 video encode: peak heap {peak} B, samples {sizes:?} B");
    assert!(peak <= 160 << 20, "peak {peak} B");
}

/// The copy of `src` with the keep check, and the body it wrote.
fn checked(src: &[u8]) -> (Result<vidcopy::Copied, Error>, Vec<u8>) {
    let mut body = Vec::new();
    let r = encode_av1(
        Cursor::new(src),
        &mut body,
        &cap360(),
        &Limits::default(),
        &AtomicBool::new(false),
    );
    (r, body)
}

/// A copy that saves less than 20% of the source file is `KeepOriginal` with the byte counts,
/// and one that saves 20% or more is returned. With all-intra copies (before 0.3.0)
/// `aac_v1.mov` (180,925 B) copied to 192,465 B and `aac_late.mov` (261,546 B) to 280,545 B,
/// both kept as originals; the inter copies' sizes are printed and only the rule is asserted.
#[test]
fn keep_original_under_20_percent() {
    let _g = serial();
    for name in ["aac_v1.mov", "aac_late.mov"] {
        let src = fixture(name);
        let (c, body) = unchecked(&src, &cap360()).unwrap();
        let want = Keep {
            stage: KeepStage::Measured,
            source_bytes: src.len() as u64,
            // The stored length, measured apart from the pipeline's count (`unchecked` checks
            // both).
            copy_bytes: (c.head.len() + body.len()) as u64,
            pre: Some(c.pre),
        };
        let keep = 5 * want.copy_bytes > 4 * want.source_bytes;
        eprintln!("{name}: {want:?}, keep the original: {keep}");
        let got = checked(&src).0;
        if keep {
            assert_eq!(got, Err(Error::KeepOriginal(want)), "{name}");
        } else {
            assert_eq!(got.map(|c| c.bytes), Ok(want.copy_bytes), "{name}");
        }
    }
}

/// A copy that saves more than 20% is returned, and its reported size is the stored length.
#[test]
fn copy_reports_its_bytes() {
    let _g = serial();
    let src = fixture("m4a.mov");
    let (r, body) = checked(&src);
    let c = r.unwrap();
    assert_eq!(c.bytes, (c.head.len() + body.len()) as u64);
    let source = src.len() as u64;
    assert!(5 * c.bytes <= 4 * source, "{} of {source}", c.bytes);
}

/// The video samples of `file` in decode order, which is presentation order only for a source
/// without B-frames (`dv84_b.mp4` has them).
fn video_samples(file: &[u8]) -> Vec<isobmff::Sample> {
    let cancel = AtomicBool::new(false);
    let lim = isobmff::Limits::default();
    let m = isobmff::parse_movie(file, &lim, &cancel).unwrap();
    let t = m.video_track().unwrap();
    let samples = t.samples(Cursor::new(file), &lim, &cancel);
    samples.map(Result::unwrap).collect()
}

/// The NAL units of a sample with 4-byte lengths: the offset of each in the sample, and its
/// length.
fn nals(s: &[u8]) -> Vec<(usize, usize)> {
    let mut out = Vec::new();
    let mut at = 0;
    while at < s.len() {
        let n = u32::from_be_bytes(s[at..at + 4].try_into().unwrap()) as usize;
        out.push((at + 4, n));
        at += 4 + n;
    }
    out
}

/// The file offset and length of the RPU NAL unit (first byte `7C`) of the sample `s` of `file`.
fn rpu_nal(file: &[u8], s: &isobmff::Sample) -> (usize, usize) {
    let base = s.range.offset as usize;
    for (at, n) in nals(bytes(file, s.range)) {
        if file[base + at] == 0x7C {
            return (base + at, n);
        }
    }
    panic!("no RPU");
}

/// The video samples of `src` in presentation order.
fn presented(src: &[u8]) -> Vec<isobmff::Sample> {
    let mut samples = video_samples(src);
    samples.sort_by_key(|s| s.pts());
    samples
}

/// The RPU of every video sample of the Dolby Vision source `src`, in presentation order.
fn source_rpus(src: &[u8]) -> Vec<Vec<u8>> {
    let cancel = AtomicBool::new(false);
    let mut out = Vec::new();
    for s in presented(src) {
        let (at, n) = rpu_nal(src, &s);
        let p = dovi::hevc::rpu_from_nal(&src[at..at + n], &dovi::Limits::default(), &cancel);
        out.push(p.unwrap());
    }
    out
}

/// Whether each video sample of `src`, in presentation order, is kept ([`kept`]).
fn kept_mask(src: &[u8], params: &Params) -> Vec<bool> {
    let want = kept(src, params);
    let mut mask = Vec::new();
    for s in presented(src) {
        mask.push(want.contains(&s.pts()));
    }
    mask
}

/// The T.35 payload of each decoded frame: exactly one metadata OBU of type 4, the last of the
/// frame's metadata.
fn t35s(frames: &[av1::Frame]) -> Vec<Vec<u8>> {
    let mut out = Vec::new();
    for (i, f) in frames.iter().enumerate() {
        let n = f.metadata.iter().filter(|m| m.metadata_type == 4).count();
        let last = f.metadata.last().unwrap();
        assert_eq!((n, last.metadata_type), (1, 4), "frame {i}");
        out.push(last.payload.clone());
    }
    out
}

/// The RPU of a T.35 payload, parsed.
fn back(t35: &[u8]) -> Rpu {
    let (lim, cancel) = (dovi::Limits::default(), AtomicBool::new(false));
    let p = dovi::av1::rpu_from_t35(t35, &lim, &cancel).unwrap();
    Rpu::parse(&p, &lim, &cancel).unwrap()
}

/// The L5 offsets (left, right, top, bottom) of the CM v2.9 DM data of `rpu`.
fn l5_of(rpu: &Rpu) -> Option<[u16; 4]> {
    let cm = rpu.vdr_dm_data.as_ref()?.cmv29_metadata.as_ref()?;
    for b in &cm.ext_metadata_blocks {
        if let ExtMetadataBlock::Level5(b) = b {
            let (l, r) = (b.active_area_left_offset, b.active_area_right_offset);
            let (t, d) = (b.active_area_top_offset, b.active_area_bottom_offset);
            return Some([l, r, t, d]);
        }
    }
    None
}

/// `v * to / from`, rounded half up, at most 8191.
fn half_up(v: u16, to: u32, from: u32) -> u16 {
    ((2 * u32::from(v) * to + from) / (2 * from)).min(8191) as u16
}

/// The L5 offsets of `rpu` scaled from the size `from` to `to`, by [`half_up`].
fn scale_l5(rpu: &mut Rpu, from: (u32, u32), to: (u32, u32)) {
    let dm = rpu.vdr_dm_data.as_mut().unwrap();
    for b in &mut dm.cmv29_metadata.as_mut().unwrap().ext_metadata_blocks {
        if let ExtMetadataBlock::Level5(b) = b {
            b.active_area_left_offset = half_up(b.active_area_left_offset, to.0, from.0);
            b.active_area_right_offset = half_up(b.active_area_right_offset, to.0, from.0);
            b.active_area_top_offset = half_up(b.active_area_top_offset, to.1, from.1);
            b.active_area_bottom_offset = half_up(b.active_area_bottom_offset, to.1, from.1);
        }
    }
}

/// The T.35 payloads a copy of the Dolby Vision source RPUs `rpus` (presentation order) must
/// carry, computed here without dovi-rs's rewriter: for each kept frame (`kept`), the source
/// RPU's bytes as they are; or, when a dropped frame since the last kept one starts a scene, or
/// `scale` (source size, copy size) is set, the source RPU with `scene_refresh_flag` 1 and the
/// L5 offsets scaled, written. Also the number of scene cuts moved.
fn expected(
    rpus: &[Vec<u8>],
    kept: &[bool],
    scale: Option<((u32, u32), (u32, u32))>,
) -> (Vec<Vec<u8>>, usize) {
    assert_eq!(rpus.len(), kept.len());
    let (lim, cancel) = (dovi::Limits::default(), AtomicBool::new(false));
    let (mut out, mut carry, mut moved) = (Vec::new(), false, 0);
    for (raw, &keep) in rpus.iter().zip(kept) {
        let mut rpu = Rpu::parse(raw, &lim, &cancel).unwrap();
        let dm = rpu.vdr_dm_data.as_mut().unwrap();
        if !keep {
            carry |= dm.scene_refresh_flag != 0;
            continue;
        }
        let cut = carry && dm.scene_refresh_flag == 0;
        carry = false;
        if cut {
            dm.scene_refresh_flag = 1;
            moved += 1;
        }
        if let Some((from, to)) = scale {
            scale_l5(&mut rpu, from, to);
        }
        let b = if cut || scale.is_some() {
            rpu.write(&lim, &cancel).unwrap()
        } else {
            raw.clone()
        };
        out.push(dovi::av1::t35_from_rpu(&b, &lim, &cancel).unwrap());
    }
    (out, moved)
}

/// The children of the video sample entry of `file`: each one's type and whole extent.
fn entry_kids(file: &[u8]) -> Vec<(isobmff::FourCc, isobmff::Extent)> {
    let cancel = AtomicBool::new(false);
    let lim = isobmff::Limits::default();
    let m = isobmff::parse_movie(file, &lim, &cancel).unwrap();
    let entry = m.video_track().unwrap().entries[0].range;
    isobmff::children(Cursor::new(file), entry, &lim, &cancel).unwrap()
}

/// The whole `dvvC` of the copy `file`: the entry's second child, straight after the `av1C`.
fn copy_dvvc(file: &[u8]) -> Vec<u8> {
    let kids = entry_kids(file);
    assert_eq!(&kids[0].0.0, b"av1C");
    assert_eq!(&kids[1].0.0, b"dvvC");
    bytes(file, kids[1].1).to_vec()
}

/// The `dvvC` of a copy at Dolby Vision level 1: version 1.0, profile 10, level 1, an RPU and a
/// base layer, compatibility id 4, then zeros.
fn dvvc_l1() -> Vec<u8> {
    let mut b = [&[0, 0, 0, 32][..], b"dvvC", &[1, 0, 0x14, 0x0D, 0x40]].concat();
    b.resize(32, 0);
    b
}

/// The Dolby Vision 8.4 source, every frame kept at its size: every frame of the copy carries
/// its source RPU byte for byte in the last metadata OBU (T.35), L5 0/0/40/40 included; the
/// entry has the level 1 `dvvC` straight after the `av1C`.
#[test]
fn dolby_vision_84_copy() {
    let _g = serial();
    let (frames, _, file) = check("dv84.mp4", (256, 144), 0);
    assert_eq!(frames.len(), 48);
    for f in &frames {
        assert_eq!(f.bit_depth, 10);
        assert_eq!(f.color.transfer_characteristics, 18);
    }
    let rpus = source_rpus(&fixture("dv84.mp4"));
    let (want, moved) = expected(&rpus, &[true; 48], None);
    assert_eq!(moved, 0);
    let got = t35s(&frames);
    assert_eq!(got, want);
    let (lim, cancel) = (dovi::Limits::default(), AtomicBool::new(false));
    for (t, r) in got.iter().zip(&rpus) {
        // The payload is the source RPU without its `0x19` (and any trailing zero bytes).
        let unwrapped = dovi::av1::rpu_from_t35(t, &lim, &cancel).unwrap();
        let end = r.iter().rposition(|&b| b != 0).unwrap() + 1;
        assert_eq!(unwrapped, r[..end]);
        assert_eq!(l5_of(&back(t)), Some([0, 0, 40, 40]));
    }
    assert_eq!(copy_dvvc(&file), dvvc_l1());
}

/// The 60 fps Dolby Vision source copied at 30: each kept frame's RPU, with the scene cuts of
/// the dropped frames moved to the next kept frame: one, the shot that starts at frame 31.
#[test]
fn dolby_vision_decimated() {
    let _g = serial();
    let name = "dv84_60.mp4";
    let (frames, _, file) = check(name, (256, 144), 0);
    assert_eq!(frames.len(), 24);
    let src = fixture(name);
    let mask = kept_mask(&src, &cap360());
    let (want, moved) = expected(&source_rpus(&src), &mask, None);
    assert_eq!(moved, 1, "scene cuts moved");
    assert_eq!(t35s(&frames), want);
    assert_eq!(copy_dvvc(&file), dvvc_l1());
}

/// The Dolby Vision 8.4 source with B-frames: the RPUs pair with the frames in presentation
/// order, the same RPU a frame as `dv84.mp4`.
#[test]
fn dolby_vision_b_frames() {
    let _g = serial();
    let (frames, _, file) = check("dv84_b.mp4", (640, 360), 1);
    assert_eq!(frames.len(), 48);
    let src = fixture("dv84_b.mp4");
    let decode: Vec<i64> = video_samples(&src).iter().map(|s| s.pts()).collect();
    assert!(!decode.is_sorted(), "no B-frames");
    let rpus = source_rpus(&src);
    // Zero bytes can follow an RPU, and which samples have them depends on the decode order.
    let trim = |r: &Vec<u8>| r[..=r.iter().rposition(|&b| b != 0).unwrap()].to_vec();
    let want: Vec<_> = source_rpus(&fixture("dv84.mp4")).iter().map(trim).collect();
    assert_eq!(rpus.iter().map(trim).collect::<Vec<_>>(), want);
    assert_eq!(t35s(&frames), expected(&rpus, &[true; 48], None).0);
    assert_eq!(copy_dvvc(&file), dvvc_l1());
}

/// The 1280x720 Dolby Vision 8.4 source scaled to 640x360 (kept as `dv84_360.av1.mp4`): L5
/// 0/0/40/40 becomes 0/0/20/20 on every frame, every other field as the source's.
#[test]
fn dolby_vision_scaled() {
    let _g = serial();
    let (frames, _, file) = check_with("dv84_720.mp4", "dv84_360", &cap360(), (640, 360), 1);
    assert_eq!(frames.len(), 48);
    let rpus = source_rpus(&fixture("dv84_720.mp4"));
    let (want, _) = expected(&rpus, &[true; 48], Some(((1280, 720), (640, 360))));
    let got = t35s(&frames);
    assert_eq!(got, want);
    for t in &got {
        assert_eq!(l5_of(&back(t)), Some([0, 0, 20, 20]));
    }
    assert_eq!(copy_dvvc(&file), dvvc_l1());
}

/// The Dolby Vision sources the copy refuses: the fixtures (an 8.1 record, an `hev1` entry, a
/// NAL unit of type 63, an 8-bit base layer) and `dv84.mp4` changed in place (the record, a
/// second record, sample 5's RPU).
#[test]
fn dolby_vision_refused() {
    let _g = serial();
    let profile = Unsupported::DolbyVisionProfile;
    let rpu = Unsupported::DolbyVisionRpu;
    let refused = |f: &[u8], code: Unsupported, what: &str| {
        let r = copy(f, &cap360());
        assert_eq!(r.err(), Some(Error::Unsupported(code)), "{what}");
    };
    for (name, code) in [
        ("dv81.mp4", profile),
        ("dv84_hev1.mp4", Unsupported::DolbyVision),
        ("dv84_nal63.mp4", profile),
        ("dv84_8bit.mp4", profile),
    ] {
        refused(&fixture(name), code, name);
    }
    let src = fixture("dv84.mp4");
    // The record (payload after the box's 8-byte header): md_compression 1, the Dolby Vision 2
    // flag, version 0, and the box renamed `dvcC` (profile 8 goes in a `dvvC`).
    let (dvvc, _) = entry_child(&src, b"dvvC");
    for (at, v) in [(12, 0x44), (12, 0x42), (8, 0)] {
        let mut f = src.clone();
        f[dvvc + at] = v;
        refused(&f, profile, &format!("record byte {at}"));
    }
    let mut f = src.clone();
    f[dvvc + 4..dvvc + 8].copy_from_slice(b"dvcC");
    refused(&f, profile, "dvcC");
    // Two records: another child of the entry renamed `dvcC`.
    let kids = entry_kids(&src);
    let skip = |k: &isobmff::FourCc| matches!(&k.0, b"hvcC" | b"dvvC");
    let other = kids.iter().find(|(k, _)| !skip(k));
    let at = other.expect("another entry child").1.offset as usize + 4;
    let mut f = src.clone();
    f[at..at + 4].copy_from_slice(b"dvcC");
    refused(&f, profile, "two records");
    // Sample 5's RPU: no type 62 left (header 7C to 60), a header of 7C 02, a terminator of
    // 0x81 instead of 0x80.
    let samples = video_samples(&src);
    let (at, n) = rpu_nal(&src, &samples[5]);
    // The terminator is the last byte that is not zero: zero bytes can follow it.
    let end = (at..at + n)
        .rev()
        .find(|&i| src[i] != 0)
        .expect("a terminator");
    assert_eq!(src[end], 0x80);
    for (i, v) in [(at, 0x60), (at + 1, 0x02), (end, 0x81)] {
        let mut f = src.clone();
        f[i] = v;
        refused(&f, rpu, &format!("rpu byte {i}"));
    }
}
