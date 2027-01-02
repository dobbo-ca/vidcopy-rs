# AV1 pipeline: types and mappings

The AV1 copy reads the source with isobmff-rs, decodes it with hevc-rs or h264-rs, scales it with
yuvscale-rs, encodes it with av1-rs and writes a fragmented MP4 with isobmff-rs. The call is
`encode_av1(src, av1_body, &Params, &Limits, &cancel) -> Result<Copied, Error>`. The copy has
the AV1 video, every AAC (`mp4a`) and Apple Positional Audio (`apac`) audio, timed metadata (`mebx`) and time code (`tmcd`) track
of the source copied sample for sample, the `tref` of every track, the raw
metadata boxes (`udta`, `meta`, `uuid`) byte for byte, and the video `tapt` scaled. A Dolby
Vision 8.4 source gives an AV1 Dolby Vision 10.4 copy (Dolby Vision, below). The probe
(below) refuses what it lists; the boxes inside the video track that the re-encode rebuilds (a QuickTime `ctab` or
`load`, say) are not carried over.

## Dependencies

The six crates are git dependencies pinned by `rev` (`Cargo.toml`); the only crates.io crate in
the tree is `rayon`, through yuvscale. av1-rs and hevc-rs pin the same isobmff-rs rev, so the
tree holds one isobmff copy, and a bump moves all three. h264-rs (H.264,
`avc1`) has no dependencies; vidgate-rs takes the same rev. av1-rs is built with
its `unstable-video` feature, the video encoder (`VideoEncoder`), whose API may change in any
av1-rs release; the rev pin holds it. dovi-rs (Dolby Vision RPUs, no dependencies) is pinned at
the same rev as vidgate-rs's, so the copy and its gate read RPUs with the same code; a bump
moves both. Only `src/dolby.rs` calls it.

## Types

| Type | Fields | Default |
|---|---|---|
| `Params` | `short_side_cap: Option<u32>`, `full_frame_rate: bool`, `q: u8` (`0..=100`), `r: u32` (`0..=2`) | `Some(1080)`, `false`, 75, 0 |
| `Limits` | `max_alloc: usize`, `max_threads: usize`, `max_fragments: usize` | 1 GiB, the available parallelism (1 when unknown), 43,200 |
| `Head` | `Vec<u8>`: the `ftyp`, `moov` and `sidx` of the copy | - |
| `Copied` | `head: Head`, `bytes: u64`: every byte of the copy, head and body; `pre: Pre`: the pre-check inputs (Pre-check, below) | - |

The stored copy is the head followed by the body the call writes. `Params` has only the fields
the AV1 copy reads; there is no full-quality option until one is defined.

## Keep the original

A copy that saves less than 20% of the source file's bytes is not worth keeping. After the
copy is written, `encode_av1` returns `Err(KeepOriginal(Keep { stage: Measured, source_bytes,
copy_bytes, pre }))` when `5 * copy_bytes > 4 * source_bytes` (exact integers: a copy at exactly 80%
of the source is kept as a copy). `copy_bytes` is `Copied::bytes`, the head plus the body bytes
written, counted by a wrapper on the body writer; `source_bytes` is the source's length, from a
seek to its end after the copy is done.

`keep_check(source_bytes, copy_bytes) -> Result<(), Error>` is the same rule as a pure function
(no `&Limits`: a pure helper, like `timing::end` and `scale::size`) for a caller that makes
another copy of the same source (each copy is checked on its own); the pipeline uses it for
its own copy. `KeepOriginal` is not an `Unsupported` code, and a `Measured` keep is not retried
automatically: the same source gives the same copy. vidcopy only holds a `Write`, so on `Err` the caller discards the body it
stored (its file or buffer) and keeps the original.

## Pre-check

The source's bits per copy pixel are `β = 8 x video_bytes / copy_pixels`: `video_bytes` is the
sum of every video sample's size in the source, and `copy_pixels` is the copy's width x height
x kept frames. Both are known before the first decode (walks A and B and the size rule), so a
source with a low β could be refused before any work. That is log-only here: there is no limit,
and nothing is refused on β. `Copied::pre` carries `Pre { video_bytes, copy_pixels, bit_depth }`
for every copy, kept or not, and so does `Keep::pre` (`Some` from `encode_av1`, `None` from
`keep_check`, which only sees byte counts). A later PR switches the refusal on, with a limit
fitted per source codec and bit depth.

## Order of operations

One reader serves every walk; nothing grows with the length of the source.

1. Parameters, budget and threads. A `q` above 100 or an `r` above 2 is `Invalid("params")`,
   then `limits.max_alloc` below the shares' total is `LimitExceeded`, both before anything is
   read. With `T = limits.max_threads`: `d = max(1, T/4)` threads decode (hevc; h264 decodes on one) and
   scale (yuvscale), `min(8, max(1, T - d))` encode (av1). With `T` above 1 the encoder runs
   on its own thread, one of its threads, beside the decode and the scale of the next frame, so
   at most `T` threads work at once; a thread that does not start is `Io(kind)`. The thread
   holds one frame at a time: that frame is byte checked and written before the next goes in, so
   the copy, and the error of a source that fails, do not depend on `T`.
2. Probe: `read_movie`, then the checks of Probe (below). Each audio, timed metadata and time
   code track is read, in source order, by isobmff `CopiedTrack::read`, which refuses what it
   cannot copy (Errors, below), then the `esds` of each `mp4a` track is read (Probe, below), and
   the raw boxes and the `tref` of every track by `RawHead::read`. Then the sample entry children,
   the SPS of the `hvcC` (4:2:0, 8 or 10 bits, Main, Main 10, Main Intra or Main 10 Intra) or of the
   `avcC` (what this crate takes of what h264-rs decodes: 8-bit 4:2:0, progressive, Baseline, Main, Extended or High), a VUI with
   allowed colour codes that the entry's `colr` agrees with, the entry's width and height, a
   short side in `16..=2160`).
3. Walk A, presentation order: `timing::end` and the rate classifier.
4. Walk B, presentation order: `Keeper` gives the kept frames, `g_min` and `s_max`; then
   `scale::size`, av1 `choose_level` on the copy's size and kept timing (a `min_gap` of `g_min`,
   or 1 s when one frame is kept, which gives the same level as none) gives the level of the
   rate cap and of `ByteCap` (one decoded frame per unit); `choose_level_depth` (ceiling 4.1,
   the copy's depth) gives the signalled level, which counts every decoded frame. The levels
   are chosen before the encoder is made, so a copy above 4.1 is `LevelLimit` whatever its
   encoder would need.

   Decision: 12 Mbps cap kept at 1080p30; the cap follows the depth-0 level. Reason: the cap
   budgets the bytes of each second of shown video. A hidden frame changes the decode work, not
   the frames the viewer gets. Raising the cap with the signalled level (4.0's 12 Mbps to 4.1's
   20 Mbps) would let a depth-1 copy spend two thirds more bytes on the same frames, and its keep
   rule would compare copies under different caps. The lower level's numbers are at or below the
   signalled level's in every column, so the copy conforms to the level it signals.
5. Edit list through isobmff `copy_edits` (a rate other than 1 was refused in the probe); the copy's
   first frame starts at the first kept `pts` plus the decode shift `S`, and a source lead (an
   empty edit of more than 0 ticks) stays the copy's own empty edit. A lead before a `media_time`
   above 0, or with `S` above 0, is `Timing`. The video `tapt`, when there is
   one, is isobmff `TrackAperture::read`, scaled by the coded sizes (`TrackAperture::scaled`).
   Then the scaler and one av1 `VideoEncoder` for the whole copy (Encoder, below); its `av1C` is
   the encoder's four bytes and sequence header, and its level must be the signalled one chosen
   in step 4 (else `Malformed("av1 level")`).
6. Walk C, decode order: each sample goes to the hevc or h264 decoder, tagged with its decode number;
   each output picture is checked against a third walk of the presentation times (order, size,
   depth, colour codes equal to the VUI of the codec record's SPS). Order: the k-th output picture must carry the
   decode number of the k-th sample in presentation order (equal times in decode order), or
   `Timing("timing: output order")`, equal times included. Its SEI updates the `sei` state,
   its Dolby Vision RPU (read with its sample) goes through the rewriter (Dolby Vision, below),
   and a dropped picture stops there. A kept one is scaled (none when size and siting are
   unchanged), encoded by the video encoder with its metadata OBUs, checked by
   `ByteCap::check`, and pushed to isobmff `MovieWriter`. A fragment is cut when
   `floor((pts - p0) / 2 ts)` changes, `p0` the first kept `pts`; the cut is decided before the
   encode, because a fragment starts with a key frame. Before the cut, every
   sample of a copied track whose decode time is before the new fragment's first `pts` (each in its own
   timescale, edit lists left out) goes into the fragment being closed, in decode order.
7. After the decoder flush, the av1 `flush` (the units the encoder still holds): the output
   count must equal the sample count, every kept frame must have been written (a kept frame
   left without a unit is `Timing("timing: output count")`) and, for a Dolby Vision source, no
   RPU may be left held. A unit whose `pts` is not the next kept frame's is
   `Malformed("av1 unit")`. The audio left goes into the last
   fragment, then the writer returns the head. Last, the keep check (above).

Each unit is one sample; its duration is the next kept `pts` minus its own; the last one ends at
`timing::end`. The flags are `video_flags(key, key, !referenced)` of the av1 `Unit`. A key
frame's sample flags are `video_flags(true, true, false)`, `0x0240_0000`:
a sync sample that depends on no other (`sample_depends_on` 2) and may be depended on
(`sample_is_depended_on` 1), its `refresh_frame_flags` 0xFF (AV1 5.9.2). An inter frame's are
`video_flags(false, false, false)`, `0x0141_0000`: not a sync sample, depends on others
(`sample_depends_on` 1) and may be depended on (`sample_is_depended_on` 1), since every frame
of the encoder refreshes at least one reference slot. A unit with `referenced` false (at depth
1, the one that shows a hidden frame) is `video_flags(false, false, true)`, `0x0181_0000`:
`sample_is_depended_on` 2. Units come out in presentation order, one per kept frame, so the
decode time equals the presentation time at every depth and the composition offset is 0. The `av01`
entry keeps `pasp`, `mdcv`, `clli`, `amve` whole; `clap` and the `tkhd` size are scaled
exactly; `colr` is `nclx` from the VUI; for a Dolby Vision source a `dvvC` comes straight after
the `av1C` (Dolby Vision, below).

Audio samples keep their bytes, durations and flags (`WriteSample::copy`); the `mp4a` or `apac`
entry (of an `apac` entry only the version is read; 0 and 1 are copied), `hdlr` and `sgpd` boxes are copied byte for byte, and the `smhd` balance is kept. The audio edit list
is the source's: at most an empty edit (a lead of more than 0 ticks, kept as it is) and one edit of
the source's `media_time` and `segment_duration` (0 stays 0), as the isobmff writer makes it; the
samples keep their decode times. An edit that ends a movie tick or more
after its media is `EditList`. The raw boxes
go where isobmff places them: top-level ones between `ftyp` and `moov`, `moov` children after
`mvex`, `trak` children after `mdia` of the track with the same id.

Timed metadata (`mebx`) and time code (`tmcd`) tracks are copied as audio is, after the video
track in source order: the samples, the edit list and its rules, the entry, `hdlr` and `sgpd`
byte for byte, and the media header (`gmhd` with every child, `nmhd` or `sthd`) byte for byte in
place of `smhd`. `gmhd` is QuickTime's, not an ISO/IEC 14496-12 media header; it is kept as the
source has it. The `tref` of every track (a `cdsc` on a `mebx` track, a `tmcd` on the video
track) is copied byte for byte after `tkhd` and `edts`; the track ids are the source's, so each
reference names the same track. A reference of 0 is copied as it is.

## Encoder

One av1 `VideoEncoder` codes the copy: key frames and inter frames, given in presentation order;
each call returns the ready units (at depth 0 the frame's own, no delay). It is made once per call with:

- `VideoFormat`: the copy's size, the source bit depth, `Layout::Yuv420` and the VUI's colour
  codes, range and siting.
- `quality`: `q - 15r` (at least 0); `r` is the gate retry, each retry a new copy and a new
  encoder.
- `speed`: `Speed::Fast` (from 2026-12-19, `Default` before).
- `timing`: the `VideoTiming` the level was chosen with (step 4); every kept `pts` holds to it.
- `key_interval`: 60, the interval av1-rs's own video benches use. A copy from 50 to 60 fps
  (only with the full-frame-rate opt-in; the default plan decimates to 30 or less) uses its 2 s
  fragment's frame count, `ceil(2n/d)` for the rate `n/d`: 100 to 120, under the order hint's
  128, so no key frame falls inside a fragment.
- `Hierarchy`: `max_depth` 0 (`DEPTH`: each frame shown as it is coded), `level_ceiling` 9 (4.1).
  Decision: depth stays 0 in this change; depth 1 becomes the default only by a measured keep
  rule. Reason: a default switch changes every copy's bytes and is judged on measurements this
  change does not make. The depth is a parameter of the pipeline (the `fixtures` entry
  `encode_av1_depth` sets it for the depth 1 tests).
- `rate_cap`: the depth-0 level's bitrate over 1 s, `max_bytes = cap_kbps * 125` and `window = ts`
  (docs/cap.md).

Each kept frame goes in with its `pts` minus `p0` (so the encoder's clock starts at 0) and its
metadata OBUs. It is a key frame when it is the first, when it starts a fragment, when a
persisting SEI message changed since the last kept frame (dropped pictures included; SEI,
below), or when the key interval (60 frames; 100 or 120 for a 50 to 60 fps copy) has passed
since the last key frame. Every 2 s fragment so starts
with a key frame; at 30 fps and below the interval falls inside a fragment only on a clock a
little fast. Only a key frame's unit carries the sequence header; it is the same on every key
frame and is the one in the `av1C`.

At depth 1 the later of each two inter frames is coded first as a hidden frame, then the earlier
frame shown, then a `show_existing_frame` unit for the hidden one: the first frame of a pair
waits in the encoder for the second. A pair whose second frame is noisy is not grouped: both
are coded in order as shown frames. Each call to `encode` returns zero or more units. vidcopy
keeps the given frames in a queue (`pending`, at most two); each unit shows the oldest, which
supplies the sample's duration, cut flag and decode gap. A frame held when a key frame comes (a
fragment start, a changed persisting SEI message, the key interval) is coded alone, and its unit
comes out before the key frame's, in the same call; the one held at the end comes out of
`flush`. The metadata of a frame (SEI and the Dolby Vision T.35) comes out in the unit that
shows it.

## Budgets

| Share | `max_alloc` | Notes |
|---|---|---|
| demux | 64 MiB | each isobmff read call, its own 64 MiB; single boxes and audio samples read whole at most 1 MiB. What the copy holds throughout is not counted here: the raw boxes and audio entries and `hdlr`s are capped by the 16 MiB `MetadataSize` rule, the audio `sgpd` and `sbgp` copies only by their call's 64 MiB |
| decode | 352 MiB | hevc or h264, its DPB the only picture queue |
| scale | 32 MiB | yuvscale |
| frames | 128 MiB | vidcopy's buffers: one source picture, the copy picture (8 and 16 bit), the largest sample; a second 16-bit copy picture for the encoder's thread when the share holds it too, else the encoder runs on the caller's thread; for a Dolby Vision source also the held RPUs (at most 32, each within one dovi-rs call's 1 MiB) and two dovi-rs calls, about 34 MiB more (Dolby Vision, below) |
| encode | 160 MiB | av1: the video encoder's stream (4 reference frames; at depth 1 also a fifth reference frame and the held source frame, the quarter-size planes of the latest, the timing and rate cap rings), held for the whole copy, plus one frame's working set |
| mux | 32 MiB | isobmff writer, one 2 s fragment (audio included) |
| total | 768 MiB | the least `max_alloc` a call accepts |

The decode share is for the largest stream of Level 5.1 or 5.2. hevc charges the pictures it
keeps as references and the output copies that wait for their turn, at most
`2 * MaxDpbSize` = 12 pictures together (H.265 A.4.2: 6 at the largest picture size). At
4096x2176 and 10 bits, with the motion and block data, that is 323.0 MiB, plus the coded data of
one picture and the SEI messages of each picture not yet output (at most 1 MiB of SEI NAL units
for each sample, Probe). A source of
Level 6 or above that needs more is `LimitExceeded`.

h264-rs documents a peak of 216 MB for the largest stream of Level 5.2; a stream that does not
start with an IDR picture uses a 16-frame buffer until the first one and may not fit. Its
`max_pictures` is `usize::MAX`: it counts over the decoder's life, where hevc counts per push.

## Probe

| Source | Code |
|---|---|
| no video track, or more than one | `VideoTrackCount` |
| a track other than video, audio (`soun`), timed metadata (`meta`) and time code (`tmcd`), for example text; refused whole, whatever its boxes | `TrackType` |
| a `meta` track whose entry is not `mebx` (`mett`, `urim`, ...), a `tmcd` track whose entry is not `tmcd` (`tc64`) (from `CopiedTrack::read`, `"track entry"`) | `TrackType` |
| a `meta` or `tmcd` track with other than one sample entry (from `CopiedTrack::read`, `"track entries"`) | `SampleEntryBox` |
| an edit with a rate other than 1 on any track | `EditListRate` |
| a `meta` or `tmcd` track isobmff does not copy otherwise: a box other than `udta`, `meta`, `uuid`, `tref` in the `trak` and exactly one media header (`gmhd`, `nmhd` or `sthd`), `dinf` and `hdlr` in `minf`, `sgpd` and `sbgp` in `stbl` (the padding boxes `free`, `skip` and `wide` are dropped); an edit shape the copy cannot hold, or media that ends at least one movie tick before its edit; an `mdhd` timescale of 0 | by its error (Errors, below): `Container`, `EditList`, `Timing`, `SampleTable`, `ApertureBox` |
| an audio track isobmff does not copy (`CopiedTrack::read`), including a QuickTime `mp4a` of version 1 or 2 that it cannot write as version 0 | by its error (Errors, below): `AudioCodec(detail)`, `SampleTable`, `EditList`, `Timing`, `ApertureBox`, `Container` |
| an audio `mp4a` entry (as the copy carries it: version 0, a QuickTime entry rewritten) without an `esds` that reads: the first `esds` (ISO/IEC 14496-14 5.6) among the children after the 28 bytes of a version 0 entry, each child before it a whole box; after its version and flags an `ES_Descriptor` (tag 3, ISO/IEC 14496-1 7.2.6.5; sizes of 1 to 4 bytes of 7 bits, 8.3.3, within the parent) with `ES_ID`, the flags and the fields they announce (`streamDependenceFlag` 0x80: 2 bytes, `URL_Flag` 0x40: a length byte and the URL, `OCRstreamFlag` 0x20: 2 bytes), then a `DecoderConfigDescriptor` (tag 4, 7.2.6.6) of any object type; for MPEG-4 audio (0x40), after its 13 fixed bytes, a `DecoderSpecificInfo` (tag 5, 7.2.6.7) holding the audio object type (5 bits; 31 is the escape, 6 more bits, ISO/IEC 14496-3 1.6.2.1) | `AudioCodec("esds")` |
| an audio track with `sdtp`, `padb`, `stdp`, `subs`, `stps`, `stsh`, `saiz` or `saio` (in its `stbl` or a `traf`), or a `traf` `sgpd` or `sbgp` (from `CopiedTrack::read`) | `SampleTable` |
| `emsg`, `prft` | `PositionalBox` |
| data after the last box | `Container` |
| a box in an audio track other than `udta`, `meta`, `uuid`, `tref` in the `trak` and what the writer copies or rebuilds in its place (`dinf`, `hdlr` and at most one `smhd` in `minf`, `sgpd` and `sbgp` in `stbl`), or the padding boxes `free`, `skip` and `wide` at any level, which are dropped (from `CopiedTrack::read`) | `Container` |
| a top-level or `moov` box that is not `udta`, `meta` or `uuid` and that the writer does not rebuild (`mdat`, `free`, `skip`, `wide`, `pnot`, `mvex`, `sidx`, `styp`, `mfra`, `mfro`, `ssix`, `iods`, ...) | `Container` |
| raw metadata boxes over 16 MiB | `MetadataSize` |
| a `meta` at any level whose `iloc` has an extent at a file offset (construction method 0), or a `meta` that cannot be read | `Container` |
| a `udta`, `meta` or `uuid` that isobmff does not place (in a `moof` or `traf`, or deeper in a `trak` than its children); two `tref` boxes in a `trak`, or a non-zero `tref` reference to a track the source does not have (from `RawHead::read`; a `tref` is otherwise copied on every track, the video's included) | `Container` |
| a video `tapt` with more than one, a child other than `clef`, `prof`, `enof`, a repeated or malformed child, or a size that does not scale | `ApertureBox` (or `Malformed("tapt")`) |
| `dvh1`, `dvhe` entry; an `hev1` entry with a `dvcC`/`dvvC`; a NAL of type 62 or 63 in a sample of a source without a `dvcC`/`dvvC` (walk C) | `DolbyVision` |
| a Dolby Vision source outside 8.4, two `dvcC`/`dvvC` children included (Dolby Vision, below) | `DolbyVisionProfile` |
| an entry other than `hvc1`, `hev1`, `avc1`, or one without its codec record (`hvcC`, `avcC`) | `Codec` |
| an entry child outside `colr pasp clap mdcv clli amve btrt fiel dvcC dvvC` and the entry's codec record (`hvcC` in `hvc1` and `hev1`, `avcC` in `avc1`), a repeated one, an ICC `colr`, an interlaced `fiel` | `SampleEntryBox` |
| a video entry width or height other than the SPS size after the conformance window (H.264: after frame cropping) | `SampleEntryBox` |
| bytes in the video entry after its last child other than none or exactly 4 zero bytes (the optional terminator of Apple's QuickTime File Format, Video sample description; isobmff-rs skips any tail under 8 bytes); an entry with no children is `Codec` (no `hvcC`) before its tail counts | `SampleEntryBox` |
| colour codes outside primaries {1, 2, 5, 6, 9}, transfer {1, 2, 6, 13, 14, 15, 16, 18}, matrix {1, 2, 5, 6, 9} (each field on its own; the copy keeps the codes, 2 included); no VUI | `Colour` |
| an MDCV (137) or CLL (144) SEI message, in the `hvcC` or a sample, whose payload differs from the entry's `mdcv` or `clli` payload when the entry has that box (both have the same layout; the SEI length rule comes first) | `Colour` |
| an `nclx` or `nclc` `colr` whose primaries, transfer or matrix differ from the VUI's, or an `nclx` full-range flag other than `video_full_range_flag` | `Colour` |
| HEVC: `hvcC` bytes 1..13 (ISO/IEC 14496-15 8.3.3.1: `general_profile_space`, `general_tier_flag` and `general_profile_idc` in byte 1, the compatibility flags in bytes 2..6, the 48 constraint flags in bytes 6..12, `general_level_idc` in byte 12) other than the SPS's | `SampleEntryBox` |
| HEVC: none of Main, Main 10 (H.265 A.3.2, A.3.3), Main Intra or Main 10 Intra (A.3.5, Table A.2) from the SPS: `general_profile_idc` 1 or flag[1], 2 or flag[2], or 4 or flag[4] with the constraint flags `max_12bit` to `one_picture_only` equal to the Main Intra or Main 10 Intra row (`lower_bit_rate` either); not 4:2:0; luma and chroma depths that differ or are not 8 or 10 | `ChromaOrDepth` |
| H.264: a `profile_idc` other than 66, 77, 88 and 100 (High 10, 4:2:2 and 4:4:4 are profiles of their own), High with a chroma format or depth other than 8-bit 4:2:0 | `ChromaOrDepth` |
| H.264: interlace (`frame_mbs_only_flag` 0; h264-rs decodes it, vidcopy refuses it: the `avcC` record's first SPS, then every picture in walk C), FMO, SP and SI slices, data partitioning, an SVC, MVC or auxiliary picture NAL unit (walk C for the last three) | `Codec` |
| H.264: a picture timing SEI message with a clock timestamp, or a malformed SEI NAL unit (walk C) | `Sei` |
| more than 1 MiB of SEI NAL units in a sample, counted with the samples without a slice before it, before they are decoded (walk C) | `Sei` |
| H.264: a picture that its slices do not cover (walk C) | `Malformed` |
| A sample aspect ratio in the VUI other than unspecified or 1:1, without a `pasp` of the same ratio (the copy carries no VUI; the codec record's SPS, then every picture in walk C) | `SampleEntryBox` |
| H.264: a first picture that is not IDR, as in an open GOP cut at an I picture, whose leading B pictures would decode wrongly (walk C) | `Codec` |
| H.264: a `frame_num` gap when the SPS does not set `gaps_in_frame_num_value_allowed_flag`: a lost reference picture (H.264 8.2.5.2; walk C) | `Malformed` |

An absent chroma location counts as 0. The profile bytes of an `avcC` are not compared with its
SPS, and an H.264 sample is not scanned for Dolby Vision RPUs (a `dvcC`/`dvvC` on an `avc1` entry
is `DolbyVision`).

Three boxes are accepted in the source and removed because they would be invalid in the copy:
`iods` (the MPEG-4 Systems profile descriptor: its values describe the source codecs), `pnot`
(the QuickTime preview pointer: it points to a preview atom the copy does not have) and a
track's `minf/hdlr` (the QuickTime data handler: it names the data-reference handler of the
source `dinf`, which the copy replaces with its own). `iods` and `pnot` are on the rebuilt list
of the top-level and `moov` rule above; `minf/hdlr` is a track box the writer never copies (the
isobmff audio box list names it, the video track keeps only its raw boxes).

## Errors

Errors carry codes only, never file data. `Error` has `Unsupported(code)`, `Invalid`,
`LimitExceeded`, `Cancelled`, `Io(kind)`, `Malformed(detail)` and `KeepOriginal(Keep)` (above;
no crate's error maps to it). Each crate's error maps as follows.

| Crate | Error | vidcopy |
|---|---|---|
| isobmff | `Unsupported("edit list")` | `Unsupported(EditList)` (a rate other than 1, on any track, is caught from the edits first: `EditListRate`) |
| | `Unsupported("track entries")`; `Unsupported("track entry")` | `Unsupported(SampleEntryBox)`; `Unsupported(TrackType)` |
| | `Unsupported("timing...")` | `Unsupported(Timing(detail))` |
| | `Unsupported("tapt")` | `Unsupported(ApertureBox)` |
| | `Unsupported` `"sample entry"`, `"sample entries"`, `"wave"`, `"chan"` (a `chan` whose channel order differs from the `esds`), or starting `"mp4a "` (`"mp4a version"`, `"mp4a size"`, `"mp4a vendor"`, `"mp4a rate"` and the like: a QuickTime entry the writer cannot write as version 0), `"apac version"` (sound description version 2 or higher) or `"apac stsd version"` (an `apac` entry in an `stsd` of a version other than 0) | `Unsupported(AudioCodec(detail))`, the isobmff string |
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
| h264 | `Unsupported` `"profile_idc"`, `"chroma_format_idc"`, `"bit depth"` | `Unsupported(ChromaOrDepth)` |
| | `Unsupported("pic_timing clock timestamp")`; `MalformedSei` | `Unsupported(Sei)` |
| | any other `Unsupported` | `Unsupported(Codec)` |
| | `WidthLimit`, `HeightLimit`, `PixelLimit`, `PictureLimit`, `AllocLimit`, `OutOfMemory` | `LimitExceeded` |
| | `InvalidData(d)`; `NoPicture`; a future variant | `Malformed(d)`; `Malformed("no picture")`; `Malformed("h264")` |
| | `Cancelled` | `Cancelled` |
| av1 | `LevelLimit` | `Unsupported(LevelLimit)` |
| | `RateCap` (a frame over the rate cap at `quality`, minus 15 and minus 30) | `Unsupported(RateCap)` |
| | `AllocLimit`, `OutOfMemory`, `WidthLimit`, `HeightLimit`, `PixelLimit` | `LimitExceeded` |
| | `Cancelled` | `Cancelled` |
| | `MetadataLimit` (one frame's SEI metadata) | `Unsupported(Sei)` |
| | `InvalidInput(d)`, `Invalid(d)`, `Unsupported(d)`, `Container(d)`; `Truncated`; `InterFrame` | `Malformed(d)`; `Malformed("truncated")`; `Malformed("inter frame")`. vidcopy only encodes, so these are bugs. |
| yuvscale | `Invalid(d)`; `Upscale` | `Malformed(d)`; `Malformed("upscale")` |
| | `PixelLimit`, `AllocLimit`, `OutOfMemory` | `LimitExceeded` |
| | `Cancelled` | `Cancelled` |
| dovi | `Cancelled`; `LimitExceeded` | `Cancelled`; `LimitExceeded` |
| | `Unsupported(Profile)` | `Unsupported(DolbyVisionProfile)` |
| | any other error of the configuration record | `Unsupported(DolbyVisionProfile)` |
| | of an RPU: `Unsupported(PrevRpu)`; `Unsupported(Av1PayloadSize)`; any other (a future variant included) | `Unsupported(DolbyVisionRpuRef)`; `Unsupported(DolbyVisionRpuSize)`; `Unsupported(DolbyVisionRpu)` |
| | any error of the level (`config::level`) | `Unsupported(LevelLimit)` |

The other `Unsupported` codes (`Sei`, `Colour`, `Size`, `PositionalBox`, `MetadataSize`,
`SampleEntryBox`, `TrackType`, `DolbyVision`, `DolbyVisionProfile`, `DolbyVisionRpu`,
`DolbyVisionRpuRef`, `DolbyVisionRpuSize`) are vidcopy's own probe and walk results, and
`SampleEntryBox` and `TrackType` also come from the isobmff details above.
`RateCap` also comes from vidcopy's byte check (`docs/cap.md`).

## SEI to AV1 metadata (`sei`)

`sei::State::update` takes the SEI messages of every picture in output order, kept or dropped,
and returns the metadata OBUs of that picture's AV1 frame; the caller discards them for a dropped
picture.

H.264 messages (h264-rs attaches each to the picture after it) take the same table: the carried
types mean the same there, and type 1 is picture timing, which h264-rs refuses when it holds a time
code (Probe, above), so dropping it loses none. An SEI NAL unit h264-rs cannot parse is also
`Unsupported(Sei)`.

| `payloadType` (HEVC names) | AV1 |
|---|---|
| 0, 1, 3, 6, 129, 130, 132 (buffering, timing, filler, recovery point, parameter sets, decoding unit, picture hash) | dropped |
| 137 mastering display colour volume | `metadata_type` 2 (MDCV), converted (below) |
| 144 content light level | `metadata_type` 1 (CLL), the 4 bytes unchanged |
| 5 user data unregistered, 136 time code, 147 alternative transfer, 148 ambient viewing | `metadata_type` 6 (private), payload `[payloadType] ++ payload` |
| 4 (ITU-T T.35) starting `B5 00 3B` (Dolby Vision; an 8.4 source carries its RPU in NAL unit 62, not in an SEI) | `Unsupported(DolbyVision)` |
| anything else, including other T.35 (HDR10+), 45 (frame packing) and the multi-layer types | `Unsupported(Sei)` |

An SEI NAL unit that is not whole `sei_message()`s followed by exactly the 0x80 trailing byte
is also `Unsupported(Sei)`: the decoder runs with `strict_sei`, so the copy never drops the
messages after the fault.

A decoded picture hash (132 in a suffix SEI NAL unit) that cannot be checked is `Unsupported(Sei)`
too, also from `strict_sei`: two hashes of one `hash_type` with different values on a picture, a
hash without a picture (before the first slice of a sample, or after an end of sequence), a length
that is not one value per plane, and a `hash_type` above 2. Hashes of different types and exact repeats are dropped as above; a suffix SEI
in the `hvcC` has no picture and is not read.

The time code goes into the private type only: av1-rs does not write `metadata_type` 5
(timecode), whose payload is bit-packed.

**Persisting messages.** 137, 144, 147 and 148 persist. The latest message of each type, on any
picture, dropped ones included, is in effect, and every kept frame, key or inter, carries all of
them. `update` also says whether the messages in effect changed (a new value, not an exact
repeat); the first kept frame after a change, on a kept or a dropped picture, is coded as a key
frame. 5 and 136 go only on their own picture's frame, and are lost with a dropped picture.

**Order in a frame.** MDCV, CLL, then the private messages: 147 and 148 in effect first, then
this picture's 5 and 136 in bitstream order. An exact repeat of a 5 or 136 message on one
picture is carried once, at the place of the first; the same bytes on a later picture are that
picture's own message and are carried there (the design rule "Exact repeat on one picture" of
2026-12-17, shared with the gate and kept outside this repository). x265 with
`repeat-headers` (on whenever `master-display` or `max-cll` is set) writes its info SEI (5, about
2.4 KB) in the `hvcC` and again in band in the first access unit, and the decoder gives the first
picture both. Carried twice, it took about 4.8 KB of the first frame's byte-rate share and
dropped that frame to the bottom of the quality ladder.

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

## Dolby Vision

A Dolby Vision 8.4 source gives an AV1 Dolby Vision 10.4 copy; `src/dolby.rs` holds every
dovi-rs call, each with 1 MiB and one thread.

**Acceptance.** An `hvc1` entry with one `dvcC` or `dvvC` child of exactly 32 bytes that parses
and validates, sits in the box its profile belongs in, and is profile 8, compatibility id 4
(HLG), RPU and base layer present, no enhancement layer, `dv_md_compression` 0 and no feature
flag. The base layer is 10-bit luma and chroma with primaries 9, matrix 9 and transfer 18. Every
sample holds exactly one NAL unit of type 62 (the RPU) and none of type 63: none or two of type
62 is `DolbyVisionRpu`, one of type 63 is `DolbyVisionProfile`. Anything else of a Dolby Vision
source is `DolbyVisionProfile` (Probe, above), as is an RPU of a profile other than 8.

**Each RPU** (walk C) is read in decode order: the NAL unit at most 64 KiB and the body (the
payload without `0x19` and its trailing zero bytes) at most 512 bytes, else
`DolbyVisionRpuSize`; then parsed (CRC included). A reuse of the previous RPU is
`DolbyVisionRpuRef`; more than one mapping partition, a `scene_refresh_flag` above 1, or a
`bl_video_full_range_flag` other than the VUI's is `DolbyVisionRpu`. At most 32 RPUs (twice
H.265's largest DPB) are held at once, by decode number, else `LimitExceeded`; each leaves when
its picture leaves the decoder, and none may be left after the flush.

**Rewrite and attach.** In presentation order every picture's RPU goes through dovi-rs's
rewriter, kept or dropped. A scene cut on a dropped frame moves to the next kept frame (one
without DM data is `DolbyVisionRpu`); the L5 active area follows the picture size for a scaled
copy. A kept frame's RPU is written, then wrapped as ITU-T T.35 (country `B5`, provider `003B`,
code `00000800`, the EMDF container around the RPU without `0x19` and its trailing zero bytes)
in a `metadata_type` 4 OBU, the last metadata OBU of the frame, after those of Order in a frame
(SEI, above). A body outside 6..=512 bytes there is `DolbyVisionRpuSize`.

**Level and cap.** The Dolby Vision level is the lowest with `w <= max_width` and
`w * h * ts <= max_pixel_rate * g_min` (the copy's size, the timescale and the shortest kept
gap; one frame counts as 1 frame per second), as dovi-rs's `config::level` gives it; above 09
is `LevelLimit`. The rate cap is the lower of the AV1 level's and that level's main-tier rate
(`Level::with_dv`, `docs/cap.md`).

**`dvvC`.** The `av01` entry carries a 32-byte `dvvC` straight after `av1C`: version 1.0,
profile 10, the level, RPU and base layer present, no enhancement layer, compatibility id 4,
`dv_md_compression` 0, then zeros. At level 1 the payload starts `01 00 14 0D 40 00`.

**Memory.** A Dolby Vision source adds about 34 MiB to the `frames` share (Budgets, above): the
32 held RPUs, each within one dovi-rs call's 1 MiB, and two calls in flight.

**CI.** FFmpeg reads the copy's `dvvC` and side data, and vidgate-rs checks the carried RPUs
against the source's with the same dovi-rs rev (`docs/testing.md`).

## AV1 level table (`cap::Level::av1`)

`Level::av1(seq_level_idx)` gives the byte check's and the rate cap's numbers (`docs/cap.md`)
of a Main-tier level, from the spec's Annex A.3 table (as in libaom `av1_level_defs`). 4.1 is
the highest level a copy may use until a level 5 copy is proven to decode on hardware; any
other index (5.0 and above, or one the spec leaves undefined) is `Unsupported(LevelLimit)`.

| Level | `seq_level_idx` | `cap_kbps` | `main_cr` | `max_display_rate` |
|---|---|---|---|---|
| 2.0 | 0 | 1500 | 2 | 4,423,680 |
| 2.1 | 1 | 3000 | 2 | 8,363,520 |
| 3.0 | 4 | 6000 | 2 | 19,975,680 |
| 3.1 | 5 | 10,000 | 2 | 31,950,720 |
| 4.0 | 8 | 12,000 | 4 | 70,778,880 |
| 4.1 | 9 | 20,000 | 4 | 141,557,760 |
