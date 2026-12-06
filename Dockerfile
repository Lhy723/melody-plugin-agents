# melody.agents sidecar 的多阶段镜像。
#
# 构建（在仓库根目录）：
#   docker build -t melody-agents:latest .
# 运行（headless，挂载 /data 持久化，token 从环境传入）：
#   docker run --rm -p 8790:8790 \
#     -e AGENTS_SERVER_TOKEN="$(openssl rand -hex 32)" \
#     -v "$PWD/data:/data" \
#     melody-agents:latest
#
# 说明：
# - 构建阶段用与仓库 `rust-toolchain.toml` 一致的编译器（1.100.1），避免
#   「本地能编、镜像里编不过」；依赖层单独缓存，改源码不会重编整棵依赖树。
# - SQLite 是 `bundled` 特性静态编进来的，运行镜像不需要 sqlite3。
# - 运行阶段用 debian slim：`git` / `ripgrep` / `bash` 是 Agent 与仓库面板的
#   实际依赖；不需要编译工具链。

# ── 构建阶段 ────────────────────────────────────────────────────────────────
FROM rust:1.100.1-bookworm AS builder

WORKDIR /build

# 先只拷依赖清单，构建一次空壳 crate 把依赖层固化下来。
COPY Cargo.toml Cargo.lock rust-toolchain.toml ./
COPY crates ./crates
COPY plugin.toml ./

# `--locked`：Cargo.lock 与 Cargo.toml 不一致时直接失败，而不是悄悄升级依赖。
RUN cargo build --release --locked --bin melody-agents

# ── 运行阶段 ────────────────────────────────────────────────────────────────
FROM debian:bookworm-slim

# `ca-certificates` 用于 HTTPS（MCP 远程服务、仓库 API）；
# `git` / `ripgrep` / `bash` 是仓库面板与 Agent 工具调用的实际依赖。
RUN apt-get update \
    && apt-get install -y --no-install-recommends \
        ca-certificates \
        git \
        ripgrep \
        bash \
        curl \
    && rm -rf /var/lib/apt/lists/*

# 非 root 运行：容器里不需要写系统目录，`/data` 由 volume 提供。
RUN useradd --create-home --uid 10001 --shell /bin/bash agents

COPY --from=builder /build/target/release/melody-agents /usr/local/bin/melody-agents

# 持久化根：SQLite、state.json、worktree、备份都在这里。
RUN mkdir -p /data && chown -R agents:agents /data
VOLUME ["/data"]

USER agents
WORKDIR /home/agents

# headless：不读 stdin、自己合成 start、SIGTERM 优雅停机。
# `AGENTS_SERVER_BIND=lan`：容器里必须绑 0.0.0.0，否则端口映射不生效。
# 绑定 0.0.0.0 后访问仍然需要 Bearer token（`AGENTS_SERVER_TOKEN`，未设置则
# 每次启动随机生成，见 docs/DOCKER-DEPLOYMENT.md）。
ENV MELODY_AGENTS_HEADLESS=1 \
    MELODY_CONFIG_DIR=/data \
    AGENTS_SERVER_PORT=8790 \
    AGENTS_SERVER_BIND=lan

EXPOSE 8790

# `/health` 不鉴权，正适合做探针。
HEALTHCHECK --interval=30s --timeout=5s --start-period=20s --retries=3 \
    CMD curl -fsS "http://127.0.0.1:${AGENTS_SERVER_PORT}/health" || exit 1

ENTRYPOINT ["/usr/local/bin/melody-agents"]
