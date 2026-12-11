#!/bin/sh
# The empty-edit proof with ffprobe (CI only, the `proof-ffprobe` stage of .github/ci/Dockerfile):
# the first packet pts of each stream. Today's copy and the copy with the lead as an empty edit must
# agree (cases A and B); case C's audio starts at (24000 - 1024) / 48000 s. A FAIL line fails the
# step that reads the report.
# Usage: ffprobe.sh DIR
set -eu
cd "$1"
first() {
	ffprobe -v error -select_streams "$2" -show_entries packet=pts_time -read_intervals %+#1 \
		-of csv=p=0 "$1" | head -n 1
}
for c in A B; do
	for s in a:0 v:0; do
		t=$(first "${c}_today.mp4" "$s")
		e=$(first "${c}_edit.mp4" "$s")
		if [ "$t" = "$e" ]; then r=ok; else r=FAIL; fi
		echo "$r ffprobe $c $s: today $t, edit $e"
	done
done
a=$(first C_edit.mp4 a:0)
if [ "$a" = "0.478667" ]; then r=ok; else r=FAIL; fi
echo "$r ffprobe C a:0: edit $a, want 0.478667"
