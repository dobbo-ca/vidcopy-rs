# The Dolby Vision copies read with FFmpeg 9.1 (CI only; the dovi-oracle stage of Dockerfile).
# Usage: sh dovi.sh FIXTURES OUT
# For each (source, copy, frames): the copy's stream is av01 with dvvC 1.0 profile 10 level 1,
# RPU and BL present, no EL, compatibility id 4; ffprobe (libdav1d for the copy, CRC checked)
# prints exactly one Dolby Vision metadata block on each of the `frames` frames; joined to the
# source's frames by pts, every printed field equals the source's, the scene refresh flag with the
# flags of the dropped frames before it carried on. ffprobe does not print the L5 offsets: vidgate
# and the pipeline test check them.
set -eu

fixtures=$1
out=$2
work=$(mktemp -d)
trap 'rm -rf "$work"' EXIT

# probe FILE OUT [DECODER]: the DOVI side data of the video stream, one line per field of a frame:
# pts, key, value (tab separated), frames in file order. Errors when a frame has not exactly one
# block with at least one field, has no pts, or repeats a pts.
probe() {
	if [ -n "${3:-}" ]; then
		set -- "$1" "$2" -c:v "$3"
	else
		set -- "$1" "$2"
	fi
	f=$1 o=$2
	shift 2
	ffprobe -v error "$@" -err_detect crccheck+explode -select_streams v:0 -show_frames \
		-of flat "$f" >"$work/flat.txt"
	awk '
	{
		i = index($0, "=")
		key = substr($0, 1, i - 1)
		val = substr($0, i + 1)
		n = split(key, p, ".")
		if (p[1] != "frames" || p[2] != "frame") next
		fr = p[3] + 0
		if (fr + 1 > frames) frames = fr + 1
		if (n == 4 && p[4] == "pts") { pts[fr] = val; next }
		if (p[4] != "side_data_list" || p[5] != "side_data") next
		at = p[6]
		leaf = p[7]
		for (k = 8; k <= n; k++) leaf = leaf "." p[k]
		if (leaf == "side_data_type") {
			if (val == "\"Dolby Vision Metadata\"") { blocks[fr]++; isdv[fr, at] = 1 }
			next
		}
		nl[fr, at]++
		lk[fr, at, nl[fr, at]] = leaf
		lv[fr, at, nl[fr, at]] = val
	}
	END {
		for (fr = 0; fr < frames; fr++) {
			if (blocks[fr] != 1) { print "frame " fr ": " blocks[fr] + 0 " metadata blocks" > "/dev/stderr"; bad = 1; continue }
			if (!(fr in pts)) { print "frame " fr ": no pts" > "/dev/stderr"; bad = 1; continue }
			if (pts[fr] in seen) { print "frame " fr ": pts repeated" > "/dev/stderr"; bad = 1; continue }
			seen[pts[fr]] = 1
			found = 0
			for (at = 0; at < 64; at++) {
				if (!isdv[fr, at]) continue
				for (k = 1; k <= nl[fr, at]; k++) { printf "%s\t%s\t%s\n", pts[fr], lk[fr, at, k], lv[fr, at, k]; found++ }
			}
			if (!found) { print "frame " fr ": empty metadata block" > "/dev/stderr"; bad = 1 }
		}
		if (bad) exit 1
	}' "$work/flat.txt" >"$o"
}

# stream_check COPY: the video stream of the copy.
stream_check() {
	ffprobe -v error -select_streams v:0 -show_streams "$1" >"$work/stream.txt"
	for kv in codec_tag_string=av01 dv_version_major=1 dv_version_minor=0 dv_profile=10 dv_level=1 \
		rpu_present_flag=1 el_present_flag=0 bl_present_flag=1 dv_bl_signal_compatibility_id=4; do
		grep -qx "$kv" "$work/stream.txt" ||
			{ cat "$work/stream.txt" >&2; echo "error: $1 has no $kv" >&2; exit 1; }
	done
}

# compare NAME N SRC COPY: the joined fields.
compare() {
	awk -F'\t' -v name="$1" -v n="$2" '
	FNR == 1 { file++ }
	file == 1 {
		if (!($1 in sseen)) { sseen[$1] = 1; sorder[++ns] = $1 }
		s[$1, $2] = $3
		sk[$1, ++skn[$1]] = $2
		next
	}
	{
		if (!($1 in cseen)) { cseen[$1] = 1; nc++ }
		c[$1, $2] = $3
		ck[$1]++
	}
	END {
		if (nc != n) { print name ": " nc " copy frames, want " n; exit 1 }
		carry = 0; joined = 0; keys = 0; cuts = 0
		for (j = 1; j <= ns; j++) {
			t = sorder[j]
			sflag = (s[t, "scene_refresh_flag"] + 0)
			if (!(t in cseen)) { if (sflag) { carry = 1; cuts++ }; continue }
			joined++
			if (ck[t] != skn[t]) { print name ": pts " t ": " ck[t] " fields, source " skn[t]; exit 1 }
			for (k = 1; k <= skn[t]; k++) {
				key = sk[t, k]
				want = s[t, key]
				if (key == "scene_refresh_flag") want = (sflag || carry) ? 1 : 0
				if (!((t, key) in c) || c[t, key] != want) {
					print name ": pts " t ": " key " is " c[t, key] ", want " want; exit 1
				}
				keys++
			}
			carry = 0
		}
		if (joined != n) { print name ": " joined " frames joined, want " n; exit 1 }
		print "dovi " name ": " n " frames, " keys " keys equal, " cuts " cuts carried"
	}' "$3" "$4"
}

# libdav1d 1.2.0 or later (the version libdav1d logs when it opens): before 1.2.0 a
# show_existing_frame output carries the metadata of the hidden frame it shows, not its own.
ver=$(ffprobe -v verbose -select_streams v:0 -c:v libdav1d -show_entries stream=index \
	-of csv=p=0 "$out/dv84.av1.mp4" 2>&1 | sed -n 's/.*libdav1d \([0-9][0-9]*\.[0-9][0-9]*\).*/\1/p' \
	| head -n 1)
echo "$ver" | awk -F. '{ exit !($1 > 1 || ($1 == 1 && $2 >= 2)) }' \
	|| { echo "libdav1d '$ver' is below 1.2.0"; exit 1; }
echo "dovi libdav1d $ver"

for row in "dv84.mp4 dv84.av1.mp4 48" "dv84_60.mp4 dv84_60.av1.mp4 24" "dv84_720.mp4 dv84_360.av1.mp4 48" "dv84.mp4 dv84_h1.av1.mp4 48" \
	"dv84_b.mp4 dv84_b.av1.mp4 48"; do
	set -- $row
	src=$fixtures/$1 copy=$out/$2 n=$3
	stream_check "$copy"
	probe "$src" "$work/src.txt"
	probe "$copy" "$work/copy.txt" libdav1d
	compare "$2" "$n" "$work/src.txt" "$work/copy.txt"
done
