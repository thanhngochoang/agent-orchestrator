FROM rust:1-slim
RUN apt-get update \
    && apt-get install -y --no-install-recommends git ca-certificates \
    && rm -rf /var/lib/apt/lists/*
# Tests create commits, so git needs an identity.
RUN git config --system user.name herd-test \
    && git config --system user.email herd-test@example.invalid
RUN rustup component add clippy
