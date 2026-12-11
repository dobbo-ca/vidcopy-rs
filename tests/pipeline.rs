//! The AV1 copy of the CI fixtures (`tests/fixtures/make.sh`), checked structurally: the copy
//! parses back, holds the kept frames at their source times, at the expected size and level,
//! with one sequence header and the metadata OBUs. vidgate is the real gate; these checks stay
//! small. Needs `VIDCOPY_FIXTURES` (the directory `make.sh` wrote) and fails without it.

use std::io::Cursor;
use std::path::PathBuf;
use std::sync::atomic::AtomicBool;

use vidcopy::{Error, Limits, Params, Unsupported, encode_av1, rate};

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
    assert_eq!(movie.tracks.len(), 1);
    let t = &movie.tracks[0];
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
    (frames, q_idx, file)
}

/// x265's user data unregistered SEI (its version string), carried as private metadata `[5] ++`.
fn has_udu(f: &av1::Frame) -> bool {
    f.metadata
        .iter()
        .any(|m| m.metadata_type == 6 && m.payload.first() == Some(&5))
}

#[test]
fn m4_inter_with_b_frames() {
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
    let (frames, q_idx, file) = check("m4a.mov", (640, 360), 1);
    assert_eq!(frames.len(), 60);
    assert!(has_udu(&frames[0]));
    steps("m4a", &q_idx);
    // The copy for the SSIMULACRA2 measurement (tests/fixtures/score.sh).
    if let Some(dir) = std::env::var_os("VIDCOPY_OUT") {
        let dir = PathBuf::from(dir);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("m4a.av1.mp4"), file).unwrap();
    }
}

#[test]
fn hdr_hlg_metadata_on_every_frame() {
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
fn refused() {
    let cases = [
        ("pq.mov", Unsupported::Colour),
        ("unspec.mov", Unsupported::Colour),
        ("two_video.mov", Unsupported::VideoTrackCount),
        ("audio.mov", Unsupported::TrackType),
    ];
    for (name, code) in cases {
        let r = copy(&fixture(name), &cap360());
        assert_eq!(r.err(), Some(Error::Unsupported(code)), "{name}");
    }
}

#[test]
fn small_budget_is_limit_exceeded() {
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
