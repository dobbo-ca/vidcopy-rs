# QuickTime AAC sources

**Goal:** copy the audio of a QuickTime source whose `mp4a` sample entry is of version 1 or 2
(the `esds` inside a `wave`), as ffmpeg's MOV muxer and Apple's tools write it.

**Approach:** isobmff (since 5882114; pinned bfbd0fa) writes such an entry as version 0 with the `esds` a direct child
(`CopiedTrack::entry`), or refuses it with a detail. vidcopy checks the `esds` of the entry the
copy carries, not the source entry, and keeps the isobmff detail in `AudioCodec(detail)`.

## Tasks

1. Pins: isobmff bfbd0fa, and hevc and av1 at the same isobmff. `Unsupported::AudioCodec` takes
   the detail (`"sample entry"`, `"sample entries"`, `"wave"`, `"chan"`, `"mp4a ..."`, `"esds"`); the
   error map passes every `"mp4a "` string through. Unit test: the map, one row per detail.
2. Fixtures (`make.sh`): `aac_v1.mov`, `aac6_v1.mov`, `aac_late.mov` (an empty edit of 500 ms),
   `raw_v1.mov`, `raw6_v1.mov`. Sums from the first CI run.
3. Pipeline tests: the copy's entry equals the version 0 entry built independently from the
   source; the audio samples and durations byte for byte; the edit list is the source's (an
   empty edit kept) and the samples keep their times. A version 2 source built from the 6-channel
   file by replacing its entry. Both 6-channel sources are refused, `AudioCodec("chan")`: their
   `chan` bitmap 0x3F disagrees with the `esds`. A vendor, packet size, rate or `esds` patch is
   refused with its detail; an `esds` patch is `"chan"` while the `chan` is there (the rule reads
   the `esds` first) and `"esds"` with the `chan` renamed `free`.
4. CI: the `quality-report` output also holds the sources and the kept copies; the `pipeline` job
   uploads them; a `macos` job (`macos-26`) runs `tests/macos/check.swift` (`docs/testing.md`,
   macOS).
5. Docs: `docs/pipeline.md` (Probe, the error map) and `docs/testing.md`.

## Order

The macOS job must pass before this merges. The pins are merge commits (isobmff bfbd0fa, hevc
a8d415a, av1 efd4375).
