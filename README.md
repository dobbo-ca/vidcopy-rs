# vidcopy-rs

Viewer copies of phone videos, in pure Rust. MIT licensed.

A copy is a smaller, browser-playable rendition of a source video: at most 30 frames per second
by default, short side at most 1080, every kept frame at its source presentation time. The
pipeline reads the source with isobmff-rs, decodes with hevc-rs, scales with yuvscale-rs and
encodes with av1-rs. A separately written verifier, vidgate-rs, will check every copy against its
source.

Status: first release in progress. This version has the rules that need only timestamps and
sizes, with no dependencies:

| Module | What |
|---|---|
| `rate` | frame-rate class, target rate and kept frames; `rate::plan` and its O(1)-memory streaming core |
| `timing` | `timing::end`: the end of the source, where the copy's last frame ends |
| `scale` | `scale::size`: the copy's luma size; `scale::siting`: its chroma siting |
| `cap` | `cap::ByteCap`: the all-intra AV1 copy's bitrate cap and compressed-size bound, held by a quality ladder |

The rules are specified in [docs/rate.md](docs/rate.md) and [docs/cap.md](docs/cap.md); the tests are listed in
[docs/testing.md](docs/testing.md). Demux, decode, scale, encode and mux follow.

All rate and timing arithmetic is exact integer arithmetic in `i128`; there are no floats. No
call panics: every failure is an `Error` with a code and no file data.
