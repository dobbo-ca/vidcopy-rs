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
COPY . .

# The checks run in the build, so a red check fails the build; a rerun of the same source is a
# BuildKit cache hit. The target dir is a cache mount, shared by every branch: sharing=locked lets
# one build at a time use it, and the touch of the sources before every cargo RUN covers a mount
# that another branch wrote earlier (a cached artifact newer than the copied files would count as
# fresh and cargo would build stale code).
FROM src AS ci
RUN cargo fmt --check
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
# reads the m4a copy).
FROM src AS pipeline
COPY --from=fixtures /fixtures /fixtures
ENV VIDCOPY_FIXTURES=/fixtures VIDCOPY_OUT=/out
RUN --mount=type=cache,id=vidcopy-target,sharing=locked,target=/src/target \
    find src tests -type f -exec touch {} + \
    && cargo test --release --locked --features fixtures --test pipeline -- --nocapture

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

# The report, and for the macos job the AAC sources and every kept copy (VIDCOPY_OUT).
FROM scratch AS quality-report
COPY --from=quality /report /
COPY --from=pipeline /out /macos/
COPY --from=fixtures /fixtures/m4a_full.mp4 /fixtures/aac_v1.mov /fixtures/aac_late.mov /macos/
