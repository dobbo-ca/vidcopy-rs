# Makes the pipeline test fixtures (docs/testing.md): small synthetic HEVC movies from ffmpeg's
# test sources, encoded with libx265, then checks each against SHA256SUMS next to this script.
#
# CI only: the `fixtures` stage of .github/ci/Dockerfile runs it as `sh make.sh OUT_DIR` on a
# Debian 12.0 image whose apt source is the snapshot of 2023-06-12, which pins the tools:
# ffmpeg 7:5.1.3-1 (FFmpeg 5.1.3) and libx265-199 3.5-2+b1 (x265 3.5). Nothing is downloaded
# besides those packages.
#
# Deterministic output: x265 without a thread pool and with one frame thread, bit-exact muxing.
# The first fixtures are MOV with no metadata; m4_full.mp4 and m4a_full.mp4 are MP4, with the
# udta/meta box ffmpeg's MP4 mode always writes, and AAC audio.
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

# PQ (transfer 16, BT.2020) with no mastering display or content light level: copied, codes kept.
ff -f lavfi -i testsrc2=size=320x180:rate=30 -frames:v 3 -pix_fmt yuv420p10le \
	-c:v libx265 -preset fast \
	-color_primaries bt2020 -color_trc smpte2084 -colorspace bt2020nc -color_range tv \
	-x265-params "$one:colorprim=bt2020:transfer=smpte2084:colormatrix=bt2020nc:range=limited" \
	$mux pq.mov

# x265's default colour (unspecified, 2): copied, codes kept as 2.
ff -f lavfi -i testsrc2=size=320x180:rate=30 -frames:v 3 -pix_fmt yuv420p \
	-c:v libx265 -preset fast -x265-params "$one" \
	$mux unspec.mov

# Negative: two video tracks are VideoTrackCount.
ff -f lavfi -i testsrc2=size=320x180:rate=30 -f lavfi -i testsrc2=size=320x180:rate=30 \
	-map 0:v -map 1:v -frames:v 3 -pix_fmt yuv420p \
	-c:v libx265 -preset fast $ffbt709 -x265-params "$one:$bt709" \
	$mux two_video.mov

# Negative: an audio track that is not mp4a (PCM, bit-exact) is AudioCodec.
ff -f lavfi -i testsrc2=size=320x180:rate=30 -f lavfi -i sine=frequency=440:sample_rate=48000 \
	-map 0:v -map 1:a -frames:v 3 -t 0.1 -pix_fmt yuv420p \
	-c:v libx265 -preset fast $ffbt709 -x265-params "$one:$bt709" \
	-c:a pcm_s16le \
	$mux audio.mov

# M4 full: M4 at 4 s (240 frames, two fragments in the copy) with AAC stereo at 48 kHz, as MP4
# with ffmpeg's default udta/meta (no title or other tags are set), moov at the end. ffmpeg's
# AAC encoder is floating point and picks SIMD code by CPU at run time, so `-cpuflags 0`
# (global, before the inputs) keeps every CI CPU on the C code and the bit-exact flags keep
# version strings out of the bytes. What is left is glibc libm, which picks its FMA or non-FMA
# powf/exp2f/log2f by CPU: every GitHub-hosted x86-64 runner has FMA, so CI runs one variant.
# testsrc2 draws in yuv420p directly, so the video path does not use the flag.
full="-fflags +bitexact -flags:v +bitexact -flags:a +bitexact -tag:v hvc1 -f mp4"
aac="-c:a aac -b:a 128k -ac 2 -ar 48000"
ff -cpuflags 0 -f lavfi -i testsrc2=size=1280x720:rate=60 \
	-f lavfi -i sine=frequency=440:sample_rate=48000 \
	-map 0:v -map 1:a -frames:v 240 -t 4 -pix_fmt yuv420p \
	-c:v libx265 -preset fast $ffbt709 \
	-x265-params "$one:$bt709:bframes=3:keyint=60:min-keyint=60:open-gop=0" \
	$aac $full m4_full.mp4

# M4a full: the same at 2 s (120 frames), all intra.
ff -cpuflags 0 -f lavfi -i testsrc2=size=1280x720:rate=60 \
	-f lavfi -i sine=frequency=440:sample_rate=48000 \
	-map 0:v -map 1:a -frames:v 120 -t 2 -pix_fmt yuv420p \
	-c:v libx265 -preset fast $ffbt709 \
	-x265-params "$one:$bt709:keyint=1:bframes=0" \
	$aac $full m4a_full.mp4

# M4 at 8 s (video only, the M4 recipe at 480 frames): the peak heap against the 2 s m4.mov.
ff -f lavfi -i testsrc2=size=1280x720:rate=60 -frames:v 480 -pix_fmt yuv420p \
	-c:v libx265 -preset fast $ffbt709 \
	-x265-params "$one:$bt709:bframes=3:keyint=60:min-keyint=60:open-gop=0" \
	$mux m4_8s.mov

# Track aperture: ffmpeg's MOV muxer writes a tapt (clef, prof, enof) for a video track whose
# sample aspect ratio is not 1. 640x360 at 30, 3 frames, 4:3 pixels.
ff -f lavfi -i testsrc2=size=640x360:rate=30 -frames:v 3 -vf setsar=4/3 -pix_fmt yuv420p \
	-c:v libx265 -preset fast $ffbt709 -x265-params "$one:$bt709" \
	$mux tapt.mov

# HDR boxes: the HDR recipe at 3 frames, with Display P3 mastering display and content light
# level SEI and the same values in the hvc1 entry's mdcv and clli. ffmpeg 5.1.3's MOV muxer
# writes mdcv and clli only from the input stream's side data, which no encoder sets, so the
# first file gets a top-level mdcv and clli appended after its moov (the MOV demuxer reads both
# into that side data wherever they are) and a stream copy writes them into the entry: primaries
# G(13250,34500) B(7500,3000) R(34000,16000) WP(15635,16450), luminance 10000000 and 1 (units of
# 0.0001 cd/m2); MaxCLL 1000, MaxFALL 400.
ff -f lavfi -i testsrc2=size=640x360:rate=30 -frames:v 3 -pix_fmt yuv420p10le \
	-c:v libx265 -preset fast \
	-color_primaries bt2020 -color_trc arib-std-b67 -colorspace bt2020nc -color_range tv \
	-x265-params "$one:colorprim=bt2020:transfer=arib-std-b67:colormatrix=bt2020nc:range=limited:master-display=G(13250,34500)B(7500,3000)R(34000,16000)WP(15635,16450)L(10000000,1):max-cll=1000,400" \
	$mux hdr_boxes_es.mov
{
	cat hdr_boxes_es.mov
	printf '\000\000\000\040mdcv\063\302\206\304\035\114\013\270\204\320\076\200\075\023\100\102'
	printf '\000\230\226\200\000\000\000\001'
	printf '\000\000\000\014clli\003\350\001\220'
} >hdr_boxes_in.mov
ff -i hdr_boxes_in.mov -map 0:v -c:v copy $mux hdr_boxes.mov
rm hdr_boxes_es.mov hdr_boxes_in.mov

# BT.601: 625-line (primaries 5, transfer 6, matrix 5) and 525-line (6, 6, 6), 320x180 at 30,
# 3 frames, 8 bits; the codes are in the VUI and in the MOV colr.
ff -f lavfi -i testsrc2=size=320x180:rate=30 -frames:v 3 -pix_fmt yuv420p \
	-c:v libx265 -preset fast \
	-color_primaries bt470bg -color_trc smpte170m -colorspace bt470bg -color_range tv \
	-x265-params "$one:colorprim=bt470bg:transfer=smpte170m:colormatrix=bt470bg:range=limited" \
	$mux bt601_625.mov
ff -f lavfi -i testsrc2=size=320x180:rate=30 -frames:v 3 -pix_fmt yuv420p \
	-c:v libx265 -preset fast \
	-color_primaries smpte170m -color_trc smpte170m -colorspace smpte170m -color_range tv \
	-x265-params "$one:colorprim=smpte170m:transfer=smpte170m:colormatrix=smpte170m:range=limited" \
	$mux bt601_525.mov

# HDR10: PQ (transfer 16), BT.2020, 10 bits, 320x180 at 30, 3 frames, with mastering display
# G(8500,39850) B(6550,2300) R(35400,14600) WP(15635,16450), luminance 10000000 and 50, and
# MaxCLL 1000, MaxFALL 400 as SEI only (pq_sei.mov). pq_boxes.mov adds the same values as mdcv
# and clli in the hvc1 entry (the hdr_boxes.mov method). Two negatives, each Colour:
# pq_mdcv_differ.mov has an mdcv whose minimum luminance is 51 against the SEI's 50, and
# pq_boxes_differ.mov a clli whose MaxFALL is 401 against the SEI's 400.
ff -f lavfi -i testsrc2=size=320x180:rate=30 -frames:v 3 -pix_fmt yuv420p10le \
	-c:v libx265 -preset fast \
	-color_primaries bt2020 -color_trc smpte2084 -colorspace bt2020nc -color_range tv \
	-x265-params "$one:colorprim=bt2020:transfer=smpte2084:colormatrix=bt2020nc:range=limited:master-display=G(8500,39850)B(6550,2300)R(35400,14600)WP(15635,16450)L(10000000,50):max-cll=1000,400" \
	$mux pq_sei.mov
# The mdcv box up to its minimum luminance, whose last byte the caller prints.
pq_mdcv() {
	printf '\000\000\000\040mdcv\041\064\233\252\031\226\010\374\212\110\071\010\075\023\100\102'
	printf '\000\230\226\200\000\000\000'
}
{
	cat pq_sei.mov
	pq_mdcv
	printf '\062'
	printf '\000\000\000\014clli\003\350\001\220'
} >pq_boxes_in.mov
ff -i pq_boxes_in.mov -map 0:v -c:v copy $mux pq_boxes.mov
{
	cat pq_sei.mov
	pq_mdcv
	printf '\063'
	printf '\000\000\000\014clli\003\350\001\220'
} >pq_boxes_in.mov
ff -i pq_boxes_in.mov -map 0:v -c:v copy $mux pq_mdcv_differ.mov
{
	cat pq_sei.mov
	pq_mdcv
	printf '\062'
	printf '\000\000\000\014clli\003\350\001\221'
} >pq_boxes_in.mov
ff -i pq_boxes_in.mov -map 0:v -c:v copy $mux pq_boxes_differ.mov
rm pq_boxes_in.mov

# QuickTime AAC: ffmpeg's MOV muxer writes a sound description of version 1, with the esds in a
# wave child, for stereo and for 6 channels alike. 320x180 at 30, 1 s, all intra; AAC at 48 kHz, a
# tone of its own on every channel, so a swapped channel shows. aac_late.mov: the audio starts late,
# as an empty edit and an edit of media_time 0; the offset is 500 ms and the 1024 priming samples
# (25024 / 48000 s), so the empty edit is a whole number of milliseconds. raw_*.mov: the same
# streams as fragmented MOV, for the macOS job, which reports how its readers take the source entry.
quick="-fflags +bitexact -flags:v +bitexact -flags:a +bitexact -map_metadata -1 -tag:v hvc1 -f mov"
tone2="aevalsrc=0.3*sin(2*PI*440*t)|0.3*sin(2*PI*660*t):c=stereo:s=48000:d=1"
tone6="aevalsrc=0.3*sin(2*PI*440*t)|0.3*sin(2*PI*660*t)|0.3*sin(2*PI*880*t)"
tone6="$tone6|0.3*sin(2*PI*60*t)|0.3*sin(2*PI*1100*t)|0.3*sin(2*PI*1320*t):c=5.1:s=48000:d=1"
# aac_mov OUT FRAMES TONE BITRATE [input options of the audio]
aac_mov() {
	name=$1 frames=$2 tone=$3 rate=$4
	shift 4
	ff -cpuflags 0 -f lavfi -i testsrc2=size=320x180:rate=30 "$@" -f lavfi -i "$tone" \
		-map 0:v -map 1:a -frames:v "$frames" -pix_fmt yuv420p \
		-c:v libx265 -preset fast $ffbt709 -x265-params "$one:$bt709:keyint=1:bframes=0" \
		-c:a aac -b:a "$rate" $quick "$name"
}
aac_mov aac_v1.mov 30 "$tone2" 128k
aac_mov aac6_v1.mov 30 "$tone6" 384k
aac_mov aac_late.mov 45 "$tone2" 128k -itsoffset 0.521333
# video_late.mov: the video starts 500 ms late (an empty edit before the video, -itsoffset on its
# input; passthrough, as the default constant-rate sync fills the gap with copies of the first
# frame), the AAC audio at 0 with its priming edit; 1.5 s of tone. For the empty-edit proof.
tone15="${tone2%:d=1}:d=1.5"
ff -cpuflags 0 -itsoffset 0.5 -f lavfi -i testsrc2=size=320x180:rate=30 -f lavfi -i "$tone15" \
	-map 0:v -map 1:a -frames:v 30 -fps_mode:v passthrough -pix_fmt yuv420p \
	-c:v libx265 -preset fast $ffbt709 -x265-params "$one:$bt709:keyint=1:bframes=0" \
	-c:a aac -b:a 128k $quick video_late.mov
frag="-movflags +empty_moov+default_base_moof+skip_trailer -frag_duration 1000000"
ff -i aac_v1.mov -map 0 -c copy $frag $quick raw_v1.mov
ff -i aac6_v1.mov -map 0 -c copy $frag $quick raw6_v1.mov

files="m4.mov m4a.mov hdr.mov pq.mov unspec.mov two_video.mov audio.mov"
files="$files m4_full.mp4 m4a_full.mp4 m4_8s.mov tapt.mov hdr_boxes.mov"
files="$files bt601_625.mov bt601_525.mov pq_sei.mov pq_boxes.mov pq_boxes_differ.mov"
files="$files pq_mdcv_differ.mov aac_v1.mov aac6_v1.mov aac_late.mov raw_v1.mov raw6_v1.mov"
files="$files video_late.mov"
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
