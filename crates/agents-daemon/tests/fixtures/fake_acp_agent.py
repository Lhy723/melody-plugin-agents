#!/usr/bin/env python3
# -*- coding: utf-8 -*-
"""最小的 ACP Agent：initialize / session/new / session/prompt / session/cancel。

用途：daemon 的端到端测试要真的拉起一个 Agent 子进程，验证「握手 → 流式 →
回合结束 → 取消 → 进程回收」整条链路。它不是一个 mock 库，而是一个真实的
stdio 进程：daemon 用生产 ACP 客户端连它，路径与连 claude-code 完全一致。

测试钩子（都只由 fixture 自己读取，不影响生产代码）：
- `FAKE_ACP_PID_FILE`：启动时把 pid 追加进去，用来断言停机后不再存活；
- `FAKE_ACP_LOG`：把每个请求（method + params）追加成一行 JSON，供续接测试
  断言 `session/load` 与 prompt 正文；
- `FAKE_ACP_LOAD_SESSION=1`：声明并实现 `session/load`（默认不支持）；
- `FAKE_ACP_REFUSE_LOAD=1`：声明支持但实际回 -32601，用来验证降级路径；
- prompt 里含 `[slow]`：故意拉长回合，给 cancel 留出时间窗口；
- prompt 里含 `[hang:N]`：把回合拖满 N 秒（按 0.1 秒一步检查取消），用来验证
  「委托已受理就返回、不必等 Agent 跑完」。

退出条件：stdin 关闭（daemon 停机时关管道）或 SIGPIPE。
"""

import json
import os
import sys
import threading
import time

log_file = os.environ.get("FAKE_ACP_LOG")
load_session = os.environ.get("FAKE_ACP_LOAD_SESSION") == "1"
refuse_load = os.environ.get("FAKE_ACP_REFUSE_LOAD") == "1"

pid_file = os.environ.get("FAKE_ACP_PID_FILE")
if pid_file:
    try:
        with open(pid_file, "a", encoding="utf-8") as handle:
            handle.write("%d\n" % os.getpid())
    except OSError:
        pass

_write_lock = threading.Lock()


def send(payload):
    with _write_lock:
        sys.stdout.write(json.dumps(payload, ensure_ascii=False) + "\n")
        sys.stdout.flush()


def log_request(method, params):
    if not log_file:
        return
    try:
        with open(log_file, "a", encoding="utf-8") as handle:
            handle.write(
                json.dumps(
                    {"method": method, "params": params}, ensure_ascii=False
                )
                + "\n"
            )
    except OSError:
        pass


class Turn:
    def __init__(self, request_id, session_id, text):
        self.request_id = request_id
        self.session_id = session_id
        self.text = text
        self.cancelled = False


_current = {"turn": None}
_current_lock = threading.Lock()


def prompt_text(params):
    parts = params.get("prompt") or []
    chunks = []
    for part in parts:
        if isinstance(part, dict) and part.get("type") == "text":
            chunks.append(part.get("text") or "")
    return "".join(chunks)


def emit_chunk(session_id, text):
    send(
        {
            "jsonrpc": "2.0",
            "method": "session/update",
            "params": {
                "sessionId": session_id,
                "update": {
                    "sessionUpdate": "agent_message_chunk",
                    "content": {"type": "text", "text": text},
                },
            },
        }
    )


def finish(turn, stop_reason):
    send(
        {
            "jsonrpc": "2.0",
            "id": turn.request_id,
            "result": {
                "stopReason": stop_reason,
                "usage": {"inputTokens": 3, "outputTokens": 5},
            },
        }
    )


def hang_seconds(text):
    marker = "[hang:"
    start = text.find(marker)
    if start < 0:
        return 0.0
    end = text.find("]", start)
    if end < 0:
        return 0.0
    try:
        return max(0.0, float(text[start + len(marker):end]))
    except ValueError:
        return 0.0


def run_turn(turn):
    slow = "[slow]" in turn.text
    hang = 0.0 if slow else hang_seconds(turn.text)
    if hang > 0:
        # 慢慢磨 N 秒：调用方应当在这期间就拿到 task_id，而不是等回合结束。
        steps = max(1, int(hang * 10))
        for index in range(steps):
            with _current_lock:
                if turn.cancelled:
                    finish(turn, "cancelled")
                    return
            if index % 10 == 0:
                emit_chunk(turn.session_id, ".")
            time.sleep(0.1)
        finish(turn, "end_turn")
        return
    pieces = ["收到：", turn.text]
    # 慢回合拆成很多小步，期间持续检查取消标记。
    steps = 100 if slow else len(pieces)
    for index in range(steps):
        with _current_lock:
            if turn.cancelled:
                finish(turn, "cancelled")
                return
        if not slow:
            emit_chunk(turn.session_id, pieces[index])
        elif index % 10 == 0:
            emit_chunk(turn.session_id, ".")
        if slow:
            time.sleep(0.03)
        else:
            time.sleep(0.005)
    finish(turn, "end_turn")


def handle_prompt(request_id, params):
    turn = Turn(request_id, params.get("sessionId") or "fake", prompt_text(params))
    with _current_lock:
        _current["turn"] = turn
    thread = threading.Thread(target=run_turn, args=(turn,), daemon=True)
    thread.start()


def main():
    session_seq = 0
    for line in sys.stdin:
        line = line.strip()
        if not line:
            continue
        try:
            message = json.loads(line)
        except ValueError:
            continue
        method = message.get("method")
        request_id = message.get("id")
        params = message.get("params") or {}
        if method:
            log_request(method, params)

        if method == "initialize":
            send(
                {
                    "jsonrpc": "2.0",
                    "id": request_id,
                    "result": {
                        "protocolVersion": 1,
                        "agentCapabilities": {
                            "loadSession": bool(load_session or refuse_load)
                        },
                        "agentInfo": {"name": "fake-acp", "version": "0.1.0"},
                    },
                }
            )
        elif method == "session/new":
            session_seq += 1
            send(
                {
                    "jsonrpc": "2.0",
                    "id": request_id,
                    "result": {"sessionId": "fake-%d" % session_seq},
                }
            )
        elif method == "session/load":
            if refuse_load:
                send(
                    {
                        "jsonrpc": "2.0",
                        "id": request_id,
                        "error": {"code": -32601, "message": "method not found"},
                    }
                )
            else:
                send(
                    {
                        "jsonrpc": "2.0",
                        "id": request_id,
                        "result": {"sessionId": params.get("sessionId") or "fake-load"},
                    }
                )
        elif method == "session/prompt":
            handle_prompt(request_id, params)
        elif method == "session/cancel":
            with _current_lock:
                turn = _current["turn"]
                if turn is not None:
                    turn.cancelled = True
            # 通知帧没有 id，不需要响应。
        elif method in ("session/set_mode", "session/set_model"):
            if request_id is not None:
                send(
                    {
                        "jsonrpc": "2.0",
                        "id": request_id,
                        "error": {"code": -32601, "message": "method not found"},
                    }
                )
        elif request_id is not None:
            send(
                {
                    "jsonrpc": "2.0",
                    "id": request_id,
                    "error": {"code": -32601, "message": "method not found"},
                }
            )


if __name__ == "__main__":
    try:
        main()
    except (BrokenPipeError, KeyboardInterrupt):
        pass
    sys.exit(0)
