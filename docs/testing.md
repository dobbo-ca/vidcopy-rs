# Testing

PR CI starts from a `/ci` comment (`.github/workflows/pr.yml`): it runs `ci.yml`, the fuzz targets
(below) and Semgrep, and reports the `ci` status. `.github/workflows/ci.yml` has two main jobs on GitHub-hosted `ubuntu-24.04` runners, both
built from `.github/ci/Dockerfile`. `test`: `cargo fmt --check`, `cargo clippy --all-targets
--all-features -- -D warnings` and `cargo test`. `pipeline`: the fixtures and the pipeline tests
(Fixtures, below) and the SSIMULACRA2 of the m4a copy (Quality, below). Non-test code also
denies `unwrap`, `expect`, `panic`, unchecked indexing and unchecked arithmetic (`src/lib.rs`).
The git dependencies are fetched in their own image layer (`cargo fetch --locked`); every check
after it runs offline. A third job, `macos`, checks the QuickTime AAC copies with AVFoundation
(macOS, below).

## Fixtures

The pipeline tests read synthetic HEVC and H.264 sources made in CI only, inside Docker, by one script,
`tests/fixtures/make.sh`: ffmpeg's `testsrc2` (and `sine` for audio) encoded with libx265, libx264 (ffmpeg's
dependency, from the same snapshot; one thread, `cpu-independent`) and
ffmpeg's AAC encoder, from Debian 12 packages at a pinned snapshot (`ffmpeg` 7:5.1.3-1,
`libx265-199` 3.5-2+b1; the `fixture-tools` stage). x265 runs with no thread pool and one frame
thread, the muxers are bit-exact, and the AAC fixtures run with `-cpuflags 0` (ffmpeg's C code
on every CPU, since the AAC encoder is floating point), so the bytes are reproducible. The one
CPU dependence left is glibc libm's FMA or non-FMA `powf`/`exp2f`/`log2f`, picked at run time:
every GitHub-hosted x86-64 runner has FMA, so CI runs one variant. The Dolby Vision fixtures also
use dovi_tool 2.3.4 (MIT; the GitHub release `dovi_tool-2.3.4-<arch>-unknown-linux-musl.tar.gz`,
SHA-256 `1844258e13c26607b32224bf1fa82b595d3b35949f5467405fda560daad32b3f` for x86_64 and
`b4f22a7db56954efe4ed8d02276d0f991799e84602f3584711be6c9df950cb15` for aarch64; the `dovi-tool`
stage), the only download. vidgate-rs runs the same `make.sh` against the same `SHA256SUMS`, so
its fixture stage needs these exact versions too: the Debian packages above and dovi_tool 2.3.4.

| File | What | Expected |
|---|---|---|
| `m4.mov` | 1280x720 at 60, 2 s, 8-bit BT.709, B-frames, closed GOP of 60 | 60 frames, 640x360 at 30, level 2.1 |
| `m4a.mov` | the same, all intra | the same |
| `hdr.mov` | 640x360 at 30, 1 s, 10-bit HLG BT.2020, mastering display and light level SEI | 30 frames, MDCV and CLL metadata on every frame |
| `pq.mov` | 320x180 at 30, 3 frames, 10-bit PQ (transfer 16) BT.2020, no mastering display or light level | 3 frames, codes 9, 16, 9, no MDCV or CLL metadata |
| `unspec.mov` | 320x180 at 30, 3 frames, x265's default colour (unspecified) | 3 frames, codes 2, 2, 2 |
| `two_video.mov` | two video tracks | `VideoTrackCount` |
| `audio.mov` | video and PCM audio (`sowt`, not `mp4a`) | `AudioCodec("sample entry")` |
| `m4_full.mp4` | `m4.mov` at 4 s as MP4 with AAC stereo at 48 kHz and ffmpeg's default `udta`/`meta`, `moov` at the end | 120 frames as `m4.mov`; audio, `mp4a` entry and raw boxes byte for byte; two fragments, audio interleaved at the cut |
| `m4a_full.mp4` | the same at 2 s, all intra | 60 frames; the same, one fragment. With a second audio track made in the test (the AAC `trak` again as `apac` without an `esds`; synthetic, not a camera file), after the AAC track with a `tref` `fall` to it, and before it with the `fall` from it: both tracks' order, flags, entries, samples and `tref` byte for byte; a version 2 `apac` entry is refused |
| `aac_v1.mov` | 320x180 at 30, 1 s, all intra, with AAC stereo at 48 kHz (a tone of its own per channel); ffmpeg's MOV muxer writes a QuickTime `mp4a` of version 1 with the `esds` in a `wave` | 30 frames; the `mp4a` entry written as version 0 with the `esds` a direct child, built independently in the test; the audio samples and durations byte for byte; the edit as the source's |
| `aac6_v1.mov` | the same with 5.1 AAC | refused, `AudioCodec("chan")`: its `chan` bitmap 0x3F (L R C LFE Ls Rs) disagrees with the `esds` order (C L R Ls Rs LFE); also as a version 2 entry built in the test |
| `aac_late.mov` | `aac_v1.mov` at 45 frames, the audio 521.333 ms late: an empty edit of 500 ms, then media time 0 | the same; the copy keeps the source's edit list, the empty edit of 500 ms included, and the samples keep their times |
| `raw_v1.mov`, `raw6_v1.mov` | `aac_v1.mov` and `aac6_v1.mov` stream-copied to fragmented MOV | the macOS job's report only (below) |
| `tc.mov` | 320x180 at 30, 1 s, all intra, `-timecode 01:00:00:00`: ffmpeg's MOV muxer writes a `tmcd` track (a `tmcd` entry, `gmhd`) and a video `tref` of type `tmcd` | the copy has the same track ids, handlers and order, and the `tref` of every track, the `tmcd` `hdlr`, entry, media header, samples, durations, decode times and edits of the source; the same with the `tmcd` track retyped as a `meta` track with a `mebx` entry. Refused: a `meta` track with a `mett` entry, a `tmcd` track with a `tc64` entry, a track of handler `text` (`TrackType`); the video `tref` naming track 99 (`Container`). `aac_v1.mov` with a rate-2 audio edit is `EditListRate` |
| `m4_8s.mov` | `m4.mov` at 8 s (480 frames) | peak heap within 10% of `m4.mov`'s; 4 fragments; at a rate cap of 1,000 bytes a second, `RateCap` with no body written and less than half the source read; `depth1_key_boundaries_and_level` |
| `tapt.mov` | 640x360 at 30, 3 frames, 4:3 pixels, so ffmpeg's MOV muxer writes a `tapt` | at a cap of 180, the `tapt` scaled to 320x180; `hevc_sample_aspect_ratio`: copies, but without its `pasp`, with one of 1:1, or with a 3:2 SPS in band, `SampleEntryBox` |
| `hdr_boxes.mov` | `hdr.mov` at 3 frames with Display P3 mastering display SEI, and the same values in the `hvc1` entry's `mdcv` and `clli` (below) | 3 frames; the copy's `mdcv` and `clli` equal the source's |
| `bt601_625.mov` | 320x180 at 30, 3 frames, 8-bit BT.601 625-line (primaries 5, transfer 6, matrix 5) | 3 frames, codes 5, 6, 5 |
| `bt601_525.mov` | the same, BT.601 525-line (6, 6, 6) | 3 frames, codes 6, 6, 6 |
| `pq_sei.mov` | 320x180 at 30, 3 frames, 10-bit PQ BT.2020, BT.2020 1000/0.005 cd/m2 mastering display and light level 1000/400 SEI, no entry boxes | 3 frames, MDCV and CLL metadata on every frame |
| `pq_boxes.mov` | `pq_sei.mov` with the same values in the entry's `mdcv` and `clli` | the same; the copy's `mdcv` and `clli` equal the source's |
| `pq_mdcv_differ.mov` | `pq_sei.mov` with an `mdcv` whose minimum luminance is 51 (SEI: 50) and an equal `clli` | `Colour` |
| `pq_boxes_differ.mov` | `pq_sei.mov` with a `clli` whose MaxFALL is 401 (SEI: 400) | `Colour` |
| `dv84.mp4` | Dolby Vision 8.4: 256x144 at 24, 48 frames, 10-bit HLG BT.2020 (codes 9, 18, 9), closed GOP of 24, no B-frames, one RPU (NAL 62) per frame from dovi_tool `generate` (dovi-rs `p84.json`: L5 0/0/40/40, L6, four shots of L1, L2 and L8 and two frame edits) and `inject-rpu`; MP4 with an `hvc1` entry, `hvcC` and `dvvC` 8.4 (below) | `dolby_vision_84_copy`, `depth1_dolby_vision`, `dolby_vision_refused` (mutated) |
| `dv84_720.mp4` | `dv84.mp4`'s recipe at 1280x720 | `dolby_vision_scaled` |
| `dv84_60.mp4` | `dv84.mp4`'s recipe at 60 (0.8 s, 256x144), the third shot starting at frame 31, which the copy drops | `dolby_vision_decimated` |
| `dv84_b.mp4` | `dv84.mp4`'s recipe at 640x360 with B-frames (x265 `bframes=3:b-adapt=0`); the presentation times come from the same encode muxed to MOV, put on the raw stream by the `setts` bitstream filter | `dolby_vision_b_frames` |
| `dv81.mp4` | `dv84.mp4`'s stream with a `dvvC` of 8.1 (compatibility id 1) | `dolby_vision_refused` |
| `dv84_hev1.mp4` | `dv84.mp4` in a `hev1` entry | `dolby_vision_refused` |
| `dv84_nal63.mp4` | `dv84.mp4` with a NAL unit of type 63 (`7E 01 80`) in the last sample | `dolby_vision_refused` |
| `dv84_8bit.mp4` | `dv84.mp4`'s recipe with an 8-bit (Main) base layer, same RPUs and `dvvC` 8.4 | `dolby_vision_refused` |
| `h264_full.mp4` | `m4_full.mp4` with H.264: 1280x720 at 60, 4 s, B-frames, AAC stereo, `avc1` in MP4 | `h264_b_frames_with_audio`: 120 frames, two fragments, audio and raw boxes byte for byte |
| `h264_slices.mov` | 320x180 at 30, 3 frames, two slices a picture, cropped from 192 coded rows | 3 frames, codes 1, 1, 1; also with its second picture's second slice removed (`Malformed`), and with the other codec's record or a `dvvC` added to the entry (`SampleEntryBox`, `DolbyVision`) |
| `h264_rot.mov` | `h264_slices.mov` with a `tkhd` matrix of 90 degrees | the copy keeps the matrix |
| `h264_hi10.mov` | High 10 | `ChromaOrDepth` |
| `h264_i.mov` | interlaced (MBAFF) | `Codec`; also with the SPS of `h264_slices.mov` before its own in the `avcC`, so only its pictures show it |
| `h264_gap.mov` | 320x180 at 30, 3 frames, closed GOP, decode order I P B | copies; with its P sample taken out of the media data and sample tables, `Malformed("frame_num gap")` |
| `h264_open.mov` | 320x180 at 30, 8 frames, open GOPs of 4 with B-frames | copies; cut at its second I picture, `Codec` |
| `h264_sar.mov` | 320x180 at 30, 3 frames, sample aspect ratio 4:3 in the VUI and `pasp` | the copy keeps `pasp`; without it, or with one of 1:1, `SampleEntryBox` |

ffmpeg 5.1.3's MOV muxer writes `mdcv` and `clli` only from the input stream's side data, and
no encoder sets it. So `hdr_boxes.mov` and the `pq_boxes` files are muxed twice: the x265 output with a top-level `mdcv`
and `clli` appended after its `moov` (printed by the script; ffmpeg's MOV demuxer reads them into
the stream's side data wherever they are), then a stream copy, which writes them into the entry.
The Dolby Vision fixtures use the same method for `dvvC`: dovi_tool's output (raw HEVC) is muxed
to MOV, a top-level 32-byte `dvvC` is appended (version 1.0, profile 8, level 1, RPU and BL
flags set, the compatibility id in the next byte's high nibble, the rest zero), and a stream copy
to MP4 with `-strict unofficial` (ffmpeg 5.1.3 writes `dvcC`/`dvvC` only in MP4 mode at
`unofficial` or below) puts it in the entry after the `hvcC`. The script checks each of them: the
file contains `dvvC`, and ffprobe shows the expected entry type (`hvc1` or `hev1`) and the
configuration record (1.0, profile 8, level 1, RPU 1, EL 0, BL 1, compatibility id 4, or 1 for
`dv81.mp4`). It also checks that `dv84_nal63.mp4` holds the length-prefixed NAL 63 unit and that
`dv84_8bit.mp4` is Main with `yuv420p`. The raw stream
keeps x265's repeated VPS, SPS and PPS before each IDR in the samples, as well as in the `hvcC`.
This is a known departure from `hvc1`, which keeps parameter sets out of the samples.

The script prints the SHA-256 of every file and checks them against `tests/fixtures/SHA256SUMS`.
A mismatch fails the job. A file with no entry fails it too, with the computed sums printed: when
the recipe or the pinned packages change on purpose, copy those lines into `SHA256SUMS`.

The `pipeline` stage builds with the `fixtures` feature (the `[[test]]` needs it, so a plain
`cargo test` skips it) and runs `tests/pipeline.rs` in release with `VIDCOPY_FIXTURES` set. The
tests run in parallel, except that a test that reads the peak heap (a counting global allocator)
runs alone. The checks stay
structural (vidgate-rs is the real gate): the copy parses back with isobmff, fragmented, with as
many tracks as the source and one `av01` track; its sample count is the kept count of
`rate::plan` over the source; `dts[i] - dts[0]` equals the kept `pts[i] - pts[0]`, `cto` 0;
the first sample of the copy and of every fragment is sync; a sync sample has the flags
`0x0240_0000`, any other `0x0141_0000` (`sample_is_depended_on` 1 for both); `seq_level_idx` 1;
every sample decodes with av1 to one 640x360 frame, a key frame exactly when the sample is sync;
a sync sample starts with the sequence header of the `av1C`, and no other sample has one; an
inter frame refreshes at least one reference slot; the user data unregistered SEI is present as
private metadata (type 6); the HDR copy has the MDCV and CLL bytes on every frame. The colour
fixtures (`unspec.mov`, `bt601_625.mov`, `bt601_525.mov`, `pq.mov`) copy at 320x180, level 2.0,
with the source codes in the AV1 frames and the `nclx` `colr` and no MDCV or CLL; `pq_sei.mov`
and `pq_boxes.mov` carry the HDR10 MDCV and CLL bytes on every frame, and `pq_boxes.mov` keeps
its `mdcv` and `clli`. For `m4_full.mp4` and
`m4a_full.mp4`: the audio samples (bytes and durations) and the `mp4a` entry equal the source's;
the audio edit list equals the source's one edit, its length included;
the `udta`, `uuid` and `meta` boxes of every level equal the source's (ffmpeg's `moov` `udta`
must be there); after `sidx` the file is `moof`/`mdat` pairs, one `sidx` reference each (its
size the pair's, `starts_with_SAP` 1, `SAP_type` 1); an audio sample in a fragment decodes
before the source `pts` of the next fragment's first video sample and not before that of its
own fragment's (the first fragment's lower bound and the last's upper bound left open). The
`tapt.mov` copy's `clef`, `prof` and
`enof` are the source's scaled half up to 320x180. The `hdr_boxes.mov` source entry has the
recipe's `mdcv` and `clli` bytes, and the copy's entry the same. The `m4a_full.mp4` audio `sgpd`
(ffmpeg's AAC `roll` group) renamed in place to each of `sdtp`, `padb`, `stdp`, `subs`, `stps`,
`stsh`, `saiz` and `saio` is `SampleTable`. The `m4a.mov` entry's `nclc` `colr` with its
primaries, transfer or matrix set to 9 is `Colour`, its width or height 2 larger is
`SampleEntryBox`, and its `hvcC` (x265 Main Intra: `general_profile_idc` 4, flag[4]) with
compatibility flag 3 set, `general_profile_idc` 1, or the intra constraint flag clear (the SPS
unchanged) is `SampleEntryBox`; the `m4a_full.mp4` `nclx` `colr` with the full-range bit
set is `Colour`.
Suffix picture hash SEIs added to `unspec.mov` (`hash_*`, `hashes_*`, `two_hash_*`,
`reserved_hash_*`) are `Sei` for each rule of [pipeline.md](pipeline.md), and the same stream
without the defect copies: two CRC values on one picture, a CRC before the first slice or after an
end of sequence, a CRC of 5 or 2 bytes, and `hash_type` 3. Hashes of all three types with a
repeat, a hash in the `hvcC`, and a hash after 40,000 empty messages on its picture (over 1 MiB
as hevc counts them) copy. More than 1 MiB of SEI NAL units on a picture is `Sei`.
The `unspec.mov` video entry with 4 zero bytes after its last child (Apple's QuickTime
terminator) copies; with `00 00 00 01`, or 1, 3, 5 or 7 zero bytes, it is `SampleEntryBox`.
Cancel set when the copy seeks to the third video sample of `m4_full.mp4` is `Cancelled`. The peak heap of the `m4.mov` and `m4_8s.mov`
copies (body to a buffer reserved up front) is within 10%, and the 8 s copy has 4 fragments.
A copy of `m4_8s.mov` through `encode_av1_with` (a `fixtures`-feature function, hidden from
the docs, that sets the speed and the rate cap, or no rate cap, for data runs) with the rate cap
at 1,000 bytes a second is `Unsupported(RateCap)` and stops
early: nothing is written to the body (the writer is made only when the first frame passes, and
it writes a fragment only at a cut, the first at 2 s, or at the end), and a reader counting the
bytes the copy reads shows less than half the source read (a whole copy reads every sample).
`encode_av1_with` at `Speed::Fast` with no cap gives the same copy of
`m4_8s.mov` as `encode_av1_unchecked`, and with a cap of 1,000 bytes a second is
`Unsupported(RateCap)`. With no cap it also skips the byte check of `cap.rs`, so a copy over the
level's bitrate runs to the end, up to the writer's 32 MiB share for one 2 s fragment (67 to 130
Mbit/s, then `LimitExceeded`). No fixture is over the level's bitrate, so no test covers that part.
Four 2184x1080 10-bit frames of noise (about the largest default copy), each shifted one chroma
sample from the last, encode through av1's `VideoEncoder` (`Speed::Fast`, `q` 75, 8 threads,
key interval 60, without the copy's rate cap): a key frame, two inter frames and a key frame
forced while the references are held, inside the 160 MiB encode share; the test prints
`2184x1080 video encode: peak heap <B> B, samples [<B>, ...] B`. A copy of `unspec.mov` at gate
retry 1 and 2 has every frame's `base_q_idx` at `q - 15r`, 15 or 30 below it, and at least one
at `q - 15r`.
`encode_av1_depth` (a `fixtures`-feature function, hidden from the docs, that sets the frame
hierarchy depth; the copy's own depth is 0) runs the depth 1 tests: `depth1_dolby_vision`
(`dv84.mp4`, 48 frames, the last inter frame coded alone at the end flush, each frame's T.35 in
the unit that shows it, equal to the depth 0 copy's; kept as `dv84_h1.av1.mp4`, which
`.github/ci/dovi.sh` checks again with FFmpeg and libdav1d: one Dolby Vision block per frame,
equal to the source's) and `depth1_key_boundaries_and_level` (`m4_8s.mov`, 240 frames, 4
fragments, `av1C` `seq_level_idx` 4, level 3.0; kept as `m4_8s_h1.av1.mp4`). Both go
through `check_depth1`: one sample per kept frame at its source time, a key frame at every
fragment start, each sample a
key frame (`0x0240_0000`), a group of a hidden and a shown frame (`0x0141_0000`) followed by
its `show_existing_frame` unit (`0x0181_0000`), or one shown inter frame (`0x0141_0000`); one
shown frame per sample; the frames decoded (`show_existing_frame` excluded) equal the kept
frames. The `pipeline.rs` unit test `levels_at_depth` pins the levels at depth 0 and 1
(1080p30 8 and 9, 1080p60 9 and 9, 640x360 at 30: 1 and 4) and the 12 Mbps cap of level 8; the
`cap.rs` test `decoded_frames_scale_the_ratio_bound` the rule 3 bound for 2 and 0 decoded frames.
The Dolby Vision copies (`dolby_vision_*`) read each source sample's RPU NAL unit with isobmff and
dovi-rs, apply the same scene-cut move and L5 scaling by hand, and check every kept frame's last
metadata OBU: one type 4 per frame, equal to the expected T.35 bytes, and unwrapped equal to the
expected RPU. `dv84.mp4` copies at 256x144 (48 frames, 10-bit, transfer 18, L5 0/0/40/40);
`dv84_60.mp4` decimates to 24 frames and moves one scene cut (frame 31's, to frame 32);
`dv84_720.mp4` scales to 640x360 with L5 0/0/20/20; `dv84_b.mp4` copies as `dv84.mp4`, its
source RPUs, read in presentation order, the same. Each copy's `av01` entry holds `av1C` then the level 1 `dvvC`.
`dv81.mp4`, `dv84_nal63.mp4` and `dv84_8bit.mp4` are `DolbyVisionProfile`, `dv84_hev1.mp4` is
`DolbyVision`; `dv84.mp4` with its `dvvC` changed (`dv_md_compression` 1, the Dolby Vision 2 flag,
version 0, the box renamed `dvcC`) or a second record is `DolbyVisionProfile`, and with the RPU
of sample index 5 changed (NAL header `60`, second byte `02`, last byte `81`) `DolbyVisionRpu`.
More fixture checks follow. A 147 prefix SEI added to the second sample of `unspec.mov` makes
that picture a key frame, and every frame from it on carries the private metadata.
`m4_8s.mov` retimed to 50 fps (kept at 25) has 240 frames in 5 fragments, a key frame exactly
every 50 frames. `unspec.mov` cut to its first sample copies to one key frame at level 2.0.
The pre-check inputs (pipeline.md, Pre-check; `pre_check_inputs`): for `pq.mov` (10-bit, every
frame kept) and `m4_8s.mov` retimed to 50 fps (8-bit, kept at 25), `Copied::pre` has the sum of
the source's video sample sizes, the copy's width x height x its sample count, and the source's
bit depth; the sample count equals the rate plan's kept frames, counted apart from the pipeline.
The keep-original rule (pipeline.md, Keep the original): the structure tests read their copies
through `encode_av1_unchecked` (a `fixtures`-feature function, hidden from the docs, that skips the
check), because a small source's copy can save less than 20%; the `copy()` helper
also checks that the reported `bytes` equal the head plus the body written. For `aac_v1.mov`
and `aac_late.mov` the test prints the unchecked copy's and the source's sizes and
`keep the original: <bool>`; `encode_av1` must give `KeepOriginal` with those counts when the
copy is more than 80% of the source, and the same copy otherwise. The QuickTime entry, sample
and edit checks and the macOS job's copies come from the unchecked call. `m4a.mov` through
`encode_av1` copies, with `bytes` equal to the stored length and at most 80% of the source.
The negative fixtures give their codes, and a `max_alloc` below 768 MiB is `LimitExceeded`
with nothing written. For every copy the structure checks read, every frame's `base_q_idx`
(read from the frame header) must be that of `q`, `q - 15` or `q - 30` at `q` 75, the default
(av1's map `255 - (255 - k) * q / 85`, `k` 45 at 8 bits and 51 at 10: 70, 107, 144 and 75,
111, 147), and the test prints one line per copy:
`copy <fixture>: bytes <copy bytes> source <source bytes> lowered <frames below q> ratecap 0`.
A copy refused with `Unsupported(RateCap)` prints the same line with `bytes 0`, `lowered 0`
and `ratecap 1`, then fails.

## macOS

The `macos` job (GitHub-hosted `macos-26`, after `pipeline`) reads the QuickTime AAC copies with
AVFoundation (`tests/macos/check.swift`, built with `swiftc`). The `pipeline` job uploads the AAC
sources and every copy written (`VIDCOPY_OUT`) as the artifact `macos-files`. For `m4a_full` (the
control, an ISO source), `aac_v1` and `aac_late`, the copy must have one
audio track with the source's channels at 48 kHz, and `AVAssetReader` decodes source and copy to
32-bit float PCM (stereo or `MPEG_5_1_D`, each buffer placed by its output time). From the first
frame that is not silent (a reader can fill an empty edit with silence), the PCM must be the same
at the same time to the same end, at the same distance from the first video sample. Both are read
to the same explicit layout, so a channel order difference is a speaker difference: the copy
must play every sound on the speaker the source plays it on, as macOS plays the source today.
In the AAC fixtures every channel has its own tone, so a failure names the tone on each speaker
(Goertzel).
`sw_vers`, `afinfo` of the AAC sources, the copies and the raw files, and how AVFoundation reads
the raw files (`raw_v1.mp4`, `raw6_v1.mp4`, `raw6_v2.mp4`: a QuickTime entry kept under an ISO
brand) are information only.

## Quality

The `pipeline` job ends with the `quality` stage: `tests/fixtures/score.sh` scores the m4a copy
(`m4a.av1.mp4`; every copy the pipeline tests check, the `tapt.mov` copy at a cap of 180 included, is written to `$VIDCOPY_OUT` as `<stem>.av1.mp4`) against its source with SSIMULACRA2 (libjxl
v0.11.2, built in the `ssimulacra2` stage). The copy is decoded with ffmpeg's libdav1d; the
source's even frames (the ones the copy keeps, 60 of each) are scaled to 640x360 with zscale
Lanczos-3 (yuvscale's filter); both go to RGB by the same zscale call (BT.709, limited range).
The job log shows one score per frame and `m4a ssimulacra2: min=X p1=Y mean=Z frames=N` (`p1`
the value at index `floor(0.01 * (N - 1))` of the sorted scores, so the minimum at 60 frames).
The proposed floors are a minimum frame of at least 60 and `p1` at least 70. The measurement is
information only: no score fails the job, only a measurement that cannot run.

## Unit tests

| Test | Where | What |
|---|---|---|
| `e1_e3_touching_windows` ... `e13_e16_vfr_and_edges` | `src/rate.rs` | every golden row of [rate.md](rate.md) (E1-E16 with E5b, E6b, E13b), expected values copied |
| `target_table` | `src/rate.rs` | the divisor table, and every-`d`-th on an exact 64-frame grid at `ts` 90000 |
| `small_clips_and_the_kept_count_bound` | `src/rate.rs` | 3 frames at 50 fps stay `AtMost30`; 5 frames at 100 fps floored at `ts` 9973 keep 0 and 3; a 60 fps grid one tick short keeps the 1001 even frames |
| `minimum_gap_examples` | `src/rate.rs` | the candidate-order example and a run of short gaps at the source timing |
| `s_max_cap` | `src/rate.rs` | 302 frames 1 tick apart: `s_max` 301 with the full frame rate, at most 60 without |
| `per_gap_half_frame_edges` | `src/rate.rs` | 60 fps at `ts` 600: gaps of exactly half and one and a half frames (5, 15) fail; 6, 14 and 16 pass |
| `window_edges_and_tie_points` | `src/rate.rs` | for 48, 60, 120 and 240: the upper edge of the `m` window, the lower edge of the `/1001` window, each one tick outside, and the tie point `2000m/2001` and one tick off it |
| `clock_drift` | `src/rate.rs` | `m` and `1000m/1001` grids drifted by -6, -5, -4, 4, 5 and 6 per 10000 |
| `errors` | `src/rate.rs` | `ts = 0` first (for `N` = 0, 1, 2, 5), `N = 0`, `pts` just outside `i64`, `pts` at both `i64` limits with `ts = u32::MAX` |
| `reorder_window` | `src/rate.rs` | B-pyramids of 1-16 levels sort correctly and plan as their sorted input; 17 levels, and one frame 17 late, are `Timing`; 16 late passes |
| `properties` | `src/rate.rs` | 600 generated cases (below) |
| `exact_grids_keep_every_dth` | `src/rate.rs` | every standard rate above 30 at every timescale, floored and rounded half up, 2001 frames: when classed as the grid rate, frames `j < N-1` are kept exactly when `d` divides `j` |
| `golden`, `reordered_end`, `errors` | `src/timing.rs` | the `timing::end` table, a B-pyramid ending exactly on its last `pts` (and one tick short), error order |
| `size_vectors`, `size_errors`, `size_never_grows` | `src/scale.rs` | the size vectors, bad caps and sizes, and every size up to 80x80 at three caps: even and never larger |
| `siting_table` | `src/scale.rs` | every H.273 value, unspecified and out of range |
| `m4_ratio_vector` | `src/cap.rs` | the M4 frame-0 vector of [cap.md](cap.md): `B` 261,360 passes, 261,361 is `RateCap` |
| `window_375000` | `src/cap.rs` | 3 Mbps: a window of exactly 375,000 bytes passes, 375,001 fails and is not added (75,000 then passes, the sum 375,000); a sample at exactly `p(f) - ts` is outside, one tick later inside |
| `window_187500` | `src/cap.rs` | AV1 2.0, 1.5 Mbps (`cap_kbps` 1500): a window of exactly 187,500 bytes passes, 187,501 fails |
| `single_frame` | `src/cap.rs` | no gap: only `5U >= 4B` (`B` 540,000 passes, 540,001 fails); the same frame with a gap fails |
| `errors` | `src/cap.rs` | `ts = 0`, a repeated or decreasing `pts`, a 302nd frame in one second (`Timing`) |
| `av1_levels` | `src/cap.rs` | every row of the level table in [pipeline.md](pipeline.md); reserved indices and 5.0 and above are `LevelLimit`; the display rates of the design rows (640x360 at 30 and 60, 1080p at 60) fit their levels |
| `mdcv_vector` | `src/sei.rs` | the BT.2020 and Display P3 1000/0.005 cd/m2 vectors of [pipeline.md](pipeline.md), each value worked by hand |
| `mdcv_edges` | `src/sei.rs` | the largest chromaticity (49999) and minimum luminance (2,621,439,999) that fit, one more (and `u32::MAX`) is `Unsupported(Sei)`; the largest maximum luminance; 23 and 25 bytes; rounding up and down |
| `table` | `src/sei.rs` | dropped types give nothing; 5, 136, 147, 148 as private type 6 bytes; CLL byte for byte; T.35, frame packing and other types are `Sei`; the Dolby Vision T.35 prefix is `DolbyVision`; wrong CLL and MDCV sizes; the changed flag is set by 147, 148 and a new CLL, not by 5, 136 or the same CLL again |
| `persisting_state_and_order` | `src/sei.rs` | MDCV, CLL, private order; a CLL on a dropped picture is carried on the next kept one and its UDU is not, and that picture reports the change; an error leaves the state unchanged |
| `isobmff_mapping`, `hevc_mapping`, `h264_mapping`, `av1_mapping`, `yuvscale_mapping` | `src/error.rs` | the error tables of [pipeline.md](pipeline.md), av1's `RateCap` as `Unsupported(RateCap)`; every audio sample table isobmff refuses, and a `traf` `sgpd` or `sbgp`, is `SampleTable` |
| `keep_check_boundaries`, `keep_original_display` | `src/error.rs` | `keep_check`: exactly 80% (80 of 100, 800,000 of 1,000,000) and below it (80 of 101) pass and one byte more is `KeepOriginal(Measured, ..)`; 0 source bytes passes only an empty copy; `u64::MAX` in either place and at exactly 80% of it does not overflow; the Display text is codes and counts |
| `budget_edge`, `thread_split` | `src/pipeline.rs` | the shares sum to 768 MiB, one byte less is `LimitExceeded`; the decode and encode thread split from 0 to 64 threads |
| `params_range` | `src/pipeline.rs` | `q` 101 and `r` 3 are `Invalid("params")`; `q` 100 with `r` 2 passes the check |
| `colr_against_vui` | `src/pipeline.rs` | an `nclx` or `nclc` `colr` equal to the VUI passes, one code off fails; the `nclx` range bit must equal `video_full_range_flag`, `nclc` has none; no `colr` passes |
| `colour_allow_list` | `src/pipeline.rs` | every H.273 value of each field (the other two at 1) against the allowed sets; BT.601 625 and 525, 2/2/2, HDR10 and HLG pass; BT.470 M, SMPTE 240M, linear and ICtCp fail |
| `hdr_boxes_against_sei` | `src/pipeline.rs` | `box_payload` after an 8-byte and a 16-byte (`largesize`) header and of a short box; MDCV and CLL SEI equal to the boxes pass, either one byte off is `Colour`, no box accepts any value |
| `profile_annex_a3` | `src/pipeline.rs` | SPS values only: `general_profile_idc` 1 and 2 pass; 4 with compatibility flag 1 or 2 passes; 4 alone, 3 alone, and 4 with only flags 0, 3 and 4 and no constraint flags are `ChromaOrDepth`; idc 4 or flag[4] with the x265 Main Intra constraint flags passes, as does that row with `max_8bit` (Main 10 Intra) or `lower_bit_rate` clear; the Main 12 Intra row, or the row with `intra` clear, is `ChromaOrDepth` |
| `hvcc_profile_against_sps` | `src/pipeline.rs` | `hvcC` bytes 1..13 equal to the SPS's pass; a profile space, tier flag, `general_profile_idc`, compatibility, constraint or level byte that differs, or a record shorter than 13 bytes, is `SampleEntryBox` |
| `tkhd_and_clap_scaling` | `src/pipeline.rs` | 16.16 sizes scaled half up; `clap` scaled exactly and reduced; overflow is `ApertureBox` |
| `fragment_cuts` | `src/pipeline.rs` | cuts every 2 s counted from the first kept `pts`, a negative one included; an audio decode time before a video `pts` across timescales, equal is not before |
| `meta_iloc_file_offsets` | `src/pipeline.rs` | a top-level `meta` whose `iloc` (version 1) has an extent of construction method 0 is `Container`; method 1, and a top-level `udta`, pass the raw-box rules (the 40-sample test file appended with the box) |
| `frame_budget` | `src/pipeline.rs` | 4K 10-bit to 1080p and 4096x2176 to the same size (10-bit not scaled, 8-bit scaled) fit the frame share with an 8 MiB sample, 10-bit 4096x2176 also with a Dolby Vision source; a sample alone over it is `LimitExceeded`; a 96 MiB sample fits without Dolby Vision and not with it |
| `dv_cap` | `src/cap.rs` | `Level::with_dv`: AV1 5.0 with 20 Mbps caps at 20,000 kbps, the other fields unchanged; a cap already lower, and `u32::MAX` Mbps, change nothing |
| `config_records` | `src/dolby.rs` | the 8.4 record passes in `dvvC`; in `dvcC`, compatibility id 1, `dv_md_compression` 1, the Dolby Vision 2 flag, version 0, an enhancement layer, a 33-byte box and a `largesize` box are `DolbyVisionProfile`; cancel is `Cancelled` |
| `base_layer` | `src/dolby.rs` | 10-bit with codes 9, 18, 9 passes; another depth or code is `DolbyVisionProfile` |
| `dv_levels` | `src/dolby.rs` | the level and main-tier rate at 24, 30, just over 30 and 60 frames a second, one frame, a gap past `u32::MAX`; wider than 3840 and a zero gap are `LevelLimit` |
| `dvvc_bytes` | `src/dolby.rs` | the whole 32-byte level 1 box, the level 9 and level 4 bytes; cancel is `Cancelled` |
| `rpu_nals` | `src/dolby.rs` | without a record, NAL 62 or 63 is `DolbyVision`; with one, 63 is `DolbyVisionProfile`, none or two 62 are `DolbyVisionRpu`; a bad length stops the walk; a `7D 01 19` unit (type 62 of another layer) is returned and `take` refuses it as `DolbyVisionRpu` |
| `take_rules` | `src/dolby.rs` | a profile 8 RPU passes; a full-range mismatch, more than one partition, a scene flag above 1, a bad header or terminator are `DolbyVisionRpu`; reuse of the previous RPU is `DolbyVisionRpuRef`; profile 5 is `DolbyVisionProfile`; a NAL unit over 64 KiB and a body of 513 bytes are `DolbyVisionRpuSize`, 512 bytes and trailing zeros pass |
| `carry_cap` | `src/dolby.rs` | 32 held RPUs pass, the 33rd is `LimitExceeded`, one more passes once a frame leaves |
| `carry_rewrite` | `src/dolby.rs` | kept frames carry the source RPU's T.35 bytes (trailing zeros gone, L5 kept); a cut on a dropped frame moves to the next kept one; moved onto a frame without DM data is `DolbyVisionRpu`; 64x48 to 32x24 halves L5 |
| `attach_size` | `src/dolby.rs` | a 512-byte body attaches, 513 is `DolbyVisionRpuSize` |
| `t35_vector` | `src/dolby.rs` | a 20-byte T.35 payload worked by hand (the same vector as vidgate-rs) |
| `dovi_errors` | `src/dolby.rs` | the dovi-rs error table of [pipeline.md](pipeline.md), for the record and for an RPU |
| `scale_budget` | `src/pipeline.rs` | 4096x2176 10-bit to the same size with the chroma siting changed on both axes fits the scale share (it needs 4,519,216 bytes); flat planes stay flat |
| `shared_interleave` | `src/pipeline.rs` | two walks and sample reads on one shared reader match separate readers (a 40-sample fragmented file from the isobmff writer) |
| `timeline_matches_plan` | `src/pipeline.rs` | the walk C keep or drop timeline equals `rate::plan` |
| `output_order_by_decode_number` | `src/pipeline.rs` | two samples at the same presentation time come in decode order with their decode numbers; pictures tagged in that order pair, the pair swapped is `Timing("timing: output order")` |
| `mp4a_esds_rules` | `src/pipeline.rs` | an AAC-LC `esds` passes, also after another child, of size 0, with a 4-byte descriptor size, and another object type without `DecoderSpecificInfo`; no `esds`, a child before it that is not a whole box, no tag 3, 4 or 5, a size of 5 bytes or cut off, and a size past its parent fail; each ES flag with its bytes passes and without them fails; the object type escape (31) needs its second byte |

## Generated cases

A fixed-seed `xorshift64` in the test module (no generator crate). Timescales 600, 1000, 6000,
24000, 30000, 60000, 90000, 9973 and `u32::MAX`; `n` from 1, 2, 3, 4, 5, 64 and 300 (the drops family draws from `4n` grid points, so up to about 1200 frames). Families:
CFR at each standard rate (floored or rounded half up), jitter below half a nominal frame, random
drops, VFR mixes of 1/120, 1/60, 1/30 and 1/24 s, two-gap bursts, and short gaps with duplicates;
each shifted by a random multiple of `ts`. For each case:

- the streamed class equals a two-pass version of the definitions (pairwise at-most-30 test, then
  window, tie and per-gap test), so the at-most-30 test always decides first;
- with the full frame rate every frame is kept and `short_gap` is 0;
- frame 0 is kept; kept frames are at least 1/60 s apart; `g_min` and `s_max` equal brute-force
  values; `s_max <= 60`;
- without a target, the kept set equals the source-timing loop;
- with a target, the kept-count bounds hold, computed from the test's own keys;
- shifting every `pts`, and scaling `ts` and `pts` by 7, changes nothing (`g_min` scales);
- any decode order made of reversed blocks of up to 17 frames gives the same plan.

## Fuzzing (`tests/fuzz`, `fuzz.yml`)

A cargo-fuzz crate, the only place that depends on `libfuzzer-sys`. Each target checks that the
call returns: no panic, no hang (`-timeout=60`), no allocation above `-malloc_limit_mb=512`.

| Target | Calls |
|---|---|
| `encode` | `encode_av1` on the input as the source file, under the smallest `Limits` it accepts, short side 64 |
| `rules` | `rate::plan`, `timing::end`, `scale::size`, `scale::siting`, `cap::ByteCap` |

`.github/workflows/fuzz-run.yml` runs 120 s per target from a `/ci` comment (300 s for `encode`);
`fuzz.yml` calls it for 600 s weekly (and on dispatch, `max_total_time`). Seeds are made in the `fuzz` stage of
`.github/ci/Dockerfile`; the grown corpus is kept in the Actions cache, minimised after a passing
run of `fuzz.yml` on `main`, and crashing inputs are uploaded as artifacts. The job summary gives the time the
corpus took to run once, with a warning from half of the run's time. A failed scheduled run opens
an issue. Fuzzing runs in CI only.
