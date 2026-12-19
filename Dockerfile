# Static ubique binary (musl) in a minimal image.
#   docker build -t ubique .
# Multi-architecture images are built from this file by the release workflow.
FROM rust:1-alpine AS build
RUN apk add --no-cache musl-dev
ARG CARGO_BUILD_JOBS
WORKDIR /src
COPY Cargo.toml Cargo.lock ./
# Build the dependencies first so that source changes do not rebuild them.
RUN mkdir src && echo 'fn main() {}' > src/main.rs && : > src/lib.rs \
    && cargo build --release --locked \
    && rm -rf src target/release/deps/ubique* target/release/deps/libubique* target/release/ubique* target/release/.fingerprint/ubique*
COPY src ./src
# the copied files keep their old timestamps: make cargo see them as changed
RUN find src -type f -exec touch {} + && cargo build --release --locked && strip target/release/ubique

FROM alpine:3.21
COPY --from=build /src/target/release/ubique /usr/local/bin/ubique
ENV UBIQUE_MODE=system
VOLUME /var/lib/ubique
EXPOSE 27500/tcp 27501/tcp
ENTRYPOINT ["/usr/local/bin/ubique"]
CMD ["daemon"]
