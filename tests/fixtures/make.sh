# Makes the pipeline test fixtures (docs/testing.md): small synthetic HEVC and H.264 movies from
# ffmpeg's test sources, encoded with libx265 and libx264 (ffmpeg's dependency, from the same
# snapshot), then checks each against SHA256SUMS next to this script.
#
# CI only: the `fixtures` stage of .github/ci/Dockerfile runs it as `sh make.sh OUT_DIR` on a
# Debian 12.0 image whose apt source is the snapshot of 2023-06-12, which pins the tools:
# ffmpeg 7:5.1.3-1 (FFmpeg 5.1.3) and libx265-199 3.5-2+b1 (x265 3.5). Besides those packages
# only dovi_tool 2.3.4 is downloaded (the GitHub release, musl build, checked by SHA-256).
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
frag="-movflags +empty_moov+default_base_moof+skip_trailer -frag_duration 1000000"
ff -i aac_v1.mov -map 0 -c copy $frag $quick raw_v1.mov
ff -i aac6_v1.mov -map 0 -c copy $frag $quick raw6_v1.mov

# Time code: ffmpeg's MOV muxer writes a tmcd track (handler tmcd, a tmcd entry, gmhd with tcmi)
# and a video tref of type tmcd for -timecode. 320x180 at 30, 1 s, all intra, no audio.
ff -f lavfi -i testsrc2=size=320x180:rate=30 -frames:v 30 -pix_fmt yuv420p \
	-c:v libx265 -preset fast $ffbt709 -x265-params "$one:$bt709:keyint=1:bframes=0" \
	-timecode 01:00:00:00 $mux tc.mov

# Dolby Vision 8.4 (HLG base layer, RPU only): 256x144 at 24, 48 frames, 10-bit HLG BT.2020
# (codes 9, 18, 9), closed GOP of 24, no B-frames (decode order is display order, so the copy from
# raw HEVC needs no composition offsets), written as raw HEVC. dovi_tool makes one RPU
# a frame from the 8.4 generator config below (dobbo-ca/dovi-rs .github/ci/fixtures/p84.json,
# Apache-2.0: L5 offsets 0 0 40 40, L6 max 1000 and min 0.0001 cd/m2, MaxCLL 1000 MaxFALL 400,
# four shots at 0, 12, 30 and 40, two frame edits) and `inject-rpu` puts it after each frame,
# with an access unit delimiter before each. ffmpeg 5.1.3 writes a dvcC/dvvC only from the input
# stream's DOVI side data, which no encoder or raw demuxer sets, so the stream is muxed twice, as
# hdr_boxes.mov: to MOV, then with a top-level dvvC appended after the moov (the MOV demuxer reads
# it into that side data wherever it is), a stream copy to MP4 with `-strict unofficial` (the
# muxer writes it only in MP4 mode at `unofficial` or below), into the sample entry after the hvcC.
# dvvC: version 1.0, profile 8, level 1 (256x144 at 60 is 2,211,840 pixels a second, under level
# 1's 22,118,400), RPU 1, EL 0, BL 1, then the compatibility id in the high nibble of the next
# byte, the rest zero.
cat >p84.json <<'EOF'
{"cm_version":"V40","profile":"8.4","length":48,"level5":{"active_area_left_offset":0,"active_area_right_offset":0,"active_area_top_offset":40,"active_area_bottom_offset":40},"level6":{"max_display_mastering_luminance":1000,"min_display_mastering_luminance":1,"max_content_light_level":1000,"max_frame_average_light_level":400},
"default_metadata_blocks":[
{"Level2":{"target_max_pq":3079,"trim_slope":2048,"trim_offset":2048,"trim_power":2048,"trim_chroma_weight":2048,"trim_saturation_gain":2048,"ms_weight":2048}},
{"Level8":{"length":25,"target_display_index":1,"trim_slope":2048,"trim_offset":2048,"trim_power":2048,"trim_chroma_weight":2048,"trim_saturation_gain":2048,"ms_weight":2048,"target_mid_contrast":2048,"clip_trim":2048,"saturation_vector_field0":128,"saturation_vector_field1":128,"saturation_vector_field2":128,"saturation_vector_field3":128,"saturation_vector_field4":128,"saturation_vector_field5":128,"hue_vector_field0":128,"hue_vector_field1":128,"hue_vector_field2":128,"hue_vector_field3":128,"hue_vector_field4":128,"hue_vector_field5":128}},
{"Level8":{"length":13,"target_display_index":2,"trim_slope":2000,"trim_offset":2100,"trim_power":2048,"trim_chroma_weight":2048,"trim_saturation_gain":2048,"ms_weight":2048,"target_mid_contrast":2048,"clip_trim":2048}},
{"Level9":{"length":1,"source_primary_index":0}},
{"Level11":{"content_type":4,"whitepoint":0,"reference_mode_flag":true}}
],"shots":[
{"start":0,"duration":12,"metadata_blocks":[{"Level1":{"min_pq":2,"max_pq":2938,"avg_pq":1456}},{"Level2":{"target_max_pq":2851,"trim_slope":2048,"trim_offset":2048,"trim_power":1800,"trim_chroma_weight":2048,"trim_saturation_gain":2048,"ms_weight":2048}}]},
{"start":12,"duration":18,"metadata_blocks":[{"Level1":{"min_pq":0,"max_pq":3079,"avg_pq":1229}},{"Level8":{"length":25,"target_display_index":1,"trim_slope":2100,"trim_offset":2000,"trim_power":2048,"trim_chroma_weight":2048,"trim_saturation_gain":2048,"ms_weight":2048,"target_mid_contrast":2048,"clip_trim":2048,"saturation_vector_field0":128,"saturation_vector_field1":128,"saturation_vector_field2":128,"saturation_vector_field3":128,"saturation_vector_field4":128,"saturation_vector_field5":128,"hue_vector_field0":128,"hue_vector_field1":128,"hue_vector_field2":128,"hue_vector_field3":128,"hue_vector_field4":128,"hue_vector_field5":128}}],"frame_edits":[{"edit_offset":5,"metadata_blocks":[{"Level1":{"min_pq":4,"max_pq":2700,"avg_pq":1300}}]},{"edit_offset":11,"metadata_blocks":[{"Level2":{"target_max_pq":3079,"trim_slope":1900,"trim_offset":2048,"trim_power":2048,"trim_chroma_weight":2048,"trim_saturation_gain":2200,"ms_weight":2048}}]}]},
{"start":30,"duration":10,"metadata_blocks":[{"Level1":{"min_pq":10,"max_pq":2400,"avg_pq":1250}}]},
{"start":40,"duration":8,"metadata_blocks":[{"Level1":{"min_pq":1,"max_pq":3079,"avg_pq":1500}},{"Level2":{"target_max_pq":2851,"trim_slope":2048,"trim_offset":2048,"trim_power":2048,"trim_chroma_weight":2048,"trim_saturation_gain":2048,"ms_weight":2048}}]}
]}
EOF
dovi_tool generate -j p84.json -o p84.bin
hlg=colorprim=bt2020:transfer=arib-std-b67:colormatrix=bt2020nc:range=limited
ffhlg="-color_primaries bt2020 -color_trc arib-std-b67 -colorspace bt2020nc -color_range tv"
# dv_bl RATE PIX_FMT BFRAMES FORMAT OUT: the base layer, at dv_size when that is set.
dv_bl() {
	ff -f lavfi -i testsrc2=size="${dv_size:-256x144}":rate="$1" -frames:v 48 -pix_fmt "$2" \
		-c:v libx265 -preset fast $ffhlg \
		-x265-params "$one:$hlg:keyint=24:min-keyint=24:open-gop=0:scenecut=0:bframes=$3" \
		-flags:v +bitexact -f "$4" "$5"
}
# dv_hevc OUT RATE PIX_FMT [BFRAMES [RPUS]]: the base layer with the RPUs injected, one a frame
# in presentation order.
dv_hevc() {
	dv_bl "$2" "$3" "${4:-0}" hevc dv_bl.hevc
	dovi_tool inject-rpu -i dv_bl.hevc --rpu-in "${5:-p84.bin}" -o "$1"
	rm dv_bl.hevc
}
# dv_mp4 IN RATE TAG DVVC OUT [BSF]: IN (raw HEVC at RATE) as MP4 with a TAG entry and a dvvC
# whose bytes 2 to 4 are DVVC (printf octal), through the bitstream filter BSF.
dv_mp4() {
	ff -framerate "$2" -f hevc -i "$1" -c:v copy ${6:+-bsf:v "$6"} \
		-fflags +bitexact -flags:v +bitexact -map_metadata -1 -tag:v "$3" -f mov dv_es.mov
	{
		cat dv_es.mov
		printf '\000\000\000\040dvvC\001\000'
		printf "$4"
		printf '\000\000\000\000\000\000\000\000\000\000\000\000\000\000\000\000\000\000\000'
	} >dv_in.mov
	ff -i dv_in.mov -map 0:v -c:v copy -fflags +bitexact -flags:v +bitexact -map_metadata -1 \
		-tag:v "$3" -strict unofficial -f mp4 "$5"
	rm dv_es.mov dv_in.mov
}
# dv_check FILE TAG COMPAT: the video entry is TAG with a dvvC of version 1.0, profile 8, level 1,
# RPU and BL present, no EL, compatibility id COMPAT.
dv_check() {
	grep -q dvvC "$1" || { echo "error: $1 has no dvvC" >&2; exit 1; }
	ffprobe -v error -select_streams v:0 -show_streams "$1" >dv_probe.txt
	for kv in "codec_tag_string=$2" dv_version_major=1 dv_version_minor=0 dv_profile=8 \
		dv_level=1 rpu_present_flag=1 el_present_flag=0 bl_present_flag=1 \
		"dv_bl_signal_compatibility_id=$3"; do
		grep -qx "$kv" dv_probe.txt || { cat dv_probe.txt >&2; echo "error: $1 has no $kv" >&2; exit 1; }
	done
	rm dv_probe.txt
}
dv84='\020\015\100'
dv81='\020\015\020'
dv_hevc dv84.hevc 24 yuv420p10le
# dv84.mp4: the 8.4 source, hvc1 + hvcC + dvvC 8.4.
dv_mp4 dv84.hevc 24 hvc1 "$dv84" dv84.mp4
dv_check dv84.mp4 hvc1 4
# dv84_60.mp4: the same recipe at 60 (0.8 s), for vidcopy's copy to decimate, with the third shot
# at 31: the copy drops that frame, so it must move the scene cut to frame 32.
sed 's/"start":12,"duration":18/"start":12,"duration":19/; s/"start":30,"duration":10/"start":31,"duration":9/' \
	p84.json >p84_60.json
dovi_tool generate -j p84_60.json -o p84_60.bin
dv_hevc dv84_60.hevc 60 yuv420p10le 0 p84_60.bin
dv_mp4 dv84_60.hevc 60 hvc1 "$dv84" dv84_60.mp4
dv_check dv84_60.mp4 hvc1 4
rm dv84_60.hevc p84_60.json p84_60.bin
# dv84_b.mp4: the dv84.mp4 recipe with B-frames. Raw HEVC carries no presentation times, so they
# are read from the same x265 encode muxed straight to MOV, and setts gives them to the raw
# stream: packet n gets the rank of its pts, and a dts that runs `d` frames behind. The bitstream
# filter list is split at commas, so the lookup uses not() alone. 640x360: at 256x144 its copy is
# below vidgate's score floors.
dv_size=640x360
dv_bl 24 yuv420p10le 3:b-adapt=0 mov dv_b.mov
ffprobe -v error -select_streams v:0 -show_entries packet=pts -of default=nw=1:nk=1 dv_b.mov \
	>dv_pts.txt
setts=$(sort -n dv_pts.txt | awk '
	NR == FNR { rank[$1] = NR - 1; next }
	{ n = FNR - 1; p = rank[$1]; e = e "+not(N-" n ")*" p; if (n - p > d) d = n - p }
	END { printf "setts=pts=(0%s)/24/TB:dts=(N-%d)/24/TB", e, d }' - dv_pts.txt)
dv_hevc dv84_b.hevc 24 yuv420p10le 3:b-adapt=0
dv_size=
dv_mp4 dv84_b.hevc 24 hvc1 "$dv84" dv84_b.mp4 "$setts"
dv_check dv84_b.mp4 hvc1 4
# The decoder gives frames in picture order, so their pts must rise; the packets' must not.
ffprobe -v error -select_streams v:0 -show_entries frame=pts -of default=nw=1:nk=1 dv84_b.mp4 \
	>dv_pts.txt
{ [ "$(wc -l <dv_pts.txt)" -eq 48 ] && sort -n -c -u dv_pts.txt; } ||
	{ echo "error: dv84_b.mp4 frame pts do not rise" >&2; exit 1; }
ffprobe -v error -select_streams v:0 -show_entries packet=pts -of default=nw=1:nk=1 dv84_b.mp4 \
	>dv_pts.txt
if sort -n -c dv_pts.txt 2>/dev/null; then
	echo "error: dv84_b.mp4 has no B-frames" >&2
	exit 1
fi
rm dv_b.mov dv_pts.txt dv84_b.hevc
# Refused, a file each: the dv84.mp4 stream with a dvvC of 8.1 (compatibility id 1); the same in
# a hev1 entry; the same with a NAL unit of type 63 (header 7E 01, an enhancement layer's type)
# after the last frame's RPU, so in the last sample; and an 8-bit HLG base layer (Main) with the
# same RPUs and a dvvC 8.4.
dv_mp4 dv84.hevc 24 hvc1 "$dv81" dv81.mp4
dv_check dv81.mp4 hvc1 1
dv_mp4 dv84.hevc 24 hev1 "$dv84" dv84_hev1.mp4
dv_check dv84_hev1.mp4 hev1 4
{
	cat dv84.hevc
	printf '\000\000\001\176\001\200'
} >dv84_nal63.hevc
dv_mp4 dv84_nal63.hevc 24 hvc1 "$dv84" dv84_nal63.mp4
dv_check dv84_nal63.mp4 hvc1 4
# The NAL 63 unit, length-prefixed, is in the file.
LC_ALL=C grep -qaP '\x00\x00\x00\x03\x7e\x01\x80' dv84_nal63.mp4 ||
	{ echo "error: dv84_nal63.mp4 has no NAL 63" >&2; exit 1; }
dv_hevc dv84_8bit.hevc 24 yuv420p
dv_mp4 dv84_8bit.hevc 24 hvc1 "$dv84" dv84_8bit.mp4
dv_check dv84_8bit.mp4 hvc1 4
# The base layer is 8-bit Main.
for kv in profile=Main pix_fmt=yuv420p; do
	ffprobe -v error -select_streams v:0 -show_entries stream=profile,pix_fmt -of default=nw=1 \
		dv84_8bit.mp4 | grep -qx "$kv" || { echo "error: dv84_8bit.mp4 has no $kv" >&2; exit 1; }
done
# dv84_720.mp4: the same recipe at 1280x720, for vidcopy's copy to scale: a copy scaled below the
# 256x144 source is too small for vidgate's score floors.
dv_size=1280x720
dv_hevc dv84_720.hevc 24 yuv420p10le
dv_size=
dv_mp4 dv84_720.hevc 24 hvc1 "$dv84" dv84_720.mp4
dv_check dv84_720.mp4 hvc1 4
rm p84.json p84.bin dv84.hevc dv84_nal63.hevc dv84_8bit.hevc dv84_720.hevc

# H.264 (`avc1`): libx264 with one thread and `cpu-independent`, so the bytes do not depend on
# the CPU.
x264=threads=1:cpu-independent=1:colorprim=bt709:transfer=bt709:colormatrix=bt709
mux264="-fflags +bitexact -flags:v +bitexact -map_metadata -1 -f mov"
# h264_probe FILE ENTRIES LINE: ffprobe's ENTRIES of the video of FILE have the line LINE.
h264_probe() {
	ffprobe -v error -select_streams v:0 -show_entries "$2" -of default=nw=1 "$1" >h264_probe.txt
	grep -qx "$3" h264_probe.txt ||
		{ cat h264_probe.txt >&2; echo "error: $1 has no $3" >&2; exit 1; }
	rm h264_probe.txt
}
# h264_full.mp4: m4_full.mp4 with H.264 (1280x720 at 60, 4 s, B-frames, AAC stereo, MP4).
ff -cpuflags 0 -f lavfi -i testsrc2=size=1280x720:rate=60 \
	-f lavfi -i sine=frequency=440:sample_rate=48000 \
	-map 0:v -map 1:a -frames:v 240 -t 4 -pix_fmt yuv420p \
	-c:v libx264 -preset fast $ffbt709 \
	-x264-params "$x264:bframes=3:keyint=60:min-keyint=60:open-gop=0" \
	$aac -fflags +bitexact -flags:v +bitexact -flags:a +bitexact -f mp4 h264_full.mp4
h264_probe h264_full.mp4 stream=codec_tag_string codec_tag_string=avc1
h264_probe h264_full.mp4 stream=has_b_frames 'has_b_frames=[1-9]'
# Two slices a picture, cropped (180 of 192 coded rows): 320x180 at 30, 3 frames.
ff -f lavfi -i testsrc2=size=320x180:rate=30 -frames:v 3 -pix_fmt yuv420p \
	-c:v libx264 -preset fast $ffbt709 -x264-params "$x264:slices=2" $mux264 h264_slices.mov
# The same stream, its tkhd matrix turned by 90 degrees.
ff -i h264_slices.mov -map 0:v -c:v copy -metadata:s:v:0 rotate=90 $mux264 h264_rot.mov
h264_probe h264_rot.mov stream_side_data=rotation rotation=90
# Negatives: High 10, and interlaced (MBAFF).
ff -f lavfi -i testsrc2=size=320x180:rate=30 -frames:v 3 -pix_fmt yuv420p10le \
	-c:v libx264 -preset fast $ffbt709 -x264-params "$x264" $mux264 h264_hi10.mov
h264_probe h264_hi10.mov stream=profile 'profile=High 10'
ff -f lavfi -i testsrc2=size=320x180:rate=30 -frames:v 4 -pix_fmt yuv420p \
	-c:v libx264 -preset fast $ffbt709 -x264-params "$x264:tff=1" $mux264 h264_i.mov
h264_probe h264_i.mov frame=interlaced_frame interlaced_frame=1
# Closed GOP, decode order I P B: the tests take the P picture out of the sample tables.
ff -f lavfi -i testsrc2=size=320x180:rate=30 -frames:v 3 -pix_fmt yuv420p \
	-c:v libx264 -preset fast $ffbt709 -x264-params "$x264:bframes=1:b-adapt=0" $mux264 h264_gap.mov
h264_probe h264_gap.mov stream=has_b_frames has_b_frames=1
# Open GOPs of 4 with B-frames: the tests cut it at its second I picture, which has a B picture
# before it in presentation order.
ff -f lavfi -i testsrc2=size=320x180:rate=30 -frames:v 8 -pix_fmt yuv420p \
	-c:v libx264 -preset fast $ffbt709 \
	-x264-params "$x264:bframes=1:b-adapt=0:keyint=4:min-keyint=4:scenecut=0:open-gop=1" \
	$mux264 h264_open.mov
h264_probe h264_open.mov stream=has_b_frames has_b_frames=1
# Sample aspect ratio 4:3, in the VUI and in `pasp`.
ff -f lavfi -i testsrc2=size=320x180:rate=30 -frames:v 3 -vf setsar=4/3 -pix_fmt yuv420p \
	-c:v libx264 -preset fast $ffbt709 -x264-params "$x264" $mux264 h264_sar.mov
h264_probe h264_sar.mov stream=sample_aspect_ratio sample_aspect_ratio=4:3

files="m4.mov m4a.mov hdr.mov pq.mov unspec.mov two_video.mov audio.mov"
files="$files m4_full.mp4 m4a_full.mp4 m4_8s.mov tapt.mov hdr_boxes.mov"
files="$files bt601_625.mov bt601_525.mov pq_sei.mov pq_boxes.mov pq_boxes_differ.mov"
files="$files pq_mdcv_differ.mov aac_v1.mov aac6_v1.mov aac_late.mov raw_v1.mov raw6_v1.mov"
files="$files tc.mov dv84.mp4 dv84_60.mp4 dv81.mp4 dv84_hev1.mp4 dv84_nal63.mp4 dv84_8bit.mp4"
files="$files dv84_b.mp4 dv84_720.mp4"
files="$files h264_full.mp4 h264_slices.mov h264_rot.mov h264_hi10.mov h264_i.mov"
files="$files h264_gap.mov h264_open.mov h264_sar.mov"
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
