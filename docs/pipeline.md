# AV1 pipeline: types and mappings

The AV1 copy reads the source with isobmff-rs, decodes it with hevc-rs, scales it with
yuvscale-rs, encodes it with av1-rs and writes a fragmented MP4 with isobmff-rs. This version
has the pieces that need no pipeline: the dependencies, the call's types, the error mapping, the
SEI mapping and the AV1 level table. The call itself, `encode_av1`, follows.

## Dependencies

The four crates are git dependencies pinned by `rev` (`Cargo.toml`); the only crates.io crate in
the tree is `rayon`, through yuvscale. hevc-rs and av1-rs pin an older isobmff-rs of their own,
so the tree holds two isobmff copies. That is harmless: no isobmff type crosses a crate boundary
(hevc takes the `hvcC` payload as bytes, av1 returns bytes).

## Types

| Type | Fields | Default |
|---|---|---|
| `Params` | `short_side_cap: Option<u32>`, `full_frame_rate: bool`, `q: u8`, `r: u32` | `Some(1080)`, `false`, 85, 0 |
| `Limits` | `max_alloc: usize`, `max_threads: usize`, `max_fragments: usize` | 1 GiB, the available parallelism (1 when unknown), 43,200 |
| `Head` | `Vec<u8>`: the `ftyp`, `moov` and `sidx` of the copy | - |

The stored copy is the head followed by the body the call writes. `Params` has only the fields
the AV1 copy reads; there is no full-quality option until one is defined.

## Errors

Errors carry codes only, never file data. `Error` has `Unsupported(code)`, `Invalid`,
`LimitExceeded`, `Cancelled`, `Io(kind)` and `Malformed(detail)`. Each crate's error maps as
follows.

| Crate | Error | vidcopy |
|---|---|---|
| isobmff | `Unsupported("edit list")` | `Unsupported(EditList)` (a rate other than 1 is caught from the edits first: `EditListRate`) |
| | `Unsupported("timing...")` | `Unsupported(Timing(detail))` |
| | `Unsupported("tapt")` | `Unsupported(ApertureBox)` |
| | `Unsupported` `"sample entry"`, `"sample entries"`, `"mp4a version"`, `"wave"` | `Unsupported(AudioCodec)` |
| | `Unsupported` `"sdtp"`, `"padb"`, `"stdp"`, `"subs"`, `"stps"`, `"stsh"`, `"saiz"`, `"saio"`, `"fragment sample groups"`, `"group index"` | `Unsupported(SampleTable)` |
| | any other `Unsupported`; `UnknownFormat`, `NoMeta`, `NoMoov`, `NoSuchItem` | `Unsupported(Container)` |
| | `LimitExceeded`, `OutOfMemory` | `LimitExceeded` |
| | `Truncated`; `Malformed(d)` | `Malformed("truncated")`; `Malformed(d)` |
| | `Cancelled`; `Io(kind)` | `Cancelled`; `Io(kind)` |
| hevc | `Unsupported` `"chroma format"`, `"chroma_format_idc 2 or 3"`, or starting `"bit depth"` | `Unsupported(ChromaOrDepth)` |
| | any other `Unsupported` | `Unsupported(Codec)` |
| | `WidthLimit`, `HeightLimit`, `PixelLimit`, `PictureLimit`, `AllocLimit`, `OutOfMemory` | `LimitExceeded` |
| | `InvalidData(d)`; `InterSlice`; `NoPicture`; a future variant | `Malformed(d)`; `Malformed("inter slice")`; `Malformed("no picture")`; `Malformed("hevc")` |
| | `Cancelled` | `Cancelled` |
| av1 | `LevelLimit` | `Unsupported(LevelLimit)` |
| | `AllocLimit`, `OutOfMemory`, `WidthLimit`, `HeightLimit`, `PixelLimit` | `LimitExceeded` |
| | `Cancelled` | `Cancelled` |
| | `InvalidInput(d)`, `Invalid(d)`, `Unsupported(d)`, `Container(d)`; `MetadataLimit`; `Truncated`; `InterFrame` | `Malformed(d)`; `Malformed("av1 metadata limit")`; `Malformed("truncated")`; `Malformed("inter frame")`. vidcopy only encodes, so these are bugs. |
| yuvscale | `Invalid(d)`; `Upscale` | `Malformed(d)`; `Malformed("upscale")` |
| | `PixelLimit`, `AllocLimit`, `OutOfMemory` | `LimitExceeded` |
| | `Cancelled` | `Cancelled` |

The other `Unsupported` codes (`Sei`, `Colour`, `Size`, `PositionalBox`, `MetadataSize`,
`SampleEntryBox`, `TrackType`, `DolbyVision`) are vidcopy's own probe results.

## SEI to AV1 metadata (`sei`)

`sei::State::update` takes the SEI messages of every picture in output order, kept or dropped,
and returns the metadata OBUs of that picture's AV1 frame; the caller discards them for a dropped
picture.

| HEVC `payloadType` | AV1 |
|---|---|
| 0, 1, 3, 6, 129, 130, 132 (buffering, timing, filler, recovery point, parameter sets, decoding unit, picture hash) | dropped |
| 137 mastering display colour volume | `metadata_type` 2 (MDCV), converted (below) |
| 144 content light level | `metadata_type` 1 (CLL), the 4 bytes unchanged |
| 5 user data unregistered, 136 time code, 147 alternative transfer, 148 ambient viewing | `metadata_type` 6 (private), payload `[payloadType] ++ payload` |
| 4 (ITU-T T.35) starting `B5 00 3B` (Dolby Vision) | `Unsupported(DolbyVision)` |
| anything else, including other T.35 (HDR10+), 45 (frame packing) and the multi-layer types | `Unsupported(Sei)` |

The time code goes into the private type only: av1-rs does not write `metadata_type` 5
(timecode), whose payload is bit-packed.

**Persisting messages.** 137, 144, 147 and 148 persist. The latest message of each type, on any
picture, dropped ones included, is in effect; every AV1 frame is a key frame, so every kept frame
carries all of them. 5 and 136 go only on their own picture's frame, and are lost with a dropped
picture.

**Order in a frame.** MDCV, CLL, then the private messages: 147 and 148 in effect first, then
this picture's 5 and 136 in bitstream order.

**MDCV.** H.265 D.2.28 gives the three primaries in the order green, blue, red (D.3.28, as SMPTE
ST 2086 recommends), then the white point, each `x, y` in units of 0.00002 (`u(16)`), then the
maximum and minimum luminance in units of 0.0001 cd/m2 (`u(32)`). AV1 `metadata_hdr_mdcv` gives
red, green, blue and the white point in 0.16 fixed point (`f(16)`), the maximum luminance in 24.8
and the minimum in 18.14 fixed point (`f(32)`). So, in exact integers rounded half up:

- chromaticity: `v * 65536 / 50000`;
- maximum luminance: `v * 256 / 10000`;
- minimum luminance: `v * 16384 / 10000`.

No exact tie occurs (each denominator over 16 is odd against a power of two), so half up and
half even agree. A value H.265 allows but AV1 cannot hold (a chromaticity of 50000 or more, a
minimum luminance of 262,144 cd/m2 or more) is `Unsupported(Sei)`; a payload other than 24 bytes
is `Malformed("sei: mdcv")`, and a CLL other than 4 bytes `Malformed("sei: cll")`. On an error
the state is unchanged.

Vector: x265 `master-display` `G(8500,39850)B(6550,2300)R(35400,14600)WP(15635,16450)L(10000000,50)`
(BT.2020, D65, 1000 and 0.005 cd/m2) becomes R (46399, 19137), G (11141, 52232), B (8585,
3015), WP (20493, 21561), max 256,000, min 82. The Display P3 form of the same,
`G(13250,34500)B(7500,3000)R(34000,16000)`, gives R (44564, 20972), G (17367, 45220), B (9830,
3932).

## AV1 level table (`cap::Level::av1`)

`Level::av1(seq_level_idx)` gives the byte cap's numbers (`docs/cap.md`) of a Main-tier level,
from the spec's Annex A.3 table (as in libaom `av1_level_defs`). 5.1 is the highest level a copy
may use; any other index (5.2 and above, or one the spec leaves undefined) is
`Unsupported(LevelLimit)`.

| Level | `seq_level_idx` | `cap_kbps` | `main_cr` | `max_display_rate` |
|---|---|---|---|---|
| 2.0 | 0 | 1500 | 2 | 4,423,680 |
| 2.1 | 1 | 3000 | 2 | 8,363,520 |
| 3.0 | 4 | 6000 | 2 | 19,975,680 |
| 3.1 | 5 | 10,000 | 2 | 31,950,720 |
| 4.0 | 8 | 12,000 | 4 | 70,778,880 |
| 4.1 | 9 | 20,000 | 4 | 141,557,760 |
| 5.0 | 12 | 30,000 | 6 | 267,386,880 |
| 5.1 | 13 | 40,000 | 8 | 534,773,760 |
