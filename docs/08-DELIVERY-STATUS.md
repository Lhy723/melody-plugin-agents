# 08. 交付状态与验收说明（melody.agents 0.1.0）

> 基线：`22247aa`（2026-12-05，`main`，跨 Agent 交接 / 安装探测 / 消息 Fork / 终端回放提交）。本版在其上提交 `feat: 接通 Browser CDP/CUA 与 MCP Registry 安装回滚`（含本文的数字同步），提交后工作区干净。
>
> 判定口径（三档）：
> - **可用（关键行为 PASS）**：docs/07 该域核心用户路径可达，且有真实断言测试；
> - **部分**：核心路径可用，但 docs/07 仍有 1–3 条用户可见行为缺失；
> - **未实现**：整块能力缺失。
>
> 交付线口径：**关键行为 10 PASS / 8 PARTIAL / 0 FAIL**；严格口径（docs/07 每条都满足）：**0 PASS / 18 PARTIAL / 0 FAIL**。验收判定：**有条件交付（内部 alpha）**，未达到「18 域完成版」。

## 一、这是什么

`melody.agents`（「多智能体工作台」）是 melody-alpha 的 **Tier 2 Native Sidecar** 插件：宿主按 `plugin.toml` 拉起本机 `bin/melody-agents-macos-aarch64`，通过 stdin/stdout 的 NDJSON 帧交换视图树与事件。

- 纯 GPUI 原生三栏工作台（`ViewNode::Page` + `Split` + `Tabs`），**零 WebView**；
- **无登录/注册**、**无桌面宠物**；全中文界面，颜色只用宿主 `TokenPalette` 语义色；
- 目标覆盖 Codeg v0.50.2 除登录/宠物外的 18 个功能域；当前版本 0.1.0，完成度见 §五。

| # | crate（包名） | 职责 | 二进制 |
| :-: | :--- | :--- | :--- |
| 1 | `agents-protocol` | NDJSON 帧、ViewNode/UiEvent/补丁、桥接帧、pane 规则 | — |
| 2 | `agents-db` | SQLite（WAL + FTS5）Schema、迁移、仓储 | — |
| 3 | `agents-acp` | ACP stdio JSON-RPC、内置 Agent 预设注册表、26 个历史解析器 | — |
| 4 | `agents-git` | Git/Worktree/Diff 与冲突写回、四平台仓库 API | — |
| 5 | `agents-runtime` | PTY、Cron、Skills/MCP、Token、脚手架、Office、Browser、备份 | — |
| 6 | `agents-ui` | 三栏状态机、`ViewNode` 树、增量补丁、Canvas 图表 | — |
| 7 | `agents-daemon` | 主 Sidecar：帧调度 + 编排全部 crate | `melody-agents` |
| 8 | `agents-mcp` | stdio MCP Server，经本地桥接委托任务 | `melody-agents-mcp` |
| 9 | `agents-cli` | 命令行：stdin 管道 + JSON 事件流 | `melody-agents-cli` |

## 二、交付数字

### 2.1 测试（`cargo test --workspace`）

| crate | passed |
| :--- | ---: |
| agents-acp | 106 |
| agents-cli | 48 |
| agents-daemon | 215（202 lib + 13 e2e） |
| agents-db | 66（含 1 个 doc-test） |
| agents-git | 103 |
| agents-mcp | 57 |
| agents-protocol | 36 |
| agents-runtime | 163 |
| agents-ui | 208 |
| **合计** | **1002 passed / 0 failed / 4 ignored** |

4 个 ignored 均为 doc-test（agents-acp / git / protocol / ui 各 1）。共 44 个 test binary + 9 个 doc-test 套件（53 个测试目标）。较上版 902 增加 100：runtime +46（`cdp` 16 + `browser` +14 + `mcp` +5 + `mcp_registry` 11）、daemon +30（lib 172→202；e2e 仍 13）、ui +24（新增 `ui_r5` 22 条 + lib 2 条）。

### 2.2 四条门禁

| 命令 | 结果 |
| :--- | :--- |
| `cargo fmt --all --check` | 退出码 0，全绿（0.6s） |
| `cargo clippy --workspace --all-targets -- -D warnings` | 退出码 0，0 warning（3.4s） |
| `cargo test --workspace` | 退出码 0，1002 passed / 0 failed / 4 ignored（35.2s） |
| `./scripts/package.sh` | 退出码 0，release 构建 55.3s（脚本 55.7s），产出 zip 4,636,554 B |

首次运行时 `server::tests::shutdown_is_idempotent_and_releases_port` 偶发失败一次（`AddrInUse`）：`server.rs` 自首个提交后未改动，属同进程并行测试/本机其它进程瞬时捡走刚释放的临时端口造成的既有 flake。已把该断言与 `drop_without_shutdown_releases_port` 统一改为 50×10ms 的有限重试窗口（真泄漏仍会失败，未放宽语义），runtime 库连续 6 次 163 passed。修复后四条门禁全 0；本地使用 `CARGO_TARGET_DIR=/tmp/melody-agents-target-r5daemon`，未在仓库内留 target。提交后复跑四条门禁同样全 0（缓存命中：fmt 0.5s / clippy 0.4s / test 19.4s / package 0.6s）；`zip` 每次打包都会写入当前时间戳，sha 不可复现，本文与磁盘上最后一份产物一致。

### 2.3 提交

| 项 | 值 |
| :--- | :--- |
| 父提交 | `22247aa`（跨 Agent 交接 / 安装探测 / 消息 Fork / 终端回放提交） |
| 本次提交 | `feat: 接通 Browser CDP/CUA 与 MCP Registry 安装回滚`（26 个修改 + 4 个新增源码/测试 + 本文 + README；哈希以 `git log -1` 为准，文档无法内嵌自身哈希） |
| 规模 | 32 files changed；产物 zip 大小与 sha256 已同步更新 |
| 工作区 | `git status --porcelain` 空；`dist/` 被 `.gitignore` 忽略 |
| 远端 | 未配置 remote；**未 push、未打 tag** |

## 三、产物

| 项 | 值 |
| :--- | :--- |
| 文件 | `dist/melody.agents-0.1.0-aarch64-apple-darwin.zip` |
| 大小 | 4,636,554 B（4.4 MiB，上限 32 MiB） |
| SHA-256 | `c36c5ac75158ddd6c1609d45db836958db56c12ac67300356cb04d012ea868de` |
| `.sha256` 文件 | 111 B，内容与上一致 |
| 解压后 | 8,814,483 B（约 8.4 MiB，上限 64 MiB） |
| 条目数 | 5（上限 64） |

| 包内条目 | 字节 |
| :--- | ---: |
| `plugin.toml`（根级唯一文件） | 4,451 |
| `bin/`（目录） | 0 |
| `bin/melody-agents-macos-aarch64` | 7,905,024 |
| `bin/melody-agents-mcp-macos-aarch64` | 452,480 |
| `bin/melody-agents-cli-macos-aarch64` | 452,528 |

包内 `plugin.toml` 与仓库根文件逐字节相同；二进制在 zip 内权限 0755；无 settings.json、符号链接、绝对路径或 `..`；`agents-protocol` 的 `manifest` 集成测试 6 项通过（域名集合断言为 7 条，含 `registry.modelcontextprotocol.io`）。

**真实冒烟：22/22 PASS**（解包后的 release 二进制，隔离临时目录模拟安装）：`start` 应答 ok → `bridge.json` 启动存在 → `agents.db` 生成 → `render` 应答 ok → 根节点 `page` → center-tabs 为 `Tabs` 且恰好 10 页（`center-tab-conversation/code/diff/board/tokens/automations/repo/office/browser/delegations`）→ 10 个中心页逐页切换后均正常渲染（根 `Page` + 中心内容非空 + selected 正确）→ `stop` 应答 ok → 退出码 0 且 0.00s（≤2s）→ `bridge.json` 已清理 → stdout 全部为合法 JSON → stderr 5 行状态日志、无 panic。

## 四、架构与数据位置

依赖方向（`docs/06` 真源，无环）：

```text
            ┌──────────────── agents-protocol ◄───────────────┐
            │        （唯一真源，依赖它的一定是别人）            │
            ▼                                                  │
   db ──► acp ──► runtime ──┐                                  │
    │      │       ▲        │                                  │
    └──────┴───────┘        │                                  │
            git ────────────┤                                  │
                            ▼                                  │
                          ui ─────────────────────────────► daemon
                                                               ▲
                                          mcp ─────────────────┤
                                          cli ─────────────────┘
```

- `agents-ui` 只依赖 `protocol`：只产出 `Effect`（用户意图）与 `ViewNode`，由 daemon 翻译成 db/runtime 调用；
- `agents-mcp` / `agents-cli` 只依赖 `protocol`，经本地桥接跨进程访问 daemon，不链接 runtime；
- `agents-daemon` 是二进制叶子，唯一编排者；任何 crate 都不依赖它。

| 数据 | 位置 | 说明 |
| :--- | :--- | :--- |
| SQLite | `$MELODY_CONFIG_DIR/agents.db` | WAL + `foreign_keys=ON` + `busy_timeout=5000ms`；FTS5 `messages_fts`；迁移 v3，15 张业务表（含 `automation_runs`） |
| 插件设置 | `$MELODY_CONFIG_DIR/settings.json` | 原子写；secret-like 键名跳过；启动合并：Schema 默认 → 持久值 → 宿主显式值 |
| 本地桥接 | `$MELODY_CONFIG_DIR/bridge.json` | `{port, protocol: 1, pid}`；仅绑定 `127.0.0.1`，unix 权限 0600；daemon 退出时清理 |
| Worktree | `$MELODY_CONFIG_DIR/worktrees/` | 会话 / 待办的隔离工作树 |
| 备份 | `$MELODY_CONFIG_DIR/backups/<时间戳>.mab` | Argon2id + XChaCha20-Poly1305；恢复写到 `restored-<时间戳>/`，不覆盖运行中配置 |

`$MELODY_CONFIG_DIR` 由宿主在 `start` 帧注入，是插件私有目录；上面的路径都不会写到用户仓库里。

## 五、18 域状态

按 docs/07 域顺序。判定为**关键行为口径**；PASS 域仍有少量 docs/07 条目未满足，所以严格口径仍是 0 PASS。缺口条目逐条对应只读验收报告与本轮 R5 接线（HEAD `22247aa` + 本次提交），未做推断。可用 10 个为：Git（6）、终端（7）、布局（8）、待办（10）、Automations（11）、仓库（12）、看板（13）、MCP（14）、Token（15）、Browser（17）。

| # | 域 | 判定 | 仍缺（按验收报告，1–3 条） |
| :-: | :--- | :--- | :--- |
| 1 | 统一 ACP 接入与管理 | 部分 | 安装/升级无流式日志与取消；版本锁定只作用于安装命令，未在会话启动前校验（检测状态/版本/能力集已展示） |
| 2 | 富结构化对话 | 部分 | 动态 UI 白名单（card/table/line-chart/bar-chart）未实现（消息级 Fork/导出已完成） |
| 3 | 跨 Agent 聚合/检索/流转 | 部分 | 「源已失效」未落 UI 状态（handoff 已接线：交接目标下拉 + 结果 Alert） |
| 4 | 多智能体协作委托 | 部分 | 超 `max_parallel` 直接拒绝不排队；进度只在独立委托页、不在消息流；无嵌套深度上限 |
| 5 | 代码编辑器/文件标签 | 部分 | 无行分页（>16 KiB 只读后不能局部编辑）；关闭标签后中心面板仍显示内容但保存被拒（保守取向） |
| 6 | Git/Worktree/冲突 | **可用** | 缺最近 20 条提交历史；Worktree 删除无二次确认 |
| 7 | 集成终端 | **可用** | 清屏入口为按钮（协议无插件自定义快捷键，Cmd+K 由宿主决定） |
| 8 | 多栏分屏/布局 | **可用** | 缺「重置当前布局」、窄窗自适应、抽屉/终端折叠按钮 |
| 9 | 项目脚手架 | 部分 | 缺空白/Next.js 模板；dry-run 预览未接 UI；无流式日志/取消 |
| 10 | To-do 队列与 Worktree 执行 | **可用** | —（本轮补上暂停/继续与重启恢复：启动时把 running 退回 queued 并提示） |
| 11 | Automations | **可用** | 离线期间错过的批次不补跑、不落「已跳过」（设计取向）；手动/到点重叠守卫已补 |
| 12 | 仓库面板 | **可用** | PR 无文件变更；Issue 无标签字段、列表无分页 |
| 13 | 多 Agent 平铺看板 | **可用** | progress 仍是 0/0.5/1 粗粒度；无静音/置顶/虚拟化 |
| 14 | Skills 与 MCP 管理 | **可用** | Registry 的环境变量清单含可选项（未按 `isRequired` 过滤）；安装预览不展示远端包内容与许可证 |
| 15 | Token 用量与成本 | **可用** | 无工作区/Agent/模型筛选；明细表无分页 |
| 16 | Office/PDF 预览 | 部分 | 无与对话并排的 Split；刷新仍靠重新预览 |
| 17 | Browser/CUA | **可用** | 截图只落盘后用系统预览打开（协议无 image 节点，不能内嵌）；DOM 选择器不转义 class 里的特殊字符；CDP 只支持环回地址 |
| 18 | 多端延伸与外围工具 | 部分 | 无提示音/Dock 独立开关；IM 渠道明确不做（2026-12-05 决定，库保留未接） |

**合计**：可用 10 / 部分 8 / 未实现 0（严格口径 0 PASS / 18 PARTIAL / 0 FAIL）。

## 六、已知阻断 / 边界

1. **未做真实宿主 GUI 安装验收**：只做了临时目录解包 + 手工置 0755 的进程级冒烟（start/render/stop），没有经真实 melody-alpha 安装、逐页点验；Modal/Table/Terminal/Presence 等版式只做过协议与结构校验。下一步：装进真实宿主，按 §七 走一遍并肉眼验收。
2. **Browser 截图不内嵌**：CDP 已实现（只接受 `ws://` + 环回地址、DOM 快照深度 4 / 1500 节点、console 环形 200 条、截图 15 MiB 上限并保留 20 张），CUA 执行后端已在启动时注入；但插件协议没有 image 视图节点，截图只能在面板里列清单并「用系统预览打开」，不能内嵌预览。DOM 选择器不转义 class 里的特殊字符；`CdpClient` 空闲时每 10ms 轮询一次；console 事件只在 client 存在时缓冲。
3. **IM 渠道本版明确不做（2026-12-05 决定）**：`channels.rs`（Telegram/飞书/企微）库保留但未接入 daemon/ui；`plugin.toml` 的 `http_domains` 已移除 `api.telegram.org`、`open.feishu.cn`、`qyapi.weixin.qq.com`，清单不再声明未使用的域名权限。后续若要接线，需同时恢复白名单并补「测试发送」路径。
4. **MCP 安装预览不含远端包内容**：已实现 Registry 搜索（分页）、本地 6 个常见配置位置扫描（`.claude/mcp.json`、`.claude.json`、Claude Desktop macOS/Windows、`.codex/mcp.json`、`.cursor/mcp.json`）、安装前权限清单（命令/URL、env 键名、本地进程或网络风险、目标路径与覆盖提示）、原子写回（同目录临时文件 + `sync_all` + rename）与每次写前备份（保留 10 份、回滚需二次确认）；但 Registry 的 env 清单把可选变量也列出来（未按 `isRequired` 过滤），也不展示远端包内容与许可证。写失败时磁盘与内存都不变；安装走 `upsert`（内部已写盘），不会再多调 `save` 造成双写。
5. **Windows 包未构建**：`dist/` 只有 macOS arm64 zip；`plugin.toml` 已声明 `windows-x86_64` 入口，但 Windows 宿主当前拿不到可执行文件。需 push 后由 `release.yml` 在 `windows-latest` 构建，不能把 macOS 包当双平台发。
6. **大文件编辑：数据损坏路径已封死（`bec6a3d` 修复）**：打开文件统一走 `files::open_text`——**>5 MiB 直接拒绝**（且不进入标签）、非 UTF-8 只读、**>16 KiB 只读**并按字符边界截断；只读内容不渲染保存按钮（disabled + 原因 tooltip）。保存前依次校验：文件仍存在 → mtime/size 与打开时一致（外部修改给「文件已被外部修改，请重新打开后再保存」）→ 当前仍 ≤16 KiB → 仍为 UTF-8，全部通过才写；写入用「同目录 `create_new` 临时文件 + 保留权限 + `sync_all` + `rename`」原子替换，失败清理临时文件。剩余风险：temp+rename 不保留 xattrs/ACL、会打断硬链接；Windows 目标被其它进程占用时 rename 失败（给中文错误）；粗粒度 mtime 文件系统靠 size 兜底；16 KiB 字符的多字节内容首次保存后文件可能 >16 KiB 字节，之后再次保存会被双保险拒绝。行分页仍未实现（大文件只能只读）。
7. **Agent 安装/升级只覆盖官方安装器**：npx / uvx / 二进制三类；安装过程只回状态帧，**没有流式日志与取消**；「版本锁定」作用于安装命令（`pkg@ver`），没有在每次会话启动前校验版本。
8. **自动化离线错过不补跑**：daemon 不在线期间错过的批次不会在启动时补执行，也不会写「已跳过」；重叠跳过会写 `last_status`，UI 统一翻成中文。
9. **终端清屏是按钮**：`PtyManager::clear` 写 `0x0C`，入口在终端工具条；插件协议没有自定义快捷键，Cmd+K 由宿主键位决定。
10. **CUA 后端的平台边界**：macOS 文本/按键走 `osascript` + System Events，点击走 `cliclick`（缺失时给 `brew install cliclick` 中文提示），滚动走 JXA CoreGraphics（与点击不是同一个工具，需要辅助功能权限）；Windows 只用 PowerShell SendKeys + user32（鼠标/滚轮），未做真实 GUI 验收；Linux 明确不支持。所有动作退出码非 0 一律报错，不假成功。

## 七、安装与验收步骤（用户）

| # | 操作 | 预期现象 |
| :-: | :--- | :--- |
| 1 | 解压 `melody.agents-0.1.0-aarch64-apple-darwin.zip` | 根级 `plugin.toml` + `bin/`，5 个条目；3 个二进制保留 0755 |
| 2 | 安装：把解压目录放到 `<config_root>/plugins/melody.agents/`，插件中心「重新扫描」后启用；或走插件市场条目安装 | 插件中心显示「多智能体工作台」0.1.0；侧栏出现「智能体」入口 |
| 3 | 打开「智能体」 | 首帧为三栏 `Page`；`agents.db` 生成，运行期出现 `bridge.json`；10 个中心页加载 |
| 4 | 依次点 10 个中心页：对话 / 代码 / 差异 / 看板 / 统计 / 自动化 / 仓库 / 预览 / 浏览器 / 委托 | 每页渲染为 `Page`，无 fault、无英文 UI 词（专有名词除外）；看板/统计/预览有各自的空态文案 |
| 5 | 底部「新建终端」→ 输入 `echo hello` | 终端回显 `hello`；pane 状态为运行中；关闭最后一个终端 Tab 后底部区折叠，退出时显示退出码 |
| 6 | 侧栏「导入历史」→ 选来源 Agent（默认全部）→ 开始导入 | 进度/通知汇总会话数、消息数、跳过数；重复导入 0 新增；上限 500 文件 / 单会话 20,000 条消息 |
| 7 | 侧栏「新建项目」→ 选模板（Rust CLI / Rust 库 / Node+TS / Python）→ 名称 + 父目录 → 创建 | 父目录下生成项目文件；开关打开时自动注册为工作区并出现在下拉中 |
| 8 | 「预览」页输入 docx/xlsx 路径 → 预览 | docx 转 Markdown；xlsx 渲染为表格且可切换 sheet；「用系统应用打开」可调默认应用；>50 MiB 拒绝内嵌预览 |
| 9 | 「仓库」页新建连接：平台 + 实例 URL + owner/repo + **令牌环境变量名**（如 `GITHUB_TOKEN`）→ 测试 | 连接卡出现并显示「已配置」；401/403/404 给中文原因；界面与视图 JSON 都不出现令牌明文 |
| 10 | 设置页「备份与恢复」→ 立即备份；填备份目录 → 从备份恢复 | 启动宿主前在同一环境 `export MELODY_AGENTS_BACKUP_PASSPHRASE=…`（≥8 字符）；生成 `<时间戳>.mab`；恢复先弹二次确认，成功后数据写到 `restored-<时间戳>/`，失败给「缺口令/口令错误/坏包」中文原因 |

## 八、下一版清单（P1/P2，按影响排序）

> 本轮已完成并从清单移除：Browser DOM/console/截图与 CUA 执行后端、MCP Registry 搜索/权限预览/原子写回与备份回滚。剩余 6 项：

| # | 优先级 | 项 | 完成标准 |
| :-: | :---: | :--- | :--- |
| 1 | P1 | 动态 UI 白名单 | card/table/line-chart/bar-chart 渲染；未知类型降级 code-block（宿主限制） |
| 2 | P1 | 仓库 PR 文件变更 / Issue 标签筛选 / 分页 | PR 详情可看文件；Issue 可按标签筛；列表分页 |
| 3 | P1 | Office 与对话并排 Split | 预览可与对话并排；刷新仍靠重新预览 |
| 4 | P1 | 委托排队与对话内进度卡 | 超 `max_parallel` 显示位次而非拒绝；进度卡进消息流；嵌套深度 ≤2 |
| 5 | P1 | 真实宿主 GUI 安装验收 | 装进真实 melody-alpha，按 §七 逐页点验并肉眼验收 |
| 6 | P2 | Windows 包构建 | `windows-latest` 产出 `melody-agents-windows-x86_64.exe` 并随包分发 |

## 九、发版注意

- **版本仍是 `0.1.0`**：`plugin.toml` 与 workspace `Cargo.toml` 一致；发版前确认两处同步升级。
- **本版不含 IM 渠道**：Telegram / 飞书 / 企微未接入 daemon/UI，`plugin.toml` 也不再声明三家域名；`agents-runtime/src/channels.rs` 仅作为库与测试保留。
- **未 push、未打 tag**：仓库当前未配置 remote；CI（`ci.yml`）与 Release（`release.yml`）要等 push 后才会实际运行。
- **Windows 必须走 CI**：`release.yml` 在 `macos-26` + `windows-latest` 双平台打包；在拿到 Windows zip 之前，不要把当前单平台产物当作双平台发布。
- **发版前必须完成**：真实宿主 GUI 安装验收（§七）；docs/07 的状态列尚未打 ✅，以本文判定为准。

DOCS_DONE
