# CI image: every check runs inside this Dockerfile, so CI and a local `docker buildx build` run the
# same steps. The pipeline crates are git dependencies pinned by rev in public GitHub repos (rayon
# comes from crates.io through yuvscale). They are fetched in their own layer from the manifest and
# lockfile alone, so only a change to those fetches again; every later step runs offline.
FROM rust:1.99.1-bookworm AS toolchain
RUN rustup component add rustfmt clippy
WORKDIR /src
COPY Cargo.toml Cargo.lock ./
RUN mkdir src && touch src/lib.rs && cargo fetch --locked && rm -rf src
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
    find src -type f -exec touch {} + && cargo clippy --locked --all-targets -- -D warnings
RUN --mount=type=cache,id=vidcopy-target,sharing=locked,target=/src/target \
    find src -type f -exec touch {} + && cargo test --locked
