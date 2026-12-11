# vidcopy-rs

Viewer copies of phone videos, in pure Rust. MIT licensed.

A copy is a smaller, browser-playable rendition of a source video: at most 30 frames per second
by default, short side at most 1080, every kept frame at its source presentation time. The
pipeline reads the source with isobmff-rs, decodes with hevc-rs, scales with yuvscale-rs and
encodes with av1-rs. A separately written verifier, vidgate-rs, will check every copy against its
source.

Status: first release in progress. This version copies the video of a single-track HEVC source
to AV1 (`encode_av1`); audio and raw metadata boxes are refused until the copy carries them.
The pipeline crates are git dependencies pinned by rev:

| Module | What |
|---|---|
| `rate` | frame-rate class, target rate and kept frames; `rate::plan` and its O(1)-memory streaming core |
| `timing` | `timing::end`: the end of the source, where the copy's last frame ends |
| `scale` | `scale::size`: the copy's luma size; `scale::siting`: its chroma siting |
| `cap` | `cap::ByteCap`: the all-intra AV1 copy's bitrate cap and compressed-size bound, held by a quality ladder; `cap::Level::av1`: the AV1 level table |
| `sei` | `sei::State`: HEVC SEI messages to AV1 metadata OBUs |
| `encode_av1` | the AV1 copy: demux, HEVC decode, keep or drop, scale, AV1 encode, fragmented MP4 |
| root | `Params`, `Limits`, `Head` and `Error`, with each pipeline crate's errors mapped to its codes |

The rules are specified in [docs/rate.md](docs/rate.md), [docs/cap.md](docs/cap.md) and
[docs/pipeline.md](docs/pipeline.md); the tests are listed in [docs/testing.md](docs/testing.md).

All rate and timing arithmetic is exact integer arithmetic in `i128`; there are no floats. No
call panics: every failure is an `Error` with a code and no file data.
