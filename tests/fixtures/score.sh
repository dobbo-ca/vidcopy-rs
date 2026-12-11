# SSIMULACRA2 of the m4a AV1 copy against its source (docs/testing.md, Quality). Information only:
# no score fails the run; a step that cannot run does.
#
# CI only: the `quality` stage of .github/ci/Dockerfile runs it as `sh score.sh COPY SOURCE WORK`
# with ffmpeg 5.1.3 (libdav1d, zscale) from the `fixture-tools` stage and ssimulacra2 from libjxl.
#
# The copy keeps every second frame of the 60 fps source (frames 0, 2, 4, ...), so the source's
# even frames are its references; both counts must be 60. The source is scaled to 640x360 the way
# the copy is (yuvscale's Lanczos-3 is zimg's, so zscale filter=lanczos:param_a=3, left chroma
# siting kept), then both sides go to RGB by one zscale call: BT.709 matrix, limited range in,
# full-range RGB out. ssimulacra2 reads PPM. Prints one line per frame and a summary; p1 is the
# value at index floor(0.01 * (N - 1)) of the sorted scores, the minimum for N = 60.
set -eu

copy=$1
src=$2
work=$3
mkdir -p "$work/copy" "$work/src"

ff() {
	ffmpeg -nostdin -hide_banner -loglevel error -y "$@"
}
lanczos=filter=lanczos:param_a=3:dither=none
rgb="zscale=$lanczos:matrixin=709:rangein=limited:chromalin=left:range=full,format=gbrp"

ff -c:v libdav1d -i "$copy" -fps_mode passthrough -vf "$rgb" -pix_fmt rgb24 "$work/copy/%03d.ppm"
ff -i "$src" -fps_mode passthrough \
	-vf "select=not(mod(n\,2)),zscale=w=640:h=360:$lanczos:rangein=limited:range=limited:chromalin=left:chromal=left,$rgb" \
	-pix_fmt rgb24 "$work/src/%03d.ppm"

n=$(ls "$work/copy" | wc -l)
m=$(ls "$work/src" | wc -l)
echo "frames: copy $n, source even frames $m"
if [ "$n" -ne 60 ] || [ "$m" -ne "$n" ]; then
	echo "error: expected 60 copy frames and as many even source frames" >&2
	exit 1
fi

: > "$work/scores"
i=1
while [ "$i" -le "$n" ]; do
	f=$(printf %03d "$i")
	s=$(ssimulacra2 "$work/src/$f.ppm" "$work/copy/$f.ppm")
	echo "frame $f $s"
	echo "$s" >> "$work/scores"
	i=$((i + 1))
done
sort -n "$work/scores" | awk '
	{ v[NR - 1] = $1; sum += $1 }
	END {
		if (NR == 0) exit 1
		p = int(0.01 * (NR - 1))
		printf "m4a ssimulacra2: min=%.4f p1=%.4f mean=%.4f frames=%d\n", v[0], v[p], sum / NR, NR
	}'
