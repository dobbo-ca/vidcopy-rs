# Makes the pipeline test fixtures (docs/testing.md): small synthetic HEVC movies from ffmpeg's
# test sources, encoded with libx265, then checks each against SHA256SUMS next to this script.
#
# CI only: the `fixtures` stage of .github/ci/Dockerfile runs it as `sh make.sh OUT_DIR` on a
# Debian 12.0 image whose apt source is the snapshot of 2023-06-12, which pins the tools:
# ffmpeg 7:5.1.3-1 (FFmpeg 5.1.3) and libx265-199 3.5-2+b1 (x265 3.5). Nothing is downloaded
# besides those packages.
#
# Deterministic output: x265 without a thread pool and with one frame thread, bit-exact muxing,
# no metadata. The container is MOV: ffmpeg's MP4 mode always writes a udta/meta box, which this
# version of the copy refuses (raw boxes come in a later version).
#
# A fixture missing from SHA256SUMS fails the run after printing every computed sum, so the
# file is filled from the first CI log; a sum that differs fails it too.
set -eu

out=$1
here=$(cd "$(dirname "$0")" && pwd)
mkdir -p "$out"
cd "$out"

ff() {
	ffmpeg -nostdin -hide_banner -loglevel error -y "$@"
}
mux="-fflags +bitexact -flags:v +bitexact -map_metadata -1 -tag:v hvc1 -f mov"
one=pools=none:frame-threads=1:hash=1
bt709=colorprim=bt709:transfer=bt709:colormatrix=bt709:range=limited
ffbt709="-color_primaries bt709 -color_trc bt709 -colorspace bt709 -color_range tv"

# M4 (video only): 1280x720 CFR 60, 2 s, inter with B-frames, BT.709 limited range.
ff -f lavfi -i testsrc2=size=1280x720:rate=60 -frames:v 120 -pix_fmt yuv420p \
	-c:v libx265 -preset fast $ffbt709 \
	-x265-params "$one:$bt709:bframes=3:keyint=60:min-keyint=60:open-gop=0" \
	$mux m4.mov

# M4a: the same, all intra.
ff -f lavfi -i testsrc2=size=1280x720:rate=60 -frames:v 120 -pix_fmt yuv420p \
	-c:v libx265 -preset fast $ffbt709 \
	-x265-params "$one:$bt709:keyint=1:bframes=0" \
	$mux m4a.mov

# HDR: 10-bit HLG (BT.2020), 640x360 at 30, 1 s, mastering display and content light level SEI.
ff -f lavfi -i testsrc2=size=640x360:rate=30 -frames:v 30 -pix_fmt yuv420p10le \
	-c:v libx265 -preset fast \
	-color_primaries bt2020 -color_trc arib-std-b67 -colorspace bt2020nc -color_range tv \
	-x265-params "$one:colorprim=bt2020:transfer=arib-std-b67:colormatrix=bt2020nc:range=limited:master-display=G(8500,39850)B(6550,2300)R(35400,14600)WP(15635,16450)L(10000000,50):max-cll=1000,400" \
	$mux hdr.mov

# Negative: PQ (transfer 16) is Colour.
ff -f lavfi -i testsrc2=size=320x180:rate=30 -frames:v 3 -pix_fmt yuv420p10le \
	-c:v libx265 -preset fast \
	-color_primaries bt2020 -color_trc smpte2084 -colorspace bt2020nc -color_range tv \
	-x265-params "$one:colorprim=bt2020:transfer=smpte2084:colormatrix=bt2020nc:range=limited" \
	$mux pq.mov

# Negative: x265's default colour (unspecified) is Colour.
ff -f lavfi -i testsrc2=size=320x180:rate=30 -frames:v 3 -pix_fmt yuv420p \
	-c:v libx265 -preset fast -x265-params "$one" \
	$mux unspec.mov

# Negative: two video tracks are VideoTrackCount.
ff -f lavfi -i testsrc2=size=320x180:rate=30 -f lavfi -i testsrc2=size=320x180:rate=30 \
	-map 0:v -map 1:v -frames:v 3 -pix_fmt yuv420p \
	-c:v libx265 -preset fast $ffbt709 -x265-params "$one:$bt709" \
	$mux two_video.mov

# Negative for this version: an audio track (PCM, bit-exact) is TrackType.
ff -f lavfi -i testsrc2=size=320x180:rate=30 -f lavfi -i sine=frequency=440:sample_rate=48000 \
	-map 0:v -map 1:a -frames:v 3 -t 0.1 -pix_fmt yuv420p \
	-c:v libx265 -preset fast $ffbt709 -x265-params "$one:$bt709" \
	-c:a pcm_s16le \
	$mux audio.mov

files="m4.mov m4a.mov hdr.mov pq.mov unspec.mov two_video.mov audio.mov"
echo "fixture SHA-256 (tests/fixtures/SHA256SUMS):"
# shellcheck disable=SC2086
sha256sum $files
missing=
for f in $files; do
	grep -q "  $f\$" "$here/SHA256SUMS" || missing="$missing $f"
done
if [ -n "$missing" ]; then
	echo "error: tests/fixtures/SHA256SUMS has no entry for:$missing" >&2
	echo "copy the lines printed above into tests/fixtures/SHA256SUMS" >&2
	exit 1
fi
sha256sum -c "$here/SHA256SUMS"
