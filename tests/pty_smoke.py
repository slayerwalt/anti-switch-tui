#!/usr/bin/env python3
"""在伪终端中验收 TUI：合成账号、实际按键、切换结果、退出恢复。"""

import fcntl
import json
import os
from pathlib import Path
import pty
import re
import select
import signal
import struct
import subprocess
import sys
import tempfile
import termios
import time

PROJECT = Path(__file__).resolve().parents[1]
BINARY = Path(sys.argv[1]).resolve() if len(sys.argv) > 1 else PROJECT / "temp/target/debug/anti-switch"
ROOT = PROJECT / "temp/pty-tests"
ROOT.mkdir(parents=True, exist_ok=True)


def native(name):
    return {
        "token": {
            "access_token": f"synthetic-access-{name}",
            "refresh_token": f"synthetic-refresh-{name}",
            "expiry_timestamp": 4_000_000_000,
            "token_type": "Bearer",
        },
        "id_token_email": f"{name}@example.test",
        "auth_method": "consumer",
    }


with tempfile.TemporaryDirectory(dir=ROOT) as temporary:
    root = Path(temporary)
    gemini = root / "gemini"
    gemini.mkdir()
    config = root / "config"
    config.mkdir()
    live = gemini / "jetski-standalone-oauth-token"
    live.write_text(json.dumps(native("alpha")))
    args = [str(BINARY), "--data-dir", str(root / "store"), "--gemini-dir", str(gemini),
            "--config-dir", str(config), "--keyring", "off", "--desktop-mode", "native"]
    for name in ("alpha", "beta"):
        live.write_text(json.dumps(native(name)))
        subprocess.run([*args, "save", name], check=True,
                       stdout=subprocess.PIPE, stderr=subprocess.PIPE)
    live.write_text(json.dumps(native("alpha")))

    # Seed only a synthetic local observation; this test never calls Google.
    store_path = root / "store/accounts.json"
    stored = json.loads(store_path.read_text())
    stored["accounts"]["alpha"]["check"] = {
        "checked_at": 1790000000, "tier": "fixture-tier", "project_id": None,
        "models": [
            {"id": "gemini-4-carbon", "display_name": "Gemini 4 Carbon", "remaining_fraction": 0.42,
             "reset_time": "2033-06-01T08:00:00Z", "disabled": False},
            {"id": "gemini-4-carbon-high", "display_name": "Gemini 4 Carbon (High)", "remaining_fraction": 0.42,
             "reset_time": "2033-06-01T08:00:00Z", "disabled": False},
            {"id": "gemini-4-carbon-low", "display_name": "Gemini 4 Carbon (Low)", "remaining_fraction": 0.42,
             "reset_time": "2033-06-01T08:00:00Z", "disabled": False},
            {"id": "gemini-4-argon", "display_name": "Gemini 4 Argon", "remaining_fraction": 0.57,
             "reset_time": "2033-06-02T08:00:00Z", "disabled": False},
            {"id": "claude-fixture", "display_name": "Claude Fixture", "remaining_fraction": 0.73,
             "reset_time": None, "disabled": False},
            {"id": "fixture-flash", "display_name": "测试 Flash", "remaining_fraction": 0.89,
             "reset_time": None, "disabled": False},
            {"id": "off", "display_name": "DisabledFixture", "remaining_fraction": 0.9, "disabled": True},
            {"id": "empty", "display_name": "ExhaustedFixture", "remaining_fraction": 0.0},
        ],
        "groups": [{"name": "Gemini", "buckets": [{"id": "gemini-5h", "remaining_fraction": 0.82}, {
            "id": "gemini-weekly", "window": "WEEKLY", "remaining_fraction": 0.91,
            "weekly_estimate": {"total_tokens": 52_500_000, "remaining_tokens": 47_775_000,
                                "total_usd": 130.0, "remaining_usd": 118.3,
                                "observed_requests": 3, "observed_fraction": 0.06, "confidence": "low"},
        }]}, {"name": "Claude and GPT models", "buckets": [
            {"id": "3p-5h", "remaining_fraction": 0.35}, {"id": "3p-weekly", "remaining_fraction": 0.66},
        ]}], "endpoints": [{"operation": "retrieveUserQuotaSummary", "status": "ok", "detail": "合成查询"}], "probe": None,
    }
    stored["accounts"]["beta"]["check"] = {
        **stored["accounts"]["alpha"]["check"],
        "models": [{"id": "gemini-4-neon", "display_name": "Gemini 4 Neon",
                    "remaining_fraction": 1.0, "reset_time": "2026-12-02T09:56:00Z", "disabled": False}],
        "groups": [{"name": "Gemini Models", "buckets": [{"id": "gemini-5h", "remaining_fraction": 1.0}, {
            "id": "gemini-weekly", "remaining_fraction": 0.943, "reset_time": "2026-12-08T06:41:57Z",
        }]}],
    }
    store_path.write_text(json.dumps(stored))

    master, slave = pty.openpty()
    fcntl.ioctl(slave, termios.TIOCSWINSZ, struct.pack("HHHH", 28, 140, 0, 0))
    before = termios.tcgetattr(slave)
    captured = bytearray()

    def visible_bytes(start=0):
        # Wide characters may be separated by cursor-position CSI sequences.
        without_osc = re.sub(rb"\x1b\][^\x07]*(?:\x07|\x1b\\)", b"", bytes(captured[start:]))
        return re.sub(rb"\x1b\[[0-?]*[ -/]*[@-~]", b"", without_osc)

    def child_session():
        os.setsid()
        fcntl.ioctl(slave, termios.TIOCSCTTY, 0)

    env = dict(os.environ)
    env["TERM"] = "xterm-256color"
    child = subprocess.Popen(args, stdin=slave, stdout=slave, stderr=slave,
                             preexec_fn=child_session, env=env)

    def drain(timeout=0.1):
        ready, _, _ = select.select([master], [], [], timeout)
        if ready:
            try:
                captured.extend(os.read(master, 65536))
            except OSError:
                pass

    def wait_for(predicate, label, timeout=8):
        limit = time.monotonic() + timeout
        while time.monotonic() < limit:
            drain()
            if predicate():
                return
            if child.poll() is not None:
                raise AssertionError(f"TUI 提前退出：{label}，退出码 {child.returncode}")
        raise AssertionError(f"TUI 等待超时：{label}")

    try:
        wait_for(lambda: b"beta@example.test" in visible_bytes(), "初始账号列表显示邮箱")
        wait_for(lambda: "alpha@example.test[CLI][客户端]".encode() in visible_bytes().replace(b" ", b""),
                 "已登录账号同时显示 CLI 和客户端标签")
        assert b"anti-switch" in captured
        for removed in ("文件导入", "导出"):
            assert removed.encode() not in visible_bytes(), f"已移除功能仍显示：{removed}"
        os.write(master, b"IxX")
        time.sleep(0.15)
        drain()
        for removed in ("文件导入", "导出账号"):
            assert removed.encode() not in visible_bytes(), "已移除快捷键仍打开弹层"
        wait_for(
            lambda: all(label.encode() in visible_bytes().replace(b" ", b"")
                        for label in ("Gemini5h", "Gemini周额度", "Claude&GPT5h", "Claude&GPT周额度"))
            and all(value in visible_bytes() for value in (b"82.0%", b"35.0%", b"66.0%", b"100.0%", b"91.0%", b"94.3%")),
            "各账号按 Gemini 和 Claude & GPT 显示四项共享额度",
        )
        assert all(value not in visible_bytes() for value in (b"Carbon", b"Argon", b"42.0%", b"57.0%")), "列表仍展示单个模型的额度"
        assert b"ClaudeFixture" not in visible_bytes().replace(b" ", b""), "账号概览出现单个模型名称"
        assert b"claude-fixture" not in visible_bytes(), "账号概览出现单个模型 ID"
        assert "━".encode() in visible_bytes() and "┄".encode() in visible_bytes(), "账号右侧应同时显示进度条和百分比"
        start = len(captured)
        os.write(master, b"\r")
        wait_for(lambda: b"ClaudeFixture" in visible_bytes(start).replace(b" ", b""), "Enter 查看缓存的可用模型")
        catalog = visible_bytes(start).replace(b" ", b"")
        assert "可用模型（缓存）".encode() in catalog, "缺少可用模型弹层标题"
        for hidden in (b"73.0%", b"DisabledFixture", b"ExhaustedFixture", b"gemini-4-carbon-high",
                       b"gemini-4-carbon-low", "模型原始额度".encode(), "分组原始额度".encode()):
            assert hidden not in catalog, "可用模型列表仍包含额度、不可用模型或重复档位"
        os.write(master, b"\x1b")
        time.sleep(0.15)
        assert json.loads(store_path.read_text()) == stored, "查看模型列表不应写入账号库"
        start = len(captured)
        os.write(master, b"w")
        wait_for(lambda: b"130.00" in visible_bytes(start) and b"118.30" in visible_bytes(start),
                 "周额度显示整周和剩余参考金额")
        assert b"91.0%" in visible_bytes(start), "周额度缺少接口返回的剩余比例"
        wait_for(lambda: "估算可信度：低".encode() in visible_bytes(start).replace(b" ", b""),
                 "周额度显示估算可信度")
        os.write(master, b"\x1b")
        time.sleep(0.15)
        assert json.loads(store_path.read_text()) == stored, "查看周额度不应写入账号库"
        os.write(master, b"j")
        time.sleep(0.1)
        start = len(captured)
        os.write(master, b"w")
        wait_for(lambda: b"gemini-weekly" in visible_bytes(start) and b"94.3%" in visible_bytes(start),
                 "第二个账号弹窗中的周剩余比例与主页一致")
        os.write(master, b"\x1b")
        time.sleep(0.1)
        os.write(master, b"k")
        time.sleep(0.1)
        os.write(master, b"v")
        wait_for(lambda: "手动模型测活".encode() in visible_bytes(), "手动测活入口")
        wait_for(lambda: b"fixture-flash" in visible_bytes(), "缓存模型预填")
        assert "可能消耗额度".encode() in visible_bytes(), "测活未说明真实请求"
        os.write(master, b"\x1b")
        time.sleep(0.15)
        assert json.loads(store_path.read_text()) == stored, "取消测活不应写入查询结果"
        os.write(master, b"i")
        # Cursor movement may stand in for unchanged spaces in a diff frame.
        wait_for(lambda: "粘贴RefreshToken导入".encode() in visible_bytes().replace(b" ", b""), "RT 导入入口")
        os.write(master, b"\x1b[200~1//synthetic-private-alpha\n1//synthetic-private-beta\x1b[201~")
        time.sleep(0.2)
        drain()
        assert b"***" in visible_bytes(), "RT 输入未显示遮罩"
        assert b"synthetic-private" not in visible_bytes(), "RT 粘贴内容泄露到屏幕"
        # Cancel the synthetic RT input; never send it to Google.
        os.write(master, b"\x1b")
        time.sleep(0.15)
        os.write(master, b"j")
        time.sleep(0.1)
        os.write(master, b"s")
        wait_for(lambda: json.loads(live.read_text())["token"]["refresh_token"] == "synthetic-refresh-beta", "按键切换账号")
        time.sleep(0.2)
        drain()
        os.write(master, b"?")
        wait_for(lambda: "操作帮助".encode() in visible_bytes(), "帮助弹层")
        os.write(master, b"\x1b")
        time.sleep(0.15)
        start = len(captured)
        os.write(master, b"\tjj\r")
        wait_for(lambda: "账号目录".encode() in visible_bytes(start), "独立设置页")
        assert "环境诊断".encode() not in visible_bytes(start), "设置页仍包含诊断内容"
        proxy_file = root / "store/proxy.json"
        start = len(captured)
        os.write(master, b"p")
        wait_for(lambda: "输入已遮罩".encode() in visible_bytes(start), "代理地址输入框")
        os.write(master, b"\x1b[200~http://fixture-user:fixture-password@127.0.0.1:8181\x1b[201~")
        wait_for(lambda: b"***" in visible_bytes(start), "代理地址遮罩")
        os.write(master, b"\r")
        wait_for(lambda: proxy_file.is_file() and b"127.0.0.1:8181" in visible_bytes(start), "代理保存并显示主机")
        assert json.loads(proxy_file.read_text())["url"] == "http://fixture-user:fixture-password@127.0.0.1:8181/"
        start = len(captured)
        os.write(master, b"p")
        wait_for(lambda: "输入已遮罩".encode() in visible_bytes(start), "再次编辑请求代理")
        os.write(master, b"\x15\r")
        wait_for(lambda: json.loads(proxy_file.read_text())["url"] == "" and
                 "跟随环境代理".encode() in visible_bytes(start), "清空后恢复环境代理")
        assert b"fixture-user" not in captured and b"fixture-password" not in captured, "代理认证信息泄露到屏幕"
        start = len(captured)
        os.write(master, b"\tj\r")
        wait_for(lambda: "环境诊断".encode() in visible_bytes(start), "独立诊断页")
        assert "账号目录".encode() not in visible_bytes(start), "诊断页仍包含设置内容"
        start = len(captured)
        os.write(master, b"\tkkk\r")
        wait_for(lambda: "可用模型".encode() in visible_bytes(start), "从诊断页返回账号页")
        wait_for(lambda: "beta@example.test[CLI][客户端]".encode() in visible_bytes(start).replace(b" ", b""),
                 "切换后两个登录标签随回读结果移至目标账号")
        live.write_text(json.dumps(native("local-desktop")))
        start = len(captured)
        os.write(master, b"]a")
        wait_for(lambda: "可留空".encode() in visible_bytes(start), "桌面登录的可选别名")
        os.write(master, b"\r")
        wait_for(lambda: "local-desktop@example.test" in json.loads(store_path.read_text())["accounts"],
                 "直接回车按桌面账号邮箱保存")
        fcntl.ioctl(slave, termios.TIOCSWINSZ, struct.pack("HHHH", 14, 42, 0, 0))
        child.send_signal(signal.SIGWINCH)
        time.sleep(0.15)
        os.write(master, b"\t")
        time.sleep(0.1)
        drain()
        os.write(master, b"\x1b")
        time.sleep(0.15)
        os.write(master, b"q")
        limit = time.monotonic() + 8
        while child.poll() is None and time.monotonic() < limit:
            drain()
        assert child.poll() == 0, f"正常退出失败：{child.poll()}"
        drain()
        after = termios.tcgetattr(slave)
        assert before == after, "退出后终端属性没有还原"
        assert b"\x1b[?1049h" in captured, "没有进入备用屏幕"
        assert b"\x1b[?1049l" in captured, "退出未还原备用屏幕"
        assert b"synthetic-refresh" not in visible_bytes(), "界面泄露了 refresh token"
        assert b"synthetic-access" not in visible_bytes(), "界面泄露了 access token"
        (ROOT / "last-session.ansi").write_bytes(captured)
        print("通过：桌面登录免填别名保存、各账号四条分组额度、Enter 可用模型清单、w 周额度估算、手动测活与取消、RT 遮罩粘贴与取消、s 切换、代理设置与清除、诊断、帮助、窄窗口和终端恢复。")
    except BaseException:
        (ROOT / "last-failed-session.ansi").write_bytes(captured)
        raise
    finally:
        if child.poll() is None:
            child.terminate()
            try:
                child.wait(timeout=5)
            except subprocess.TimeoutExpired:
                child.kill()
                child.wait()
        os.close(master)
        os.close(slave)
