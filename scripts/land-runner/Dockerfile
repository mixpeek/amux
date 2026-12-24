# The amux-land runner image for Mixpeek's GKE runner scale set (docs/design/land-runner-pool.md,
# "On GKE"). The same tools scripts/land-runner/setup.sh puts on the Hetzner box, on GitHub's own
# runner image, with job-started.sh baked in: a pod refuses every job that is not a dispatched
# land.yml, as the box does. The warm state (~/land-state: target directory, Playwright browsers,
# npm cache) lives on the set's persistent volume, never in this image.
FROM ghcr.io/actions/actions-runner:2.339.1
USER root
ENV DEBIAN_FRONTEND=noninteractive
RUN apt-get update -q \
 && apt-get install -yq --no-install-recommends curl ca-certificates gnupg \
 && curl -fsSL https://deb.nodesource.com/setup_22.x | bash - \
 && apt-get install -yq --no-install-recommends build-essential pkg-config libssl-dev git jq tmux sqlite3 \
      shellcheck ripgrep zsh lsof rsync zstd python3 python3-yaml nodejs procps iproute2 unzip \
 && npx -y playwright@1.62.1 install-deps chromium \
 && rm -rf /var/lib/apt/lists/*
COPY scripts/land-runner/job-started.sh /opt/land-runner/job-started.sh
RUN chmod 755 /opt/land-runner/job-started.sh \
 && bash -n /opt/land-runner/job-started.sh && grep -q land_runner_job_refused /opt/land-runner/job-started.sh
USER runner
# The toolchain rust-toolchain.toml pins, so no pod downloads one at its first cargo call.
ENV RUSTUP_HOME=/home/runner/.rustup CARGO_HOME=/home/runner/.cargo PATH=/home/runner/.cargo/bin:$PATH
RUN curl --proto '=https' -fsSL https://sh.rustup.rs | sh -s -- -y -q --profile minimal --default-toolchain 1.97.1 \
      -c clippy -c rustfmt \
 && curl -fsSL https://get.nexte.st/latest/linux | tar zxf - -C /home/runner/.cargo/bin \
 && git config --global user.name ci && git config --global user.email ci@amux.test
ENV ACTIONS_RUNNER_HOOK_JOB_STARTED=/opt/land-runner/job-started.sh \
    PLAYWRIGHT_BROWSERS_PATH=/home/runner/land-state/ms-playwright \
    npm_config_cache=/home/runner/land-state/npm \
    CARGO_PROFILE_DEV_DEBUG=0 CARGO_PROFILE_TEST_DEBUG=0
