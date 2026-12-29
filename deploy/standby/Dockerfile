# The container that stands in for the Mac: its tools in the same versions, for x86_64.
# Raise a version here, then run container.sh. docs/FALLBACK.md
FROM ghcr.io/astral-sh/uv:0.12.6@sha256:88bc6eb1ccd4b82efd0e1b530caffabddf50dc2bf612e66c14ea25b8ee8a4d3d AS uv

FROM rust:1.98.1-slim-bookworm@sha256:ff521445a372125ed4f76e1453a1f8098f2d05332d1601d30db1c1f62757e730 AS rust
RUN rustup target add wasm32-unknown-unknown && rustup component add clippy rustfmt

FROM node:24.19.0-bookworm-slim@sha256:a9f5f7c91a432850b2a8a7797adf5eadb6c733ceed61167806cee7ea7fbc29df
SHELL ["/bin/bash", "-euo", "pipefail", "-c"]

RUN apt-get update \
    && apt-get install -y --no-install-recommends \
        build-essential ca-certificates curl git less libssl-dev lsof openssh-client openssl pkg-config \
        procps python3 python3-venv ripgrep sqlite3 tzdata zsh \
    && rm -rf /var/lib/apt/lists/*

COPY --from=uv /uv /uvx /usr/local/bin/
COPY --from=rust /usr/local/rustup /usr/local/rustup
COPY --from=rust /usr/local/cargo/bin /usr/local/cargo/bin
# Links, as a login shell sets its own PATH.
RUN ln -s /usr/local/cargo/bin/* /usr/local/bin/

RUN mkdir /tmp/get && cd /tmp/get \
    && curl -fsSLo gh.tgz https://github.com/cli/cli/releases/download/v2.98.0/gh_2.98.0_linux_amd64.tar.gz \
    && curl -fsSLo trunk.tgz https://github.com/trunk-rs/trunk/releases/download/v0.22.3/trunk-x86_64-unknown-linux-musl.tar.gz \
    && echo "3b8ac6b30336802fc1a858d7c084e11cdf24ac1a761ca90b68022d7d729208de  gh.tgz" | sha256sum -c - \
    && echo "8c2ace46d7aac385096fee7e6905047a6b449b7917031f2b91e9a1caf437b827  trunk.tgz" | sha256sum -c - \
    && tar -xzf gh.tgz --strip-components=2 -C /usr/local/bin gh_2.98.0_linux_amd64/bin/gh \
    && tar -xzf trunk.tgz -C /usr/local/bin trunk \
    && chown root:root /usr/local/bin/gh /usr/local/bin/trunk \
    && cd / && rm -r /tmp/get

# The base image brings a yarn of its own as links.
RUN rm -f /usr/local/bin/yarn /usr/local/bin/yarnpkg \
    && npm install -g --no-fund --no-audit \
        @anthropic-ai/claude-code@2.1.357 @openai/codex@0.180.0 pnpm@11.24.0 yarn@1.22.22 \
    && rm -rf /root/.npm

# No tool updates itself. Codex's own config.toml is no place for this: the copies overwrite it.
RUN mkdir -p /etc/codex \
    && printf '%s\n' 'check_for_update_on_startup = false' '[features]' 'in_app_updates = false' \
        >/etc/codex/config.toml \
    && printf '%s\n' '[features]' 'daemon_updates = false' >/etc/codex/requirements.toml
# GitHub goes over https with the sign-in of gh, so that no ssh key is needed.
RUN git config --system url.https://github.com/.insteadOf git@github.com: \
    && git config --system --add url.https://github.com/.insteadOf ssh://git@github.com/ \
    && git config --system credential.https://github.com.helper '!gh auth git-credential' \
    && echo 'zsh-newuser-install() { :; }' >>/etc/zsh/zshrc

ARG STANDBY_USER
ARG STANDBY_HOME
RUN groupmod -n "$STANDBY_USER" node \
    && usermod -l "$STANDBY_USER" -d "$STANDBY_HOME" -s /bin/zsh node \
    && mkdir -p "$STANDBY_HOME" /control /app /history /opt/standby \
    && chown 1000:1000 "$STANDBY_HOME" /control /app /history
# In a shell too, claude and codex are those that cockpit uses; the ones above are for the start.
RUN echo 'path=(/app/current/tools/bin $path)' >>/etc/zsh/zprofile

COPY --chmod=755 entrypoint.sh /usr/local/bin/standby-entrypoint
COPY --chmod=755 app.py /usr/local/bin/standby-app
COPY --chmod=644 rules.py engine.py standby.py /opt/standby/
COPY --chmod=755 receive.sh /opt/standby/

ENV PATH=/app/current/tools/bin:$PATH HOME=$STANDBY_HOME SHELL=/bin/zsh LANG=C.UTF-8 \
    RUSTUP_HOME=/usr/local/rustup \
    DISABLE_AUTOUPDATER=1 GH_NO_UPDATE_NOTIFIER=1 NPM_CONFIG_UPDATE_NOTIFIER=false
USER 1000:1000
WORKDIR $STANDBY_HOME
ENTRYPOINT ["standby-entrypoint"]
