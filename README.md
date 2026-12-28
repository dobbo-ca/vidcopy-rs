# vidcopy-rs

Viewer copies of phone videos, in pure Rust. MIT licensed.

A copy is a smaller, browser-playable rendition of a source video: at most 30 frames per second
by default, short side at most 1080, every kept frame at its source presentation time. The
pipeline reads the source with isobmff-rs, decodes with hevc-rs or h264-rs, scales with yuvscale-rs and
encodes with av1-rs. A separately written verifier, vidgate-rs, will check every copy against its
source.

Status: first release in progress. `encode_av1` copies an HEVC or H.264 (`avc1`, 8-bit progressive) source with one video track to
AV1, with its AAC (`mp4a`) and Apple Positional Audio (`apac`) audio, timed metadata (`mebx`) and time code (`tmcd`) tracks copied sample for sample, the `tref` of every track and its raw metadata boxes
(`udta`, `meta`, `uuid`) byte for byte and its `tapt` scaled. Other tracks and codecs, raw boxes isobmff cannot place, other top-level, `moov` or audio-track boxes and `iloc` file
offsets fail closed with an `Unsupported` code (docs/pipeline.md, Probe); the boxes inside the
video track that the re-encode rebuilds are not carried over. The video is coded with key and
inter frames by av1-rs's video encoder (its `unstable-video` feature): a key frame at least every
60 frames (one fragment's frames for a 50 to 60 fps copy), at the start of every 2 s fragment and after any change of a persisting HDR or
private SEI message; the encoder's rate cap holds each second within the AV1 level's bitrate,
lowering a frame's quality by 15 or 30 when it must. Key frames are sync samples; inter frames
are marked as depending on earlier ones (docs/pipeline.md). The pipeline crates are git
dependencies pinned by rev:

| Module | What |
|---|---|
| `rate` | frame-rate class, target rate and kept frames; `rate::plan` and its O(1)-memory streaming core |
| `timing` | `timing::end`: the end of the source, where the copy's last frame ends |
| `scale` | `scale::size`: the copy's luma size; `scale::siting`: its chroma siting |
| `cap` | `cap::ByteCap`: the check of the AV1 copy's compressed-size bound and bitrate cap after each frame (the encoder's own rate cap holds the bitrate); `cap::Level::av1`: the AV1 level table |
| `sei` | `sei::State`: HEVC and H.264 SEI messages to AV1 metadata OBUs |
| `encode_av1` | the AV1 copy: demux, HEVC or H.264 decode, keep or drop, scale, AV1 encode, fragmented MP4 |
| root | `Params`, `Limits`, `Head`, `Copied` and `Error`, with each pipeline crate's errors mapped to its codes; `keep_check`: a copy that saves less than 20% of the source's bytes is `Error::KeepOriginal` (docs/pipeline.md, Keep the original); `Pre`: the log-only pre-check inputs of every copy (Pre-check) |

The rules are specified in [docs/rate.md](docs/rate.md), [docs/cap.md](docs/cap.md) and
[docs/pipeline.md](docs/pipeline.md); the tests are listed in [docs/testing.md](docs/testing.md).

All rate and timing arithmetic is exact integer arithmetic in `i128`; there are no floats. No
call panics: every failure is an `Error` with a code and no file data.

Budgets: one copy needs `Limits::max_alloc` of at least 768 MiB, split as demux 64, video decode
352, scale 32, frame buffers 128, AV1 encode 160 and mux 32 MiB; a smaller value is
`LimitExceeded` before anything is read. The peak does not grow with the length of the source
(the pipeline tests compare a 2 s and an 8 s copy). A quarter of `max_threads` (at least 1)
decode and scale, up to 8 of the rest encode; with `max_threads` above 1 the encoder runs on its
own thread beside them.

Licence: this crate is MIT. It depends on isobmff-rs, hevc-rs, h264-rs and av1-rs (Apache-2.0),
yuvscale-rs (MIT) and rayon (MIT or Apache-2.0); the crate is not published (`publish = false`),
and a binary that ships it carries those licences' notices.
