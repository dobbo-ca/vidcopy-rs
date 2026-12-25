# CI image: every check runs inside this Dockerfile, so CI and a local `docker buildx build` run the
# same steps. The pipeline crates are git dependencies pinned by rev in public GitHub repos (rayon
# comes from crates.io through yuvscale). They are fetched in their own layer from the manifest and
# lockfile alone, so only a change to those fetches again; every later step runs offline.
FROM rust:1.99.1-bookworm AS toolchain
RUN rustup component add rustfmt clippy
WORKDIR /src
COPY Cargo.toml Cargo.lock ./
RUN mkdir src tests && touch src/lib.rs tests/pipeline.rs && cargo fetch --locked && rm -rf src tests
ENV CARGO_NET_OFFLINE=true

FROM toolchain AS src
# Only what cargo reads, so a change to anything else keeps the steps below cached.
COPY rust-toolchain.toml ./
COPY src/ src/
COPY tests/*.rs tests/
COPY tests/fuzz/ tests/fuzz/

# The checks run in the build, so a red check fails the build; a rerun of the same source is a
# BuildKit cache hit. The target dir is a cache mount, shared by every branch: sharing=locked lets
# one build at a time use it, and the touch of the sources before every cargo RUN covers a mount
# that another branch wrote earlier (a cached artifact newer than the copied files would count as
# fresh and cargo would build stale code).
FROM src AS ci
RUN cargo fmt --check && cargo fmt --check --manifest-path tests/fuzz/Cargo.toml
RUN --mount=type=cache,id=vidcopy-target,sharing=locked,target=/src/target \
    find src tests -type f -exec touch {} + && cargo clippy --locked --all-targets --all-features -- -D warnings
RUN --mount=type=cache,id=vidcopy-target,sharing=locked,target=/src/target \
    find src tests -type f -exec touch {} + && cargo test --locked

# dovi_tool 2.3.4 (MIT, tag commit 614c816b6446) from the GitHub release, the static musl build
# for the build architecture, checked by SHA-256. CI only: it makes the Dolby Vision fixtures and is
# never linked into the crate. The binary is found by name, at the tarball root or in a directory.
FROM rust:1.99.1-bookworm AS dovi-tool
ARG TARGETARCH
RUN set -eu; \
    case "$TARGETARCH" in \
      amd64) arch=x86_64; sha=1844258e13c26607b32224bf1fa82b595d3b35949f5467405fda560daad32b3f ;; \
      arm64) arch=aarch64; sha=b4f22a7db56954efe4ed8d02276d0f991799e84602f3584711be6c9df950cb15 ;; \
      *) echo "unsupported architecture: $TARGETARCH" >&2; exit 1 ;; \
    esac; \
    name="dovi_tool-2.3.4-$arch-unknown-linux-musl.tar.gz"; \
    curl -fsSL -o "/tmp/$name" "https://github.com/quietvoid/dovi_tool/releases/download/2.3.4/$name"; \
    echo "$sha  /tmp/$name" | sha256sum -c -; \
    mkdir /tmp/dt && tar -xzf "/tmp/$name" -C /tmp/dt; \
    bin=$(find /tmp/dt -type f -name dovi_tool | head -n 1); \
    [ -n "$bin" ]; \
    install -m 0755 "$bin" /usr/local/bin/dovi_tool; \
    dovi_tool --version

# The fixture tools, pinned: the Debian 12.0 image with apt on the snapshot of the 12.0 release,
# so these package versions never move, and dovi_tool 2.3.4 (tests/fixtures/make.sh).
FROM debian:12.0-slim AS fixture-tools
RUN rm -f /etc/apt/sources.list.d/debian.sources \
    && echo 'deb [check-valid-until=no] http://snapshot.debian.org/archive/debian/20230612T000000Z bookworm main' \
        > /etc/apt/sources.list \
    && apt-get update \
    && apt-get install -y --no-install-recommends ffmpeg=7:5.1.3-1 libx265-199=3.5-2+b1 \
    && rm -rf /var/lib/apt/lists/*
COPY --from=dovi-tool /usr/local/bin/dovi_tool /usr/local/bin/dovi_tool

# The synthetic fixtures, made and checked against tests/fixtures/SHA256SUMS.
FROM fixture-tools AS fixtures
COPY tests/fixtures/ /work/
RUN sh /work/make.sh /fixtures

# The pipeline tests over the fixtures, in release; every checked copy is kept in /out (`quality`
# reads the m4a copy). SHARD splits the tests over two CI jobs: `listed` runs the names below,
# `rest` skips exactly those, so every test is in one of the two. Empty runs all of them.
FROM src AS copies
COPY --from=fixtures /fixtures /fixtures
ENV VIDCOPY_FIXTURES=/fixtures VIDCOPY_OUT=/out
ARG SHARD=
RUN --mount=type=cache,id=vidcopy-target,sharing=locked,target=/src/target \
    set -eu; \
    listed='apac_ depth1_ dolby_ h264_ hdr_ m4_full quicktime'; \
    case "$SHARD" in \
      '') args= ;; \
      listed) args=$listed ;; \
      rest) args=$(printf -- ' --skip %s' $listed) ;; \
      *) echo "unknown SHARD: $SHARD" >&2; exit 1 ;; \
    esac; \
    find src tests -type f -exec touch {} +; \
    cargo test --release --locked --features fixtures --test pipeline -- --nocapture $args

# The copies of one shard, for the CI job that checks the two together.
FROM scratch AS copies-out
COPY --from=copies /out /out

# Byte gate: the copies must not change by accident. A change that means to change them updates
# tests/copies.sha256 from the diff this step prints. CI replaces the `copies` stage with the two
# shards' output (build context `copies`).
FROM debian:12.0-slim AS pipeline
COPY --from=copies /out /out
COPY tests/copies.sha256 /work/
RUN cd /out && sha256sum *.av1.mp4 | diff -u /work/copies.sha256 -

# ssimulacra2 from libjxl v0.11.2 (BSD-3-Clause, commit 332feb17d173), the score of the quality
# measurement (CI only, never linked into the crate). Only that tool is built, static, with
# highway, brotli and skcms from the submodules at the commits libjxl pins; it reads PPM files, so
# no image library is needed. The build tools come from the same Debian snapshot as the fixtures.
FROM debian:12.0-slim AS ssimulacra2
RUN rm -f /etc/apt/sources.list.d/debian.sources \
    && echo 'deb [check-valid-until=no] http://snapshot.debian.org/archive/debian/20230612T000000Z bookworm main' \
        > /etc/apt/sources.list \
    && apt-get update \
    && apt-get install -y --no-install-recommends build-essential cmake git ca-certificates \
    && rm -rf /var/lib/apt/lists/*
RUN git clone -q --depth 1 --branch v0.11.2 https://github.com/libjxl/libjxl.git /libjxl \
    && test "$(git -C /libjxl rev-parse HEAD)" = 332feb17d17311c748445f7ee75c4fb55cc38530 \
    && git -C /libjxl submodule update -q --init third_party/highway third_party/brotli third_party/skcms
RUN --network=none cmake -S /libjxl -B /b -DCMAKE_BUILD_TYPE=Release -DBUILD_SHARED_LIBS=OFF -DBUILD_TESTING=OFF \
       -DJPEGXL_ENABLE_DEVTOOLS=ON -DJPEGXL_ENABLE_JPEGLI=OFF -DJPEGXL_ENABLE_SJPEG=OFF -DJPEGXL_ENABLE_OPENEXR=OFF \
       -DJPEGXL_ENABLE_BENCHMARK=OFF -DJPEGXL_ENABLE_EXAMPLES=OFF -DJPEGXL_ENABLE_MANPAGES=OFF \
       -DJPEGXL_ENABLE_DOXYGEN=OFF -DJPEGXL_ENABLE_JNI=OFF -DJPEGXL_ENABLE_TCMALLOC=OFF \
       -DJPEGXL_ENABLE_TRANSCODE_JPEG=OFF -DJPEGXL_BUNDLE_LIBPNG=OFF -DJPEGXL_ENABLE_SKCMS=ON \
    && cmake --build /b --target ssimulacra2 -j"$(nproc)" && cp /b/tools/ssimulacra2 /usr/local/bin/ssimulacra2

# SSIMULACRA2 of the m4a copy against its source (tests/fixtures/score.sh). Information only: the
# score never fails the build; a measurement that cannot run does. The report is the build output
# (target quality-report), printed by the workflow, so a cache hit still shows it.
FROM fixture-tools AS quality
COPY --from=ssimulacra2 /usr/local/bin/ssimulacra2 /usr/local/bin/ssimulacra2
COPY --from=pipeline /out/m4a.av1.mp4 /work/m4a.av1.mp4
COPY --from=fixtures /fixtures/m4a.mov /work/m4a.mov
COPY tests/fixtures/score.sh /work/score.sh
RUN mkdir /report \
    && { sh /work/score.sh /work/m4a.av1.mp4 /work/m4a.mov /work/frames > /report/score.txt \
         || { cat /report/score.txt; exit 1; }; } \
    && rm -rf /work/frames

# FFmpeg 9.1 from the release tarball, checked by SHA-256, with dav1d 1.5.5 built static from its
# tag (the clone checked against the full commit id). CI only: ffprobe shows the Dolby Vision side
# data of a source and of its copy. Not Debian bookworm's libdav1d 1.0.0: before 1.2.0 (dav1d
# 1ed24f0) a show_existing_frame output carries the metadata its hidden frame took, and the
# unit's own T.35 goes to the next frame decoded. The build is minimal (--disable-everything, then
# the mov demuxer and the two decoders it needs). Debian's own FFmpeg (5.1.3) is not installed.
FROM rust:1.99.1-bookworm AS ffmpeg
RUN apt-get update && apt-get install -y --no-install-recommends \
      meson nasm ninja-build pkg-config xz-utils \
    && rm -rf /var/lib/apt/lists/*
RUN set -eu; \
    git clone -q --branch 1.5.5 --depth 1 https://github.com/videolan/dav1d.git /tmp/dav1d; \
    test "$(git -C /tmp/dav1d rev-parse HEAD)" = 6c7bee685677fd997a431302be4fea8ea4017606; \
    meson setup /tmp/dav1d/build /tmp/dav1d --prefix=/opt/dav1d --libdir=lib \
      --buildtype=release --default-library=static -Denable_tools=false -Denable_tests=false; \
    ninja -C /tmp/dav1d/build install; \
    rm -rf /tmp/dav1d
ENV PKG_CONFIG_PATH=/opt/dav1d/lib/pkgconfig
RUN set -eu; \
    cd /tmp; \
    curl -fsSL -o ffmpeg-9.1.tar.xz https://ffmpeg.org/releases/ffmpeg-9.1.tar.xz; \
    echo "1a4d394ae63d190a526cd052eb4415c156b5c5e2df37efab41a7de0b8fde2433  ffmpeg-9.1.tar.xz" \
      | sha256sum -c -; \
    tar -xJf ffmpeg-9.1.tar.xz; \
    cd ffmpeg-9.1; \
    ./configure --prefix=/opt/ffmpeg --pkg-config-flags=--static \
      --disable-everything --disable-autodetect --disable-network \
      --disable-doc --disable-debug --disable-ffplay --enable-libdav1d --enable-protocol=file \
      --enable-demuxer=mov --enable-parser=hevc,av1 --enable-decoder=hevc,libdav1d; \
    make -j"$(nproc)"; \
    make install; \
    cd /; rm -rf /tmp/ffmpeg-9.1 /tmp/ffmpeg-9.1.tar.xz

# The Dolby Vision copies read with FFmpeg 9.1 (.github/ci/dovi.sh): the dvvC of each copy, one
# metadata block on every frame with the CRC of every RPU checked, and every printed field equal
# to the source's (the scene flag with the dropped frames' flags carried). A mismatch fails the
# build; the report is the build output (target quality-report). libdav1d is linked in (static).
FROM rust:1.99.1-bookworm AS dovi-oracle
COPY --from=ffmpeg /opt/ffmpeg /opt/ffmpeg
ENV PATH=/opt/ffmpeg/bin:$PATH
RUN ffprobe -hide_banner -version | head -n 1
COPY --from=fixtures /fixtures /fixtures
COPY --from=pipeline /out /out
COPY .github/ci/dovi.sh /work/dovi.sh
RUN mkdir /report \
    && { sh /work/dovi.sh /fixtures /out > /report/dovi.txt \
         || { cat /report/dovi.txt; exit 1; }; }

# vidgate-rs at 761e890f7f3 (public, MIT), built with its own Cargo.lock and one example
# (.github/ci/vidgate_check.rs): CI only, no Cargo dependency of this crate. The clone is checked
# against the full commit id.
FROM rust:1.99.1-bookworm AS vidgate
RUN git clone -q https://github.com/dobbo-ca/vidgate-rs.git /vidgate \
    && git -C /vidgate checkout -q 761e890f7f331dbc62de9600d2b59e02be959010 \
    && test "$(git -C /vidgate rev-parse HEAD)" = 761e890f7f331dbc62de9600d2b59e02be959010
WORKDIR /vidgate
RUN cargo fetch --locked
COPY .github/ci/vidgate_check.rs /vidgate/examples/vidcopy_check.rs
RUN --mount=type=cache,id=vidcopy-vidgate-target,sharing=locked,target=/vidgate/target \
    touch src/lib.rs examples/vidcopy_check.rs \
    && cargo build --release --locked --offline --example vidcopy_check \
    && cp target/release/examples/vidcopy_check /usr/local/bin/vidcopy_check

# vidgate's AV1 check on every Dolby Vision copy the pipeline tests kept: each must pass (T.35
# metadata, dvvC and DV level included). The record of each copy is the report.
FROM debian:12.0-slim AS dv-gate
COPY --from=vidgate /usr/local/bin/vidcopy_check /usr/local/bin/vidcopy_check
COPY --from=fixtures /fixtures /fixtures
COPY --from=pipeline /out /out
RUN mkdir /report \
    && for c in "dv84.mp4 dv84.av1.mp4 360" "dv84_60.mp4 dv84_60.av1.mp4 360" \
                "dv84_720.mp4 dv84_360.av1.mp4 360" \
                "dv84.mp4 dv84_h1.av1.mp4 360" "dv84_b.mp4 dv84_b.av1.mp4 360"; do \
         set -- $c; \
         vidcopy_check "/fixtures/$1" "/out/$2" "$3" >> /report/gate.txt \
           || { cat /report/gate.txt; exit 1; }; \
       done

# The report, and for the macos job the AAC sources and every kept copy (VIDCOPY_OUT).
FROM scratch AS quality-report
COPY --from=quality /report /
COPY --from=dovi-oracle /report/dovi.txt /dovi.txt
COPY --from=dv-gate /report/gate.txt /gate.txt
COPY --from=pipeline /out /macos/
COPY --from=fixtures /fixtures/m4a_full.mp4 /fixtures/aac_v1.mov /fixtures/aac_late.mov /macos/

# ci-cache.yml: the stages of the pipeline job that run no tests, in one build and cache export.
FROM scratch AS warm
COPY --from=toolchain /src/Cargo.lock /
COPY --from=fixtures /fixtures /fixtures
COPY --from=ssimulacra2 /usr/local/bin/ssimulacra2 /
COPY --from=ffmpeg /opt/ffmpeg /ffmpeg
COPY --from=vidgate /usr/local/bin/vidcopy_check /

# Fuzzing (fuzz-run.yml): nightly and cargo-fuzz build the targets here; the workflow exports them
# (fuzz-bin) and runs them outside the build, so a BuildKit cache hit cannot skip the fuzzing.
FROM toolchain AS fuzz-tools
ENV CARGO_NET_OFFLINE=false
RUN rustup toolchain install nightly --profile minimal \
    && cargo install cargo-fuzz --locked --version 0.13.1

# Seeds: the fixtures below 200 KiB (the larger ones take too long to encode under ASan).
FROM fuzz-tools AS fuzz
COPY . .
RUN cargo fetch --locked --manifest-path tests/fuzz/Cargo.toml
ENV CARGO_NET_OFFLINE=true
COPY --from=fixtures /fixtures /fixtures
RUN mkdir -p tests/fuzz/seeds/encode tests/fuzz/seeds/rules \
    && find /fixtures -type f \( -name '*.mov' -o -name '*.mp4' \) -size -200k -exec cp {} tests/fuzz/seeds/encode/ \; \
    && ls -l tests/fuzz/seeds/encode
RUN cargo +nightly fuzz build --fuzz-dir tests/fuzz

# The fuzz binaries and seeds, which fuzz-run.yml runs on the runner.
FROM scratch AS fuzz-bin
COPY --from=fuzz /src/tests/fuzz/target/x86_64-unknown-linux-gnu/release/encode /src/tests/fuzz/target/x86_64-unknown-linux-gnu/release/rules /bin/
COPY --from=fuzz /src/tests/fuzz/seeds /seeds
