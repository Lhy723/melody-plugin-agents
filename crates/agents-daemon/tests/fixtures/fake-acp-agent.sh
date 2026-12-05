#!/usr/bin/env bash
# 最小 ACP Agent 的启动壳：真正的协议逻辑在同目录的 fake_acp_agent.py。
#
# 为什么分两层：Python 用 stdin 读协议帧，不能再用 `python3 -` 从 stdin 读脚本；
# 用独立 .py 文件既避免这个坑，也方便本地单独调试。
set -euo pipefail
exec python3 -u "$(cd "$(dirname "$0")" && pwd)/fake_acp_agent.py"
