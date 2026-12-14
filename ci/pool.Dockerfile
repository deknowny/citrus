# Citrus's own checks on a pool agent: the Rust toolchain, with Cargo's
# registry and target directory in the agent's cache (/citrus-cache), so a
# change can reuse dependency artifacts. The agent serializes each repository's
# access to its scoped target directory. The tests commit to throwaway
# repositories: Git needs an identity. Their Postgres is a throwaway
# container: the Docker CLI talks to the agent's daemon (its socket is mounted,
# the network is the host's).
FROM docker:29-cli AS docker
FROM rust:1-bookworm
COPY --from=docker /usr/local/bin/docker /usr/local/bin/docker
RUN apt-get update \
 && apt-get install -y --no-install-recommends python3-minimal \
 && rm -rf /var/lib/apt/lists/* \
 && rustup component add clippy rustfmt \
 && git config --system user.name ci \
 && git config --system user.email ci@example.invalid \
 && git config --system init.defaultBranch main
ENV CARGO_HOME=/citrus-cache/cargo \
    CARGO_TARGET_DIR=/citrus-cache/cargo-target \
    CARGO_INCREMENTAL=0
