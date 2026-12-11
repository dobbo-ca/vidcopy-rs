//! The AV1 copy of the CI fixtures (`tests/fixtures/make.sh`), checked structurally: the copy
//! parses back, holds the kept frames at their source times, at the expected size and level,
//! with one sequence header and the metadata OBUs. vidgate is the real gate; these checks stay
//! small. Needs `VIDCOPY_FIXTURES` (the directory `make.sh` wrote) and fails without it.
//!
//! A counting global allocator measures the peak heap of a copy, so the tests run one at a time
//! (`serial`): another test's allocations would count too.

use std::alloc::{GlobalAlloc, Layout, System};
use std::io::{self, Cursor, Read, Seek, SeekFrom};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Mutex, MutexGuard};

use vidcopy::{Error, Limits, Params, Unsupported, encode_av1, rate};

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

static SERIAL: Mutex<()> = Mutex::new(());

/// One test at a time (a failed test does not stop the others).
fn serial() -> MutexGuard<'static, ()> {
    SERIAL.lock().unwrap_or_else(|e| e.into_inner())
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

/// The stored copy of `src`: head, then body.
fn copy(src: &[u8], params: &Params) -> Result<Vec<u8>, Error> {
    let mut body = Vec::new();
    let head = encode_av1(
        Cursor::new(src),
        &mut body,
        params,
        &Limits::default(),
        &AtomicBool::new(false),
    )?;
    Ok([head, body].concat())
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

/// The first OBU of a sample (the sequence header in every copy sample).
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

/// `base_q_idx` of a copy sample. av1 has no API for it, so the frame header is read: av1's
/// encoder writes a shown key frame of a 640x360 sequence (not reduced, no screen content
/// tools, order hints or superres, one 64x64-superblock tile) as `show_existing_frame` 0,
/// `frame_type` 0, `show_frame` 1, `disable_cdf_update` 0, `frame_size_override_flag` 0,
/// `render_and_frame_size_different` 0, `disable_frame_end_update_cdf` 1 (`0x11`), then
/// `tile_info` as `uniform_tile_spacing_flag` 1 and two 0 increments (`100`), then the 8 bits of
/// `base_q_idx` (av1 `src/enc/headers.rs`).
fn base_q_idx(s: &[u8]) -> u8 {
    let mut i = 0;
    loop {
        let header = s[i];
        assert_eq!(header & 0x02, 0x02, "OBU without size field");
        let (mut size, mut shift) = (0usize, 0);
        // The header byte, and the extension byte when there is one.
        i += 1 + usize::from(header & 0x04 != 0);
        loop {
            let b = s[i];
            size |= usize::from(b & 0x7f) << shift;
            shift += 7;
            i += 1;
            if b & 0x80 == 0 {
                break;
            }
        }
        // OBU_FRAME_HEADER (3) or OBU_FRAME (6).
        if matches!((header >> 3) & 0x0f, 3 | 6) {
            let h = &s[i..i + size];
            assert_eq!((h[0], h[1] >> 5), (0x11, 0b100), "frame header prefix");
            return (h[1] << 3) | (h[2] >> 5);
        }
        i += size;
    }
}

/// The quality steps of an 8-bit 4:2:0 copy at `q` 85 and their `base_q_idx`: av1's
/// `255 - (255 - 45) * q / 85` (`src/enc/api.rs`): 85 -> 255 - 210 = 45; 70 -> 255 - 14,700 / 85
/// = 255 - 172 = 83; 55 -> 255 - 11,550 / 85 = 255 - 135 = 120; 40 -> 255 - 8,400 / 85 = 255 -
/// 98 = 157; 25 -> 255 - 5,250 / 85 = 255 - 61 = 194.
const STEPS: [(u8, u8); 5] = [(85, 45), (70, 83), (55, 120), (40, 157), (25, 194)];

/// Prints the step histogram of a copy; every frame is at one of the five steps.
fn steps(name: &str, q_idx: &[u8]) {
    let mut line = format!("{name} steps:");
    for (q, idx) in STEPS {
        let n = q_idx.iter().filter(|&&v| v == idx).count();
        line += &format!(" q{q}={n}");
    }
    let lowered = q_idx.iter().filter(|&&v| v != STEPS[0].1).count();
    eprintln!("{line} lowered={lowered}");
    for (f, v) in q_idx.iter().enumerate() {
        assert!(
            STEPS.iter().any(|&(_, idx)| idx == *v),
            "frame {f}: base_q_idx {v}"
        );
    }
}

/// The decoded frames, each frame's `base_q_idx` and the copy.
type Checked = (Vec<av1::Frame>, Vec<u8>, Vec<u8>);

/// Copies `name`, checks the structure and returns the decoded frames, each frame's
/// `base_q_idx` and the copy.
fn check(name: &str, size: (u32, u32), level: u8) -> Checked {
    let src = fixture(name);
    let params = cap360();
    let want = kept(&src, &params);
    let file = copy(&src, &params).unwrap();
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

    let samples: Vec<isobmff::Sample> = t
        .samples(Cursor::new(&file), &lim, &cancel)
        .map(Result::unwrap)
        .collect();
    assert_eq!(samples.len(), want.len(), "kept frames");
    for (s, &p) in samples.iter().zip(&want) {
        assert_eq!(s.cto, 0);
        assert!(s.sync);
        // sample_depends_on 2, sample_is_depended_on 1, non-sync 0.
        assert_eq!(s.flags, Some(0x0240_0000), "sample flags");
        assert_eq!(s.dts - samples[0].dts, p - want[0], "pts");
    }

    let mut dec = av1::Decoder::new(av1::Options::default(), av1::Limits::default());
    let mut seq: Option<Vec<u8>> = None;
    let mut frames = Vec::new();
    let mut q_idx = Vec::new();
    for s in &samples {
        let data = &file[s.range.offset as usize..][..s.range.length as usize];
        q_idx.push(base_q_idx(data));
        let head = first_obu(data).to_vec();
        assert_eq!(
            *seq.get_or_insert_with(|| head.clone()),
            head,
            "sequence header"
        );
        let mut f = dec
            .decode_temporal_unit(data, av1::Format::Section5, &cancel)
            .unwrap();
        assert_eq!(f.len(), 1);
        let f = f.remove(0);
        assert_eq!((f.width, f.height), size);
        assert_eq!(f.frame_type, 0, "key frame");
        frames.push(f);
    }
    keep(name, &file);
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
    let (frames, q_idx, _) = check("m4.mov", (640, 360), 1);
    assert_eq!(frames.len(), 60);
    assert!(has_udu(&frames[0]));
    assert_eq!(frames[0].color.color_primaries, 1);
    assert_eq!(frames[0].color.transfer_characteristics, 1);
    assert_eq!(frames[0].bit_depth, 8);
    steps("m4", &q_idx);
}

#[test]
fn m4a_all_intra() {
    let _g = serial();
    let (frames, q_idx, _) = check("m4a.mov", (640, 360), 1);
    assert_eq!(frames.len(), 60);
    assert!(has_udu(&frames[0]));
    steps("m4a", &q_idx);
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

/// The AAC and raw-box copy of `name`: the video as for the video-only fixtures; the audio
/// samples, `mp4a` entry and raw boxes byte for byte; the audio edit the source's; the
/// audio interleaved at each of the `frags` fragment cuts.
fn audio_and_raw(name: &str, n_frames: usize, frags: usize) {
    let (frames, q_idx, file) = check(name, (640, 360), 1);
    assert_eq!(frames.len(), n_frames);
    assert!(has_udu(&frames[0]));
    steps(name, &q_idx);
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
    // Every copy sample is a sync sample (`check`), so each fragment starts with one; a
    // fragment is 2 s from the first kept frame.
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
    // An empty edit becomes a later start; its length is added to the one edit of the copy.
    let last = *sa.edits.last().unwrap();
    let total: u64 = sa.edits.iter().map(|e| e.segment_duration).sum();
    let empty = total - last.segment_duration;
    assert_eq!(s.timescale, c.timescale, "{name}: movie timescale");
    let want = isobmff::Edit {
        segment_duration: total,
        ..last
    };
    assert_eq!(ca.edits, [want], "{name}: edit");
    let shift = empty * u64::from(sa.timescale);
    assert_eq!(shift % u64::from(s.timescale), 0, "{name}: whole shift");
    let shift = (shift / u64::from(s.timescale)) as i64;
    assert_eq!(cs[0].dts - ss[0].dts, shift, "{name}: start");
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
    for (name, channels) in [("aac_v1.mov", 2), ("aac6_v1.mov", 6), ("aac_late.mov", 2)] {
        let src = fixture(name);
        assert_eq!(sound_entry(&src).0[16..18], [0, 1], "{name}: version");
        quicktime_copy(name, &src, 52, channels);
    }
    let late = fixture("aac_late.mov");
    let lim = isobmff::Limits::default();
    let m = isobmff::parse_movie(&late, &lim, &AtomicBool::new(false)).unwrap();
    let e = &sound(&m).edits;
    assert_eq!((e.len(), e[0].media_time, e[1].media_time), (2, -1, 0));
    assert_eq!(e[0].segment_duration, 500);

    // Version 2, which this ffmpeg writes only above 65535 Hz: the 6-channel entry replaced.
    let src = fixture("aac6_v1.mov");
    let (v1, at) = sound_entry(&src);
    let v2 = version_2(&v1, 6);
    let src = replace_entry(&src, at, &v2);
    keep_raw("aac6_v2.mov", &src);
    quicktime_copy("aac6_v2.mov", &src, 72, 6);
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
    // fraction (34), and the tag of the `ES_Descriptor` in the `esds`, which then does not read.
    let src = fixture("aac_v1.mov");
    let (entry, e) = sound_entry(&src);
    let at = e.offset as usize;
    let esds = entry.windows(4).position(|w| w == b"esds").unwrap();
    for (byte, value, what) in [
        (20, b'a', "mp4a vendor"),
        (31, 1, "mp4a packet size"),
        (35, 1, "mp4a rate"),
        (esds + 8, 9, "esds"),
    ] {
        let mut f = src.clone();
        f[at + byte] = value;
        let r = copy(&f, &cap360());
        assert_eq!(
            r.err(),
            Some(Error::Unsupported(Unsupported::AudioCodec(what))),
            "{what}"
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

/// The peak heap of a copy of `name` above the heap in use before it, and the copy. The body
/// goes to a buffer reserved up front, so it adds nothing.
fn peak(name: &str) -> (usize, Vec<u8>) {
    let src = fixture(name);
    let (params, limits, cancel) = (cap360(), Limits::default(), AtomicBool::new(false));
    let mut body = Vec::with_capacity(32 << 20);
    let cap = body.capacity();
    let base = CURRENT.load(Ordering::Relaxed);
    PEAK.store(base, Ordering::Relaxed);
    let head = encode_av1(Cursor::new(&src), &mut body, &params, &limits, &cancel).unwrap();
    let peak = PEAK.load(Ordering::Relaxed).saturating_sub(base);
    assert_eq!(body.capacity(), cap, "the body buffer grew");
    (peak, [head, body].concat())
}

#[test]
fn peak_heap_does_not_grow_with_length() {
    let _g = serial();
    let (p2, _) = peak("m4.mov");
    let (p8, file) = peak("m4_8s.mov");
    eprintln!("peak heap: 2 s {p2} B, 8 s {p8} B");
    assert!(p8.abs_diff(p2) * 10 <= p2, "2 s {p2} B, 8 s {p8} B");
    // 240 kept frames at 30 fps from the first: cuts at 2, 4 and 6 s.
    assert_eq!(fragments(&file), 4);
}

// Proof files for writing a source lead as an empty edit (not the writer's shape yet): the copy as
// it is today, and the same copy with the lead track's edit list `[E empty, seg from m]` and its
// media from `tfdt` 0. The CI proof jobs play both in real players.

/// The boxes of `b[from..to]`: start, size and type.
fn level(b: &[u8], from: usize, to: usize) -> Vec<(usize, usize, [u8; 4])> {
    let mut out = Vec::new();
    let mut p = from;
    while p < to {
        let size = u32::from_be_bytes(b[p..p + 4].try_into().unwrap()) as usize;
        assert!(size >= 8 && p + size <= to, "box size");
        out.push((p, size, b[p + 4..p + 8].try_into().unwrap()));
        p += size;
    }
    out
}

/// The only box `kind` among `boxes`.
fn one(boxes: &[(usize, usize, [u8; 4])], kind: &[u8; 4]) -> (usize, usize) {
    let mut it = boxes.iter().filter(|b| &b.2 == kind);
    let (at, size, _) = *it.next().expect("box");
    assert!(it.next().is_none(), "two boxes");
    (at, size)
}

/// Where the `elst` of track `id` is (start, size), and its entries (`segment_duration`,
/// `media_time`).
fn elst(file: &[u8], id: u32) -> (usize, usize, Vec<(u64, i64)>) {
    let (moov, size) = one(&level(file, 0, file.len()), b"moov");
    for (trak, tsize, kind) in level(file, moov + 8, moov + size) {
        if &kind != b"trak" {
            continue;
        }
        let kids = level(file, trak + 8, trak + tsize);
        let (tkhd, _) = one(&kids, b"tkhd");
        let at = tkhd + if file[tkhd + 8] == 1 { 28 } else { 20 };
        if u32::from_be_bytes(file[at..at + 4].try_into().unwrap()) != id {
            continue;
        }
        let (edts, esize) = one(&kids, b"edts");
        let (at, size) = one(&level(file, edts + 8, edts + esize), b"elst");
        let v1 = file[at + 8] == 1;
        let n = u32::from_be_bytes(file[at + 12..at + 16].try_into().unwrap()) as usize;
        let mut p = at + 16;
        let mut entries = Vec::new();
        for _ in 0..n {
            let be = |at: usize, n: usize| {
                file[at..at + n]
                    .iter()
                    .fold(0u64, |v, &b| (v << 8) | u64::from(b))
            };
            if v1 {
                entries.push((be(p, 8), be(p + 8, 8) as i64));
                p += 20;
            } else {
                entries.push((be(p, 4), be(p + 4, 4) as u32 as i32 as i64));
                p += 12;
            }
        }
        return (at, size, entries);
    }
    panic!("no track {id}");
}

/// A version 0 `elst` box of `entries`, rate 1.
fn elst_box(entries: &[(u64, i64)]) -> Vec<u8> {
    let mut p = vec![0, 0, 0, 0];
    p.extend((entries.len() as u32).to_be_bytes());
    for &(seg, m) in entries {
        p.extend(u32::try_from(seg).unwrap().to_be_bytes());
        p.extend(i32::try_from(m).unwrap().to_be_bytes());
        p.extend([0, 1, 0, 0]);
    }
    boxed(b"elst", &p)
}

/// `copy` with track `id` given the edit list `[e empty, seg from m]` and every `tfdt` of the track
/// lowered by `lead` (the track's media then starts at 0).
fn lead_as_empty_edit(copy: &[u8], id: u32, e: u64, lead: u64, seg: u64, m: i64) -> Vec<u8> {
    let (at, size, _) = elst(copy, id);
    let ext = isobmff::Extent {
        offset: at as u64,
        length: size as u64,
    };
    let mut out = replace_entry(copy, ext, &elst_box(&[(e, -1), (seg, m)]));
    let mut lowered = 0;
    for (moof, msize, kind) in level(&out, 0, out.len()) {
        if &kind != b"moof" {
            continue;
        }
        for (traf, tsize, kind) in level(&out, moof + 8, moof + msize) {
            if &kind != b"traf" {
                continue;
            }
            let kids = level(&out, traf + 8, traf + tsize);
            let (tfhd, _) = one(&kids, b"tfhd");
            if u32::from_be_bytes(out[tfhd + 12..tfhd + 16].try_into().unwrap()) != id {
                continue;
            }
            let (tfdt, _) = one(&kids, b"tfdt");
            assert_eq!(out[tfdt + 8], 1, "tfdt version");
            let t = u64::from_be_bytes(out[tfdt + 12..tfdt + 20].try_into().unwrap());
            out[tfdt + 12..tfdt + 20].copy_from_slice(&(t - lead).to_be_bytes());
            lowered += 1;
        }
    }
    assert!(lowered > 0, "no fragment of track {id}");
    out
}

/// `e` in the `mvhd` timescale `mts`, in the timescale `ts`, half up.
fn half_up(e: u64, ts: u32, mts: u32) -> u64 {
    (2 * e * u64::from(ts) + u64::from(mts)) / (2 * u64::from(mts))
}

/// The patched copy parses back with the edit list `[e empty, seg from m]` on track `id`, whose
/// first sample has decode time 0.
fn check_shape(file: &[u8], id: u32, e: u64, seg: u64, m: i64) {
    let lim = isobmff::Limits::default();
    let cancel = AtomicBool::new(false);
    let c = isobmff::parse_movie(file, &lim, &cancel).unwrap();
    let t = c.tracks.iter().find(|t| t.id == id).unwrap();
    let edit = |segment_duration, media_time| isobmff::Edit {
        segment_duration,
        media_time,
        rate_integer: 1,
        rate_fraction: 0,
    };
    assert_eq!(t.edits, [edit(e, -1), edit(seg, m)]);
    let first = t
        .samples(Cursor::new(file), &lim, &cancel)
        .next()
        .unwrap()
        .unwrap();
    assert_eq!(first.dts, 0);
}

#[test]
fn empty_edit_proof_files() {
    let _g = serial();
    let lim = isobmff::Limits::default();
    let cancel = AtomicBool::new(false);
    // A: audio late (`aac_late.mov`); B: video late (`video_late.mov`).
    for (name, case, handler) in [
        ("aac_late.mov", "A", b"soun"),
        ("video_late.mov", "B", b"vide"),
    ] {
        let src = fixture(name);
        let today = copy(&src, &cap360()).unwrap();
        let s = isobmff::parse_movie(&src, &lim, &cancel).unwrap();
        let t = s.tracks.iter().find(|t| &t.handler.0 == handler).unwrap();
        let [empty, edit] = t.edits[..] else {
            panic!("{name}: edits {:?}", t.edits)
        };
        assert_eq!(empty.media_time, -1, "{name}: no lead");
        let (_, _, now) = elst(&today, t.id);
        let m = now.last().unwrap().1;
        let lead = half_up(empty.segment_duration, t.timescale, s.timescale);
        let (e, seg) = (empty.segment_duration, edit.segment_duration);
        let patched = lead_as_empty_edit(&today, t.id, e, lead, seg, m);
        check_shape(&patched, t.id, e, seg, m);
        eprintln!("{case}: source {:?}, today {now:?}, lead {lead}", t.edits);
        keep_raw(&format!("{case}_src.mov"), &src);
        keep_raw(&format!("{case}_today.mp4"), &today);
        keep_raw(&format!("{case}_edit.mp4"), &patched);
    }
    // C: a lead and a priming `media_time` above 0: `aac_late.mov` with its audio edit at
    // `media_time` 1024 and `seg` 982 (the media from 1024 to its end, 47104 samples at 48 kHz,
    // rounded up into the `mvhd` timescale 1000).
    let mut src = fixture("aac_late.mov");
    let s = isobmff::parse_movie(&src, &lim, &cancel).unwrap();
    let t = sound(&s);
    let (at, size, entries) = elst(&src, t.id);
    assert_eq!(entries, [(500, -1), (1003, 0)]);
    let new = elst_box(&[(500, -1), (982, 1024)]);
    assert_eq!(new.len(), size);
    src[at..at + size].copy_from_slice(&new);
    let today = copy(&fixture("aac_late.mov"), &cap360()).unwrap();
    let patched = lead_as_empty_edit(&today, t.id, 500, 24000, 982, 1024);
    check_shape(&patched, t.id, 500, 982, 1024);
    keep_raw("C_src.mov", &src);
    keep_raw("C_edit.mp4", &patched);
}
