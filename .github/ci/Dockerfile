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

# The fixture tools, pinned: the Debian 12.0 image with apt on the snapshot of the 12.0 release,
# so these package versions never move (tests/fixtures/make.sh).
FROM debian:12.0-slim AS fixture-tools
RUN rm -f /etc/apt/sources.list.d/debian.sources \
    && echo 'deb [check-valid-until=no] http://snapshot.debian.org/archive/debian/20230612T000000Z bookworm main' \
        > /etc/apt/sources.list \
    && apt-get update \
    && apt-get install -y --no-install-recommends ffmpeg=7:5.1.3-1 libx265-199=3.5-2+b1 \
    && rm -rf /var/lib/apt/lists/*

# The synthetic fixtures, made and checked against tests/fixtures/SHA256SUMS.
FROM fixture-tools AS fixtures
COPY tests/fixtures/ /work/
RUN sh /work/make.sh /fixtures

# The pipeline tests over the fixtures, in release.
FROM src AS pipeline
COPY --from=fixtures /fixtures /fixtures
ENV VIDCOPY_FIXTURES=/fixtures
RUN --mount=type=cache,id=vidcopy-target,sharing=locked,target=/src/target \
    find src tests -type f -exec touch {} + \
    && cargo test --release --locked --features fixtures --test pipeline -- --nocapture
