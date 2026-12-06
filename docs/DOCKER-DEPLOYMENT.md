# Docker 部署

本插件是一个 **sidecar 进程**：正常形态下由 Melody Alpha 宿主通过 stdin 拉起。
Docker 里没有宿主，因此以 **headless** 模式运行：进程自己合成一次 `start`，
只保留本地 HTTP / WebSocket 接口作为入口，用 SIGTERM 优雅停机。

```
浏览器 / curl / 伴生 CLI
        │  Bearer token
        ▼
┌─────────────────────────────┐
│ container: melody-agents    │
│  melody-agents (headless)   │
│  /api/tasks   /ws   /health │
│  /data  ← volume（持久化）  │
└─────────────────────────────┘
```

## 1. 快速开始

```sh
# 1) 生成 token 并导出（容器重启后必须还能用同一个，所以别用随机值直接跑）
export AGENTS_SERVER_TOKEN="$(openssl rand -hex 32)"

# 2) 构建并启动
docker compose up -d --build

# 3) 探活（不鉴权，只回存活信息）
curl -s http://127.0.0.1:8790/health

# 4) 调 API（必须带 token）
curl -s -H "Authorization: Bearer $AGENTS_SERVER_TOKEN" \
  http://127.0.0.1:8790/api/tasks
```

`docker compose` 会把端口映射到 `127.0.0.1`，同时把当前目录只读挂进
`/workspace`。想让 Agent 操作别的仓库，设置 `AGENTS_WORKSPACE`：

```sh
AGENTS_WORKSPACE=/Users/me/src/project docker compose up -d
```

## 2. 环境变量

| 变量 | 必填 | 默认 | 说明 |
| :--- | :--- | :--- | :--- |
| `AGENTS_SERVER_TOKEN` | 建议必填 | 每次启动随机生成 | 访问 token。不设时服务照常启动，但 token 每次重启都变，外部调用方拿不到稳定凭据。 |
| `AGENTS_SERVER_PORT` | 否 | `8790` | HTTP / WS 端口。小于 1024 的值会被忽略并回落到默认。 |
| `AGENTS_SERVER_BIND` | 否 | 回环 | 只有值为 `lan` 时才绑 `0.0.0.0`。容器里必须设成 `lan`，否则端口映射不生效。 |
| `MELODY_CONFIG_DIR` | 否 | `/data` | 配置根：SQLite、`state.json`、worktree、备份都在这里。 |
| `MELODY_AUTHORIZED_DIRS` | 否 | `[]` | 授权目录的 JSON 字符串数组。**不授权的目录任何文件操作都会被拒绝**（fail closed）。 |
| `MELODY_AGENTS_HEADLESS` | 由镜像设置 | `1` | 置 `1` 时不读 stdin、自己合成 `start`。 |

## 3. 认证

除 `/health` 外，所有接口都要 `Authorization: Bearer <token>`：

```sh
# 正确
curl -s -H "Authorization: Bearer $AGENTS_SERVER_TOKEN" http://127.0.0.1:8790/api/tasks

# 缺失 / 错误 → 401，并带 WWW-Authenticate: Bearer
curl -s -o /dev/null -w '%{http_code}\n' http://127.0.0.1:8790/api/tasks
```

WebSocket 的浏览器 `WebSocket` 构造器不能自定义请求头，因此 `/ws` 额外接受
`?token=<token>`：

```js
const ws = new WebSocket(`ws://127.0.0.1:8790/ws?token=${token}`);
```

查询参数会进浏览器历史与访问日志 —— 只在浏览器里用，用完轮换 token。

`/health` 故意不鉴权（给容器探针 / 负载均衡用），它只回插件 id、版本与 API 版本，
不返回任务、会话或 token。

## 4. 持久化

唯一持久化点是 `/data`：

| 路径 | 内容 |
| :--- | :--- |
| `/data/agents.db` | SQLite（会话、消息、委托、待办、用量、自动化） |
| `/data/state.json` | 会话 → worktree 映射 |
| `/data/worktrees/` | 每个会话 / 待办的工作树 |
| `/data/backups/` | 备份 |

删掉 volume 等于清空全部历史。升级镜像不会动它：

```sh
docker compose pull && docker compose up -d
```

## 5. 健康检查与停机

镜像自带 `HEALTHCHECK`（`curl -fsS /health`）。`docker stop` 发 SIGTERM，
进程按正常路径收尾：先 flush 流式输出，再并行回收 ACP 子进程与 PTY，最后退出。

```sh
docker compose logs -f agents   # stderr 是全部诊断日志
docker compose down             # 保留 volume
docker compose down -v          # 连 volume 一起删（清空历史）
```

## 6. 不使用 compose 的等价命令

```sh
docker build -t melody-agents:latest .

docker run -d --name melody-agents \
  -p 127.0.0.1:8790:8790 \
  -e AGENTS_SERVER_TOKEN="$AGENTS_SERVER_TOKEN" \
  -e AGENTS_SERVER_BIND=lan \
  -e MELODY_AUTHORIZED_DIRS='["/workspace"]' \
  -v melody-agents-data:/data \
  -v "$PWD:/workspace:ro" \
  melody-agents:latest
```

## 7. 已知限制

- **没有 GUI**：headless 模式下视图树仍然会被构建与推送（便于排障），但没人消费它。
  所有操作走 HTTP / WS。
- **Agent 需要自己装**：镜像里带了 `git` / `ripgrep` / `bash`，但不含 Claude Code /
  Codex 等 Agent 本体。要跑 Agent，请在镜像里追加安装，或用自定义 Agent 指向
  容器内已有的可执行文件。
- **PTY 与终端**：容器内的 PTY 只服务 Agent 自己，宿主的终端面板不可用。
- **`/workspace` 默认只读**：Agent 需要写文件时改成 `:rw`，并确认这符合你的风险偏好。
