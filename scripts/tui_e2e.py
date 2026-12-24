#!/usr/bin/env python3
"""Comprehensive Real-PTY end-to-end regression suite for `corral-tui-rs` on macOS (`tmux`) and Windows (`psmux`).

Runs a completely isolated outer+inner PTY harness without touching user sessions or data:
- Outer `tmux` / `psmux` socket hosts the real `corral-tui-rs` binary at a fixed terminal size.
- Inner `CORRAL_TMUX_SOCKET` hosts deterministic mock fullscreen agent & normal-shell panes.
- Uses persistent `-C` control channels for sub-millisecond `capture-pane` / `display-message`
  polling and batched `send-keys` bursts.
- Verifies 12 core real-PTY capabilities (+ optional real `pi` smoke via `--with-real-pi`):
  0. `visible_chat_terminal_round_trip`: Click the visible Chat/Terminal controls and confirm real inner PTY output
  1. `alt_screen_ime_cursor_anchor`: ASCII + CJK typing & outer hardware cursor/IME anchor
  2. `alt_screen_mouse_wheel_scroll`: SGR mouse wheel forwarding & viewport scrolling in alt-screen TUI
  3. `alt_screen_mouse_click_forward`: SGR mouse click forwarding into alt-screen TUI
  4. `bracketed_paste_and_cjk`: Bracketed paste (ASCII + CJK) forwarding & updated caret anchor
  5. `special_keys_passthrough`: Tab, arrows, Backspace, and Ctrl+C reach inner agent without killing TUI
  6. `global_modals_ctrl_f_n_t`: Ctrl+F (Search), Ctrl+N (New session + cursor), Ctrl+T (Actions) + Esc
  7. `sidebar_filter_and_toggle`: Sidebar filter input (cursor anchor) + collapse/expand toggle
  8. `sidebar_resizer_drag`: Dragging the sidebar/pane divider resizes layout & syncs inner pane
  9. `split_pane_open_and_close`: Opening a real split Terminal pane via `+ New pane` and closing it
 10. `normal_screen_scrollback_wheel`: Normal-screen scrollback up/down via mouse wheel
 11. `resize_and_quit_keepalive`: Dynamic outer resize + Ctrl+Q clean exit while inner session stays alive
 12. `real_pi_smoke` (`--with-real-pi`): Real `pi` CLI cursor/IME anchor smoke test

Usage:
    python3 cli/scripts/tui_e2e.py                        # Run locally (macOS/Linux tmux or Windows psmux)
    python3 cli/scripts/tui_e2e.py --target ssh:win       # Run natively on remote Windows host `win`
    python3 cli/scripts/tui_e2e.py --target all --json    # Run local + ssh:win in parallel with JSON output
    python3 cli/scripts/tui_e2e.py --with-real-pi         # Include real `pi` CLI smoke case
"""

from __future__ import annotations

import argparse
import json
import os
import queue
import re
import shutil
import subprocess
import sys
import tempfile
import threading
import time
import unicodedata
from concurrent.futures import ThreadPoolExecutor
from dataclasses import asdict, dataclass
from pathlib import Path
from typing import Callable

IS_WINDOWS = os.name == "nt"
ROOT = Path(__file__).resolve().parents[1]

MOCK_AGENT_SCRIPT = r'''
import os
import re
import sys
import time
import unicodedata

IS_WIN = os.name == "nt"

def disp_width(s: str) -> int:
    w = 0
    for ch in s:
        w += 2 if unicodedata.east_asian_width(ch) in ("W", "F") else 1
    return w

def get_size():
    try:
        sz = os.get_terminal_size()
        return max(24, sz.columns), max(10, sz.lines)
    except OSError:
        return 80, 24

def setup_raw():
    if IS_WIN:
        import ctypes
        k32 = ctypes.windll.kernel32
        h_in = k32.GetStdHandle(-10)
        h_out = k32.GetStdHandle(-11)
        old_in = ctypes.c_uint32()
        old_out = ctypes.c_uint32()
        k32.GetConsoleMode(h_in, ctypes.byref(old_in))
        k32.GetConsoleMode(h_out, ctypes.byref(old_out))
        k32.SetConsoleCP(65001)
        k32.SetConsoleOutputCP(65001)
        k32.SetConsoleMode(h_in, 0x0200)
        k32.SetConsoleMode(h_out, old_out.value | 0x0004)
        return (h_in, old_in.value, h_out, old_out.value)
    else:
        import termios, tty
        fd = sys.stdin.fileno()
        old = termios.tcgetattr(fd)
        tty.setraw(fd)
        return (fd, old)

def restore_raw(state):
    if IS_WIN:
        import ctypes
        k32 = ctypes.windll.kernel32
        h_in, old_in, h_out, old_out = state
        k32.SetConsoleMode(h_in, old_in)
        k32.SetConsoleMode(h_out, old_out)
    else:
        import termios
        fd, old = state
        termios.tcsetattr(fd, termios.TCSADRAIN, old)

def read_chunk(timeout=0.03) -> bytes:
    if IS_WIN:
        import ctypes
        k32 = ctypes.windll.kernel32
        h_in = k32.GetStdHandle(-10)
        rc = k32.WaitForSingleObject(h_in, int(timeout * 1000))
        if rc != 0:
            return b""
        buf = ctypes.create_string_buffer(512)
        nread = ctypes.c_uint32(0)
        ok = k32.ReadFile(h_in, buf, 512, ctypes.byref(nread), None)
        if not ok or nread.value == 0:
            return b""
        return buf.raw[: nread.value]
    else:
        import select
        r, _, _ = select.select([sys.stdin.fileno()], [], [], timeout)
        if not r:
            return b""
        return os.read(sys.stdin.fileno(), 512)

def main():
    raw_state = setup_raw()
    out = sys.stdout.buffer
    lines = [f"LINE-{i:02d} deterministic transcript row {i}" for i in range(60)]
    scroll_offset = 0
    wheel_up = 0
    wheel_dn = 0
    clicks = 0
    tabs = 0
    arrows = 0
    ctrl_c = 0
    bs = 0
    text = ""
    buf = b""
    last_size = get_size()
    resize_generation = 0
    seen_resize_generation = 0
    if not IS_WIN:
        import signal

        def note_resize(_sig, _frame):
            nonlocal resize_generation
            resize_generation += 1

        signal.signal(signal.SIGWINCH, note_resize)

    def render():
        cols, rows = get_size()
        transcript_h = max(4, rows - 6)
        max_scroll = max(0, len(lines) - transcript_h)
        nonlocal scroll_offset
        scroll_offset = max(0, min(scroll_offset, max_scroll))
        end_idx = len(lines) - scroll_offset
        start_idx = max(0, end_idx - transcript_h)
        visible = lines[start_idx:end_idx]

        parts = ["\x1b[?2026h\x1b[?25l\x1b[H"]
        for r in range(transcript_h):
            s = visible[r] if r < len(visible) else ""
            parts.append(f"\x1b[{r+1};1H{s[:cols]:<{cols}}")

        border = "─" * cols
        top_border_r = transcript_h + 1
        input_r = transcript_h + 2
        bot_border_r = transcript_h + 3
        status_r = transcript_h + 4
        keys_r = transcript_h + 5

        parts.append(f"\x1b[{top_border_r};1H\x1b[35m{border}\x1b[0m")
        prompt = "PROMPT>" + text
        pw = disp_width(prompt)
        pad = max(0, cols - pw - 1)
        parts.append(f"\x1b[{input_r};1H\x1b[0m{prompt}\x1b[0;7m \x1b[0m{' ' * pad}")
        parts.append(f"\x1b[{bot_border_r};1H\x1b[35m{border}\x1b[0m")
        status = f"MOCK_AGENT scroll={scroll_offset} wheel_up={wheel_up} wheel_dn={wheel_dn} clicks={clicks} text={text}"
        parts.append(f"\x1b[{status_r};1H\x1b[2m{status[:cols]:<{cols}}\x1b[0m")
        kstat = f"KEYS tab={tabs} arrow={arrows} ctrlc={ctrl_c} bs={bs} size={cols}x{rows}"
        parts.append(f"\x1b[{keys_r};1H\x1b[2m{kstat[:cols]:<{cols}}\x1b[0m")
        for extra_r in range(keys_r + 1, rows + 1):
            parts.append(f"\x1b[{extra_r};1H{' ' * cols}")

        if IS_WIN:
            parts.append(f"\x1b[{rows};{cols}H")
        else:
            caret_col = min(cols, pw + 1)
            parts.append(f"\x1b[{input_r};{caret_col}H")
        parts.append("\x1b[?2026l")
        out.write("".join(parts).encode("utf-8"))
        out.flush()

    sgr_re = re.compile(rb"\x1b\[<(\d+);(\d+);(\d+)([Mm])")
    x10_re = re.compile(rb"\x1b\[M(.)(.)(.)")
    arrow_re = re.compile(rb"\x1b(?:\[|O)[ABCD]")

    try:
        out.write(b"\x1b[?1049h\x1b[?1000h\x1b[?1006h\x1b[?2004h\x1b[?25l")
        out.flush()
        render()
        while True:
            chunk = read_chunk(0.03)
            cur_size = get_size()
            # A->B->A can clip the PTY screen even when both size samples are A.
            # Honor the resize event in addition to checking current dimensions.
            latest_resize_generation = resize_generation
            dirty = cur_size != last_size or latest_resize_generation != seen_resize_generation
            seen_resize_generation = latest_resize_generation
            last_size = cur_size
            if chunk:
                buf += chunk
                while buf:
                    if buf.startswith(b"\x1b[200~"):
                        buf = buf[6:]
                        continue
                    if buf.startswith(b"\x1b[201~"):
                        buf = buf[6:]
                        continue
                    m = sgr_re.match(buf)
                    if m:
                        code = int(m.group(1))
                        kind = m.group(4)
                        if code == 64:
                            wheel_up += 1
                            scroll_offset += 3
                        elif code == 65:
                            wheel_dn += 1
                            scroll_offset = max(0, scroll_offset - 3)
                        elif (code & 3) == 0 and kind == b"M" and (code & 64) == 0:
                            clicks += 1
                        buf = buf[m.end():]
                        dirty = True
                        continue
                    m2 = x10_re.match(buf)
                    if m2:
                        cb = m2.group(1)[0] - 32
                        if cb == 64:
                            wheel_up += 1
                            scroll_offset += 3
                        elif cb == 65:
                            wheel_dn += 1
                            scroll_offset = max(0, scroll_offset - 3)
                        elif (cb & 3) == 0 and (cb & 64) == 0:
                            clicks += 1
                        buf = buf[m2.end():]
                        dirty = True
                        continue
                    ma = arrow_re.match(buf)
                    if ma:
                        arrows += 1
                        buf = buf[ma.end():]
                        dirty = True
                        continue
                    if buf.startswith(b"\x1b"):
                        if len(buf) < 16 and (buf == b"\x1b" or buf.startswith(b"\x1b[")):
                            if not re.search(rb"[A-Za-z~]$", buf):
                                more = read_chunk(0.015)
                                if more:
                                    buf += more
                                    continue
                        end = 1
                        if len(buf) > 1 and buf[1:2] == b"[":
                            end = 2
                            while end < len(buf) and not (0x40 <= buf[end] <= 0x7E):
                                end += 1
                            if end < len(buf):
                                end += 1
                        buf = buf[end:]
                        continue
                    b0 = buf[0]
                    if b0 == 0x03:
                        ctrl_c += 1
                        buf = buf[1:]
                        dirty = True
                    elif b0 == 0x09:
                        tabs += 1
                        buf = buf[1:]
                        dirty = True
                    elif b0 in (0x08, 0x7F):
                        bs += 1
                        text = text[:-1]
                        buf = buf[1:]
                        dirty = True
                    elif b0 < 0x20:
                        buf = buf[1:]
                    else:
                        if b0 < 0x80:
                            clen = 1
                        elif (b0 & 0xE0) == 0xC0:
                            clen = 2
                        elif (b0 & 0xF0) == 0xE0:
                            clen = 3
                        elif (b0 & 0xF8) == 0xF0:
                            clen = 4
                        else:
                            buf = buf[1:]
                            continue
                        if len(buf) < clen:
                            break
                        try:
                            ch = buf[:clen].decode("utf-8")
                            text += ch
                            dirty = True
                        except UnicodeDecodeError:
                            pass
                        buf = buf[clen:]
            if dirty:
                render()
    finally:
        try:
            out.write(b"\x1b[?2004l\x1b[?1006l\x1b[?1000l\x1b[?25h\x1b[?1049l")
            out.flush()
        except Exception:
            pass
        restore_raw(raw_state)

if __name__ == "__main__":
    main()
'''

NORMAL_SCROLL_SCRIPT = r'''
import sys, time
for i in range(1, 101):
    print(f"HIST-{i:03d} normal scrollback line {i}", flush=True)
time.sleep(60)
'''


@dataclass
class CaseResult:
    name: str
    ok: bool
    seconds: float
    detail: str
    snapshot_tail: list[str] | None = None


def display_width(s: str) -> int:
    return sum(2 if unicodedata.east_asian_width(c) in ("W", "F") else 1 for c in s)


def resolve_tmux_bin() -> str:
    env_bin = os.environ.get("CORRAL_TMUX_BIN")
    if env_bin and Path(env_bin).is_file():
        return env_bin
    if IS_WINDOWS:
        local = Path(os.environ.get("LOCALAPPDATA", "")) / "Corral" / "bin" / "psmux.exe"
        if local.is_file():
            return str(local)
        found = shutil.which("psmux") or shutil.which("tmux")
        if found:
            return found
        raise RuntimeError("psmux.exe not found in %LOCALAPPDATA%\\Corral\\bin or PATH")
    found = shutil.which("tmux")
    if not found:
        raise RuntimeError("tmux not found in PATH")
    return found


def resolve_tui_bin(explicit: str | None) -> str:
    if explicit:
        p = Path(explicit)
        if not p.is_file():
            raise RuntimeError(f"Explicit --tui-bin not found: {explicit}")
        return str(p)
    if IS_WINDOWS:
        candidates = [
            Path(os.environ.get("LOCALAPPDATA", "")) / "Corral" / "bin" / "corral-tui-rs.exe",
            ROOT / "corral-rs" / "target" / "x86_64-pc-windows-gnu" / "release" / "corral-tui-rs.exe",
            ROOT / "corral-rs" / "target" / "release" / "corral-tui-rs.exe",
        ]
        for c in candidates:
            if c.is_file():
                return str(c)
        found = shutil.which("corral-tui-rs")
        if found:
            return found
        raise RuntimeError("corral-tui-rs.exe not found")
    candidates = [
        ROOT / "corral-rs" / "target" / "release" / "corral-tui-rs",
        ROOT / "corral-rs" / "target" / "debug" / "corral-tui-rs",
        Path.home() / ".local" / "bin" / "corral-tui-rs",
    ]
    for c in candidates:
        if c.is_file() and os.access(c, os.X_OK):
            return str(c)
    found = shutil.which("corral-tui-rs")
    if found:
        return found
    raise RuntimeError("corral-tui-rs binary not found; build with `cargo build -p corral-tui`")


class ControlClient:
    """Persistent `tmux/psmux -C` control-mode client for fast (~1ms) command roundtrips."""

    def __init__(self, bin_path: str, socket: str, session: str):
        self.proc = subprocess.Popen(
            [bin_path, "-L", socket, "-C", "attach-session", "-t", session],
            stdin=subprocess.PIPE,
            stdout=subprocess.PIPE,
            stderr=subprocess.DEVNULL,
        )
        self._responses: queue.Queue[tuple[bool, str]] = queue.Queue()
        self._lock = threading.Lock()
        self._closed = False
        self._thread = threading.Thread(target=self._reader, daemon=True)
        self._thread.start()

        if IS_WINDOWS:
            self.request("display-message -p ok", timeout=3.0)
        else:
            try:
                self._responses.get(timeout=0.5)
            except queue.Empty:
                pass

    def _reader(self) -> None:
        assert self.proc.stdout is not None
        active_guard: str | None = None
        buf: list[str] = []
        for raw in self.proc.stdout:
            line = raw.rstrip(b"\r\n").decode("utf-8", errors="replace")
            if active_guard is not None:
                if line.startswith("%end ") and line[5:].split()[:2] == active_guard.split()[:2]:
                    self._responses.put((True, "\n".join(buf)))
                    active_guard = None
                    buf = []
                elif line.startswith("%error ") and line[7:].split()[:2] == active_guard.split()[:2]:
                    self._responses.put((False, "\n".join(buf)))
                    active_guard = None
                    buf = []
                else:
                    buf.append(line)
            else:
                if line.startswith("%begin "):
                    active_guard = line[7:]
                    buf = []
                elif line.startswith("%exit"):
                    break
        self._closed = True
        self._responses.put((False, ""))

    def request(self, cmd: str, timeout: float = 2.0) -> str | None:
        if self._closed or self.proc.poll() is not None or self.proc.stdin is None:
            return None
        with self._lock:
            try:
                self.proc.stdin.write((cmd + "\n").encode("utf-8"))
                self.proc.stdin.flush()
            except OSError:
                self._closed = True
                return None
            try:
                ok, payload = self._responses.get(timeout=timeout)
                return payload if ok else None
            except queue.Empty:
                return None

    def close(self) -> None:
        self._closed = True
        try:
            if self.proc.stdin:
                self.proc.stdin.write(b"detach-client\n")
                self.proc.stdin.flush()
                self.proc.stdin.close()
        except OSError:
            pass
        try:
            self.proc.wait(timeout=1.0)
        except subprocess.TimeoutExpired:
            self.proc.kill()


class Mux:
    def __init__(self, bin_path: str, socket: str):
        self.bin = bin_path
        self.socket = socket
        self._ctrls: dict[str, ControlClient] = {}

    def attach_control(self, session: str) -> None:
        self.close_control(session)
        try:
            self._ctrls[session] = ControlClient(self.bin, self.socket, session)
        except Exception:
            pass

    def close_control(self, session: str | None = None) -> None:
        if session is not None:
            ctrl = self._ctrls.pop(session, None)
            if ctrl is not None:
                ctrl.close()
        else:
            for ctrl in self._ctrls.values():
                ctrl.close()
            self._ctrls.clear()

    def run(self, args: list[str], *, check: bool = True, timeout: float = 10.0, env: dict[str, str] | None = None) -> subprocess.CompletedProcess[bytes]:
        cmd = [self.bin, "-L", self.socket, *args]
        return subprocess.run(cmd, check=check, timeout=timeout, capture_output=True, env=env)

    def capture(self, session: str) -> str:
        ctrl = self._ctrls.get(session)
        if ctrl is not None:
            out = ctrl.request(f"capture-pane -t {session} -p", timeout=1.5)
            if out is not None:
                return out
        r = self.run(["capture-pane", "-t", session, "-p"], check=False)
        return r.stdout.decode("utf-8", errors="replace")

    def cursor(self, session: str) -> tuple[int, int, int, int, int]:
        fmt = "#{cursor_x}\t#{cursor_y}\t#{cursor_flag}\t#{pane_width}\t#{pane_height}"
        raw = None
        ctrl = self._ctrls.get(session)
        if ctrl is not None:
            raw = ctrl.request(f'display-message -t {session} -p "{fmt}"', timeout=1.5)
        if raw is None:
            r = self.run(["display-message", "-t", session, "-p", fmt], check=False)
            raw = r.stdout.decode("utf-8", errors="replace")
        parts = raw.strip().split("\t")
        if len(parts) < 5:
            return (-1, -1, 0, 0, 0)
        return tuple(int(p) if p.lstrip("-").isdigit() else 0 for p in parts[:5])  # type: ignore[return-value]

    def send_hex(self, session: str, payload: bytes) -> None:
        hex_args = [f"{b:02x}" for b in payload]
        for i in range(0, len(hex_args), 128):
            self.run(["send-keys", "-t", session, "-H", *hex_args[i : i + 128]], check=False)

    def send_text(self, session: str, text: str) -> None:
        if IS_WINDOWS:
            self.run(["send-keys", "-t", session, "-l", text], check=False)
        else:
            self.send_hex(session, text.encode("utf-8"))

    def send_key(self, session: str, key: str) -> None:
        self.run(["send-keys", "-t", session, key], check=False)

    def send_esc(self, session: str) -> None:
        if IS_WINDOWS:
            self.send_hex(session, b"\x1b")
        else:
            self.send_key(session, "Escape")

    def has_session(self, session: str) -> bool:
        ctrl = self._ctrls.get(session)
        if ctrl is not None:
            out = ctrl.request(f"has-session -t {session}", timeout=1.0)
            if out is not None:
                return True
        r = self.run(["has-session", "-t", session], check=False)
        return r.returncode == 0

    def kill_server(self) -> None:
        self.close_control()
        self.run(["kill-server"], check=False, timeout=5.0)


def wait_until(fn: Callable[[], bool], timeout: float = 8.0, interval: float = 0.06) -> bool:
    deadline = time.monotonic() + timeout
    while time.monotonic() < deadline:
        if fn():
            return True
        time.sleep(interval)
    return fn()


def find_pane_coords(screen: str, marker: str) -> tuple[int, int] | None:
    for y, line in enumerate(screen.splitlines()):
        idx = line.find(marker)
        if idx >= 0:
            return (display_width(line[:idx]), y)
    return None


def find_mode_toggle(screen: str) -> tuple[tuple[int, int], tuple[int, int]] | None:
    # New footers render text-only `Chat   TUI` / `Chat   Terminal` immediately
    # left of the close `×`; older builds use framed `Chat │ TUI` / `Chat │ Terminal`
    # (optionally with `>_`). Anchor the new form to the close glyph at the pane
    # footer's right edge so body text cannot match. Calculate terminal columns,
    # not Python character offsets.
    for y, line in reversed(list(enumerate(screen.splitlines()))):
        match = re.search(r"\b(Chat) {3}(Terminal|TUI)(?= {2,}×\s*$)", line)
        if match is None:
            match = re.search(r"\b(Chat) +│ +(?:>_ +)?(Terminal|TUI)(?=\s|\]|$)", line)
        if match:
            return ((display_width(line[:match.start(1)]), y),
                    (display_width(line[:match.start(2)]), y))
    return None


def find_divider_col(screen: str) -> int | None:
    lines = screen.splitlines()
    for y in range(2, min(15, len(lines))):
        idx = lines[y].find("│")
        if idx >= 0:
            return display_width(lines[y][:idx])
    return None


def sgr_click(x0: int, y0: int) -> bytes:
    x, y = x0 + 1, y0 + 1
    return f"\x1b[<0;{x};{y}M\x1b[<0;{x};{y}m".encode("ascii")


def launch_tui_in_outer(
    outer: Mux,
    outer_sess: str,
    tui_bin: str,
    inner_socket: str,
    target_inner_sess: str,
    cache_dir: Path,
    xdg_dir: Path,
    cols: int = 120,
    rows: int = 36,
) -> None:
    if IS_WINDOWS:
        launcher = cache_dir / f"launch_{outer_sess}.cmd"
        launcher.write_text(
            "@echo off\r\n"
            f"set CORRAL_TMUX_SOCKET={inner_socket}\r\n"
            f"set CORRAL_CACHE_DIR={cache_dir}\r\n"
            f"set XDG_CONFIG_HOME={xdg_dir}\r\n"
            f"set CORRAL_ISOLATE_MANAGED_HOSTS=1\r\n"
            f"set CORRAL_DISABLE_KITTY_KEY=1\r\n"
            f"\"{tui_bin}\" --theme dark --read-only --tmux {target_inner_sess}\r\n",
            encoding="utf-8",
        )
        outer.run(
            ["new-session", "-d", "-s", outer_sess, "-x", str(cols), "-y", str(rows), f"cmd.exe /C \"{launcher}\""],
        )
    else:
        cmd = (
            f"CORRAL_TMUX_SOCKET={inner_socket} "
            f"CORRAL_CACHE_DIR={cache_dir} "
            f"XDG_CONFIG_HOME={xdg_dir} "
            f"CORRAL_ISOLATE_MANAGED_HOSTS=1 "
            f"CORRAL_DISABLE_KITTY_KEY=1 "
            f"{tui_bin} --theme dark --read-only --tmux {target_inner_sess}"
        )
        outer.run(["new-session", "-d", "-s", outer_sess, "-x", str(cols), "-y", str(rows), cmd])


def run_local_suite(tui_bin_arg: str | None, *, with_real_pi: bool = False) -> dict:
    t_start = time.monotonic()
    tmux_bin = resolve_tmux_bin()
    tui_bin = resolve_tui_bin(tui_bin_arg)
    py_exe = sys.executable

    run_id = f"{os.getpid()}-{int(time.time() * 1000) % 100000}"
    inner_sock = f"corral-e2e-in-{run_id}"
    outer_sock = f"corral-e2e-out-{run_id}"
    inner = Mux(tmux_bin, inner_sock)
    outer = Mux(tmux_bin, outer_sock)

    tmp_root = Path(tempfile.mkdtemp(prefix="corral-tui-e2e-"))
    cache_dir = tmp_root / "cache"
    xdg_dir = tmp_root / "xdg"
    cache_dir.mkdir(parents=True, exist_ok=True)
    xdg_dir.mkdir(parents=True, exist_ok=True)

    mock_agent_path = tmp_root / "mock_agent.py"
    mock_agent_path.write_text(MOCK_AGENT_SCRIPT, encoding="utf-8")
    normal_scroll_path = tmp_root / "normal_scroll.py"
    normal_scroll_path.write_text(NORMAL_SCROLL_SCRIPT, encoding="utf-8")

    results: list[CaseResult] = []
    mock_sess = "corral-pi-e2e001"
    shell_sess = "corral-shell-e2e002"
    outer_mock = "outer-mock"
    outer_shell = "outer-shell"

    try:
        # Spawn both inner fixtures up front in parallel
        inner.run(["new-session", "-d", "-s", mock_sess, "-x", "80", "-y", "34", f"\"{py_exe}\" -X utf8 \"{mock_agent_path}\""])
        inner.run(["new-session", "-d", "-s", shell_sess, "-x", "80", "-y", "34", f"\"{py_exe}\" \"{normal_scroll_path}\""])
        inner.attach_control(mock_sess)

        ready_inner = wait_until(lambda: "MOCK_AGENT" in inner.capture(mock_sess), timeout=6.0)
        if not ready_inner:
            raise RuntimeError(f"Inner mock agent did not render MOCK_AGENT: {inner.capture(mock_sess)[-300:]!r}")

        # Launch both outer corral-tui-rs instances up front
        launch_tui_in_outer(outer, outer_mock, tui_bin, inner_sock, mock_sess, cache_dir, xdg_dir, cols=120, rows=36)
        launch_tui_in_outer(outer, outer_shell, tui_bin, inner_sock, shell_sess, cache_dir, xdg_dir, cols=120, rows=36)
        if not IS_WINDOWS:
            outer.run(["set-option", "-g", "window-size", "manual"], check=False)
        outer.attach_control(outer_mock)
        outer.attach_control(outer_shell)

        # Exercise the visible footer action, not the default action-menu choice.
        # Require the actual inner PTY marker after clicking Terminal, then round-trip
        # through Chat so a stale outer frame cannot satisfy the remaining checks.
        ready_chat = wait_until(lambda: find_mode_toggle(outer.capture(outer_mock)) is not None, timeout=8.0)
        if not ready_chat:
            raise RuntimeError(f"corral-tui-rs did not render the pane-mode control: {outer.capture(outer_mock)[-400:]!r}")
        if "MOCK_AGENT" in outer.capture(outer_mock):
            raise RuntimeError("Fixture did not start in Chat mode")
        controls = find_mode_toggle(outer.capture(outer_mock))
        assert controls is not None
        outer.send_hex(outer_mock, sgr_click(*controls[1]))
        ready_outer = wait_until(lambda: "MOCK_AGENT" in outer.capture(outer_mock), timeout=8.0)
        if not ready_outer:
            raise RuntimeError(f"corral-tui-rs did not render MOCK_AGENT after clicking Terminal: {outer.capture(outer_mock)[-400:]!r}")
        controls = find_mode_toggle(outer.capture(outer_mock))
        assert controls is not None
        outer.send_hex(outer_mock, sgr_click(*controls[0]))
        def chat_restored() -> bool:
            screen = outer.capture(outer_mock)
            return "Message Pi" in screen and "MOCK_AGENT" not in screen

        if not wait_until(chat_restored, timeout=5.0):
            raise RuntimeError("Clicking Chat did not restore the composer and hide the inner PTY")
        controls = find_mode_toggle(outer.capture(outer_mock))
        assert controls is not None
        outer.send_hex(outer_mock, sgr_click(*controls[1]))
        if not wait_until(lambda: "MOCK_AGENT" in outer.capture(outer_mock), timeout=8.0):
            raise RuntimeError(f"Inner PTY did not return after the Chat → Terminal round trip: {outer.capture(outer_mock)[-550:]!r}; inner={inner.has_session(mock_sess)}")
        results.append(CaseResult("visible_chat_terminal_round_trip", True, round(time.monotonic() - t_start, 3),
                                  "Actual footer clicks reveal, hide, and restore the same mock PTY marker"))
        time.sleep(0.15)

        # Case 1: alt_screen_ime_cursor_anchor
        c_t0 = time.monotonic()
        sample_text = "hi测试"
        outer.send_text(outer_mock, sample_text)
        echoed = wait_until(lambda: f"text={sample_text}" in outer.capture(outer_mock), timeout=5.0)
        time.sleep(0.12)
        scr = outer.capture(outer_mock)
        cx, cy, cflag, pw, ph = outer.cursor(outer_mock)
        prompt_pos = find_pane_coords(scr, f"PROMPT>{sample_text}")
        if echoed and prompt_pos is not None:
            px, py = prompt_pos
            expected_cx = px + display_width(f"PROMPT>{sample_text}")
            ok1 = (cx == expected_cx and cy == py)
            detail1 = f"outer_cursor=({cx},{cy}) expected=({expected_cx},{py}) cflag={cflag} pane=({pw}x{ph})"
        else:
            ok1 = False
            detail1 = f"echoed={echoed} prompt_pos={prompt_pos} outer_cursor=({cx},{cy})"
        results.append(CaseResult("alt_screen_ime_cursor_anchor", ok1, round(time.monotonic() - c_t0, 3), detail1, None if ok1 else scr.splitlines()[-8:]))

        status_pos = find_pane_coords(scr, "MOCK_AGENT")
        pane_x = status_pos[0] + 10 if status_pos else 60
        pane_y = 10

        # Case 2: alt_screen_mouse_wheel_scroll
        c_t0 = time.monotonic()
        wheel_up_seq = f"\x1b[<64;{pane_x + 1};{pane_y + 1}M".encode("ascii")
        wheel_dn_seq = f"\x1b[<65;{pane_x + 1};{pane_y + 1}M".encode("ascii")
        outer.send_hex(outer_mock, wheel_up_seq * 3)
        scrolled_up = wait_until(lambda: bool(re.search(r"scroll=([1-9]\d*)\s+wheel_up=([1-9]\d*)", outer.capture(outer_mock))), timeout=4.0)
        scr_up = outer.capture(outer_mock)
        outer.send_hex(outer_mock, wheel_dn_seq * 6)
        scrolled_dn = wait_until(lambda: bool(re.search(r"scroll=0\s+wheel_up=[1-9]\d*\s+wheel_dn=[1-9]\d*", outer.capture(outer_mock))), timeout=4.0)
        scr_dn = outer.capture(outer_mock)
        ok2 = scrolled_up and scrolled_dn
        m_up = re.search(r"MOCK_AGENT[^\n]*", scr_up)
        m_dn = re.search(r"MOCK_AGENT[^\n]*", scr_dn)
        results.append(CaseResult("alt_screen_mouse_wheel_scroll", ok2, round(time.monotonic() - c_t0, 3), f"up={m_up.group(0).strip() if m_up else 'none'} | dn={m_dn.group(0).strip() if m_dn else 'none'}", None if ok2 else scr_dn.splitlines()[-6:]))

        # Case 3: alt_screen_mouse_click_forward
        c_t0 = time.monotonic()
        outer.send_hex(outer_mock, sgr_click(pane_x, pane_y))
        clicked = wait_until(lambda: bool(re.search(r"clicks=([1-9]\d*)", outer.capture(outer_mock))), timeout=4.0)
        scr_clk = outer.capture(outer_mock)
        m_clk = re.search(r"MOCK_AGENT[^\n]*", scr_clk)
        results.append(CaseResult("alt_screen_mouse_click_forward", clicked, round(time.monotonic() - c_t0, 3), m_clk.group(0).strip() if m_clk else "status missing", None if clicked else scr_clk.splitlines()[-6:]))

        # Case 4: bracketed_paste_and_cjk
        c_t0 = time.monotonic()
        paste_str = "粘贴12"
        expected_text = sample_text + paste_str
        if IS_WINDOWS:
            # Windows ConPTY delivers pasted Unicode via send-keys -l or bracketed paste
            outer.send_hex(outer_mock, b"\x1b[200~")
            outer.send_text(outer_mock, paste_str)
            outer.send_hex(outer_mock, b"\x1b[201~")
        else:
            outer.send_hex(outer_mock, b"\x1b[200~" + paste_str.encode("utf-8") + b"\x1b[201~")
        pasted_ok = wait_until(lambda: f"text={expected_text}" in outer.capture(outer_mock), timeout=4.0)
        time.sleep(0.1)
        scr_p = outer.capture(outer_mock)
        pcx, pcy, _, _, _ = outer.cursor(outer_mock)
        ppos = find_pane_coords(scr_p, f"PROMPT>{expected_text}")
        caret_ok = ppos is not None and pcx == ppos[0] + display_width(f"PROMPT>{expected_text}") and pcy == ppos[1]
        ok4 = pasted_ok and caret_ok
        results.append(CaseResult("bracketed_paste_and_cjk", ok4, round(time.monotonic() - c_t0, 3), f"pasted={pasted_ok} cursor=({pcx},{pcy}) caret_ok={caret_ok}", None if ok4 else scr_p.splitlines()[-8:]))

        # Case 5: special_keys_passthrough (Tab, Up arrow, Backspace, Ctrl+C without killing TUI)
        c_t0 = time.monotonic()
        # Send Tab (0x09), Up arrow (\x1b[A), Backspace (0x7f -> deletes '2'), Ctrl+C (0x03)
        outer.send_hex(outer_mock, b"\x09\x1b[A\x7f\x03")
        keys_ok = wait_until(
            lambda: bool(re.search(r"KEYS tab=[1-9]\d* arrow=[1-9]\d* ctrlc=[1-9]\d* bs=[1-9]\d*", outer.capture(outer_mock))),
            timeout=4.0,
        )
        scr_k = outer.capture(outer_mock)
        mk = re.search(r"KEYS[^\n]*", scr_k)
        # Update expected_text after Backspace deleted the trailing '2'
        if keys_ok:
            expected_text = expected_text[:-1]
        tui_still_alive = outer.has_session(outer_mock)
        ok5 = keys_ok and tui_still_alive
        results.append(CaseResult("special_keys_passthrough", ok5, round(time.monotonic() - c_t0, 3), f"{mk.group(0).strip() if mk else 'missing'} alive={tui_still_alive}", None if ok5 else scr_k.splitlines()[-8:]))

        # Case 6: global_modals_ctrl_f_n_t (Ctrl+F Search, Ctrl+N New session + cursor, Ctrl+T Actions)
        c_t0 = time.monotonic()
        # Ctrl+F
        outer.send_hex(outer_mock, b"\x06")
        f_open = wait_until(lambda: ("Search" in outer.capture(outer_mock) or "搜索" in outer.capture(outer_mock)) and ("Esc" in outer.capture(outer_mock) or "ESC" in outer.capture(outer_mock)), timeout=3.5)
        outer.send_esc(outer_mock)
        f_close = wait_until(lambda: "MOCK_AGENT" in outer.capture(outer_mock) and f"text={expected_text}" in outer.capture(outer_mock), timeout=3.5)
        # Ctrl+N (New session modal)
        outer.send_hex(outer_mock, b"\x0e")
        n_open = wait_until(lambda: "New session" in outer.capture(outer_mock) and ("Esc" in outer.capture(outer_mock) or "Enter" in outer.capture(outer_mock)), timeout=3.5)
        time.sleep(0.15)
        ncx, ncy, _, _, _ = outer.cursor(outer_mock)
        n_cursor_in_modal = (5 <= ncx <= 115) and (2 <= ncy <= 34)
        outer.send_esc(outer_mock)
        n_close = wait_until(lambda: "Esc" not in outer.capture(outer_mock), timeout=3.5)
        time.sleep(0.2)
        # Ctrl+T (Actions modal)
        outer.send_hex(outer_mock, b"\x14")
        def _actions_modal_open() -> bool:
            cap = outer.capture(outer_mock)
            return ("This session" in cap or "Delete session" in cap) and ("Esc Cancel" in cap or "Esc Close" in cap)
        t_open = wait_until(_actions_modal_open, timeout=3.5)
        outer.send_esc(outer_mock)
        t_close = wait_until(lambda: "Esc" not in outer.capture(outer_mock) and f"text={expected_text}" in outer.capture(outer_mock), timeout=3.5)
        ok6 = all([f_open, f_close, n_open, n_cursor_in_modal, n_close, t_open, t_close])
        results.append(CaseResult("global_modals_ctrl_f_n_t", ok6, round(time.monotonic() - c_t0, 3), f"F=({f_open},{f_close}) N=({n_open},{n_cursor_in_modal},{n_close}) T=({t_open},{t_close})", None if ok6 else outer.capture(outer_mock).splitlines()[:12]))

        # Case 7: sidebar_filter_and_toggle (click Filter input, type, verify cursor inside sidebar, Esc, collapse & expand sidebar)
        c_t0 = time.monotonic()
        scr_sb = outer.capture(outer_mock)
        flt_pos = find_pane_coords(scr_sb, "/ Filter")
        sb_ok = False
        sb_detail = "filter bar not found"
        if flt_pos is not None:
            fx, fy = flt_pos
            outer.send_hex(outer_mock, sgr_click(fx + 2, fy))
            time.sleep(0.1)
            outer.send_text(outer_mock, "e2e")
            flt_typed = wait_until(lambda: "e2e" in outer.capture(outer_mock).splitlines()[fy], timeout=3.0)
            fcx, fcy, _, _, _ = outer.cursor(outer_mock)
            flt_cursor_ok = (fcy == fy and fx < fcx < 38)
            # Esc exits filter input and clears query
            outer.send_hex(outer_mock, b"\x1b")
            time.sleep(0.1)
            # Collapse sidebar via clicking `◀` button in top bar
            tog_pos = find_pane_coords(outer.capture(outer_mock), "◀")
            collapsed = False
            expanded = False
            if tog_pos is not None:
                outer.send_hex(outer_mock, sgr_click(tog_pos[0], tog_pos[1]))
                collapsed = wait_until(lambda: "▶" in outer.capture(outer_mock) and "+ New session" not in outer.capture(outer_mock), timeout=3.0)
                tog2 = find_pane_coords(outer.capture(outer_mock), "▶")
                if tog2 is not None:
                    outer.send_hex(outer_mock, sgr_click(tog2[0], tog2[1]))
                    expanded = wait_until(lambda: "+ New session" in outer.capture(outer_mock), timeout=3.0)
            # Click back into right pane to restore pane focus
            outer.send_hex(outer_mock, sgr_click(pane_x, pane_y))
            time.sleep(0.1)
            sb_ok = flt_typed and flt_cursor_ok and collapsed and expanded
            sb_detail = f"typed={flt_typed} cursor=({fcx},{fcy})@{fy} collapsed={collapsed} expanded={expanded}"
        results.append(CaseResult("sidebar_filter_and_toggle", sb_ok, round(time.monotonic() - c_t0, 3), sb_detail, None if sb_ok else outer.capture(outer_mock).splitlines()[:8]))

        # Case 8: sidebar_resizer_drag (drag divider │ +8 cols right, verify divider moved & inner pane still renders)
        c_t0 = time.monotonic()
        scr_r0 = outer.capture(outer_mock)
        div0 = find_divider_col(scr_r0)
        drag_ok = False
        drag_detail = f"div0={div0}"
        if div0 is not None:
            dy = 8
            target_x = div0 + 8
            drag_seq = (
                f"\x1b[<0;{div0 + 1};{dy + 1}M"
                f"\x1b[<32;{div0 + 5};{dy + 1}M"
                f"\x1b[<32;{target_x + 1};{dy + 1}M"
                f"\x1b[<0;{target_x + 1};{dy + 1}m"
            ).encode("ascii")
            outer.send_hex(outer_mock, drag_seq)
            moved = wait_until(lambda: (find_divider_col(outer.capture(outer_mock)) or 0) >= div0 + 5, timeout=3.5)
            div1 = find_divider_col(outer.capture(outer_mock))
            # Drag back to original width so subsequent layout stays clean
            if div1 is not None:
                back_seq = (
                    f"\x1b[<0;{div1 + 1};{dy + 1}M"
                    f"\x1b[<32;{div0 + 1};{dy + 1}M"
                    f"\x1b[<0;{div0 + 1};{dy + 1}m"
                ).encode("ascii")
                outer.send_hex(outer_mock, back_seq)
                wait_until(lambda: (find_divider_col(outer.capture(outer_mock)) or 999) <= div0 + 2, timeout=3.0)
            div2 = find_divider_col(outer.capture(outer_mock))
            still_ok = wait_until(lambda: "MOCK_AGENT" in outer.capture(outer_mock), timeout=3.0)
            drag_ok = moved and still_ok
            drag_detail = f"div={div0}->{div1}->{div2} still_ok={still_ok}"
        results.append(CaseResult("sidebar_resizer_drag", drag_ok, round(time.monotonic() - c_t0, 3), drag_detail))

        # Case 9: split_pane_open_and_close (adaptive topbar: `+ New pane ▾` menu OR inline `Terminal` chip)
        c_t0 = time.monotonic()
        scr_sp = outer.capture(outer_mock)
        collapsed_np = find_pane_coords(scr_sp, "+ New pane ▾")
        inline_term = find_pane_coords(scr_sp, "Terminal")
        np_pos = collapsed_np or inline_term
        split_ok = False
        split_detail = "topbar split trigger not found"
        if collapsed_np is not None:
            outer.send_hex(outer_mock, sgr_click(collapsed_np[0] + 3, collapsed_np[1]))
            menu_open = wait_until(
                lambda: any(("╭" in l or "┌" in l or "▎ Terminal" in l) for l in outer.capture(outer_mock).splitlines()[1:10]),
                timeout=3.5,
            )
            time.sleep(0.08)
            outer.send_key(outer_mock, "Enter")
            split_opened = wait_until(
                lambda: outer.capture(outer_mock).splitlines()[-2].count("×") >= 2,
                timeout=6.0,
            )
        elif inline_term is not None:
            menu_open = True
            outer.send_hex(outer_mock, sgr_click(inline_term[0] + 2, inline_term[1]))
            split_opened = wait_until(
                lambda: outer.capture(outer_mock).splitlines()[-2].count("×") >= 2,
                timeout=6.0,
            )
        else:
            menu_open = False
            split_opened = False
        if np_pos is not None:
            if split_opened:
                wait_until(
                    lambda: "Launching" not in outer.capture(outer_mock) and "Starting" not in outer.capture(outer_mock),
                    timeout=3.0,
                )
                time.sleep(0.25)
            scr_sp2 = outer.capture(outer_mock)
            footer_bar = scr_sp2.splitlines()[-2] if len(scr_sp2.splitlines()) >= 2 else ""
            # Click the rightmost `×` on the pane footer row to close the newly opened split pane
            closed_back = False
            if split_opened:
                last_x_idx = footer_bar.rfind("×")
                if last_x_idx >= 0:
                    close_x = display_width(footer_bar[:last_x_idx])
                    close_y = len(scr_sp2.splitlines()) - 2
                    outer.send_hex(outer_mock, sgr_click(close_x, close_y))
                    closed_back = wait_until(
                        lambda: outer.capture(outer_mock).splitlines()[-2].count("×") == 1
                        and "MOCK_AGENT" in outer.capture(outer_mock),
                        timeout=4.0,
                    )
            if closed_back:
                outer.send_hex(outer_mock, sgr_click(pane_x, pane_y))
                time.sleep(0.1)
            split_ok = menu_open and split_opened and closed_back
            split_detail = f"np={np_pos} menu={menu_open} opened={split_opened} closed_back={closed_back}"
        results.append(CaseResult("split_pane_open_and_close", split_ok, round(time.monotonic() - c_t0, 3), split_detail, None if split_ok else outer.capture(outer_mock).splitlines()[:8]))

        # Case 10: normal_screen_scrollback_wheel
        c_t0 = time.monotonic()
        saw_bottom = wait_until(lambda: "HIST-100" in outer.capture(outer_shell), timeout=6.0)
        h_pos = find_pane_coords(outer.capture(outer_shell), "HIST-100")
        sx = (h_pos[0] + 5) if h_pos else 60
        sy = 10
        w_up = f"\x1b[<64;{sx + 1};{sy + 1}M".encode("ascii")
        w_dn = f"\x1b[<65;{sx + 1};{sy + 1}M".encode("ascii")
        outer.send_hex(outer_shell, w_up * 6)
        saw_earlier = wait_until(lambda: "HIST-100" not in outer.capture(outer_shell) and "HIST-0" in outer.capture(outer_shell), timeout=4.0)
        outer.send_hex(outer_shell, w_dn * 8)
        returned_bottom = wait_until(lambda: "HIST-100" in outer.capture(outer_shell), timeout=4.0)
        ok10 = saw_bottom and saw_earlier and returned_bottom
        results.append(CaseResult("normal_screen_scrollback_wheel", ok10, round(time.monotonic() - c_t0, 3), f"saw_bottom={saw_bottom} saw_earlier={saw_earlier} returned_bottom={returned_bottom}", None if ok10 else outer.capture(outer_shell).splitlines()[-8:]))

        # Case 11: resize_and_quit_keepalive
        c_t0 = time.monotonic()
        def resize_outer(w: int, h: int) -> None:
            if not IS_WINDOWS and outer_mock in outer._ctrls:
                outer._ctrls[outer_mock].request(f"refresh-client -C {w},{h}", timeout=1.0)
            outer.run(["resize-window", "-t", outer_mock, "-x", str(w), "-y", str(h)], check=False)
        resize_outer(96, 28)
        time.sleep(0.25)
        resized_ok = wait_until(lambda: "MOCK_AGENT" in outer.capture(outer_mock), timeout=4.0)
        resized_snap = outer.capture(outer_mock)
        resize_outer(120, 36)
        time.sleep(0.25)
        restored_ok = wait_until(lambda: f"PROMPT>{expected_text}" in outer.capture(outer_mock), timeout=4.0)
        cx2, cy2, _, _, _ = outer.cursor(outer_mock)
        pos2 = find_pane_coords(outer.capture(outer_mock), f"PROMPT>{expected_text}")
        cursor_ok_after_resize = pos2 is not None and cx2 == pos2[0] + display_width(f"PROMPT>{expected_text}") and cy2 == pos2[1]
        outer.close_control(outer_mock)
        outer.send_key(outer_mock, "C-q")
        exited = wait_until(lambda: not outer.has_session(outer_mock), timeout=5.0)
        inner_alive = inner.has_session(mock_sess)
        ok11 = resized_ok and restored_ok and cursor_ok_after_resize and exited and inner_alive
        results.append(CaseResult("resize_and_quit_keepalive", ok11, round(time.monotonic() - c_t0, 3), f"resized={resized_ok} restored={restored_ok} cursor_after_resize={cursor_ok_after_resize}({cx2},{cy2}) exited={exited} inner_alive={inner_alive}", None if ok11 else (resized_snap.splitlines()[-6:] if not resized_ok else None)))

        # Case 12 (optional): real_pi_smoke
        if with_real_pi:
            c_t0 = time.monotonic()
            pi_bin = shutil.which("pi.cmd" if IS_WINDOWS else "pi") or shutil.which("pi")
            if not pi_bin and IS_WINDOWS:
                cand = Path(os.environ.get("APPDATA", "")) / "npm" / "pi.cmd"
                if cand.is_file():
                    pi_bin = str(cand)
            if not pi_bin:
                results.append(CaseResult("real_pi_smoke", False, 0.0, "pi binary not found in PATH"))
            else:
                pi_sess = "corral-pi-e2ereal"
                outer_pi = "outer-pi"
                pi_cmd = f'cmd.exe /C "{pi_bin}"' if IS_WINDOWS and pi_bin.lower().endswith(".cmd") else f'"{pi_bin}"'
                inner.run(["new-session", "-d", "-s", pi_sess, "-x", "80", "-y", "34", pi_cmd])
                pi_ready = wait_until(lambda: "────────" in inner.capture(pi_sess), timeout=10.0)
                if not pi_ready:
                    results.append(CaseResult("real_pi_smoke", False, round(time.monotonic() - c_t0, 3), "real pi did not render composer border"))
                else:
                    launch_tui_in_outer(outer, outer_pi, tui_bin, inner_sock, pi_sess, cache_dir, xdg_dir, cols=120, rows=36)
                    outer.attach_control(outer_pi)
                    tui_pi_ready = wait_until(lambda: "────────" in outer.capture(outer_pi), timeout=8.0)
                    time.sleep(0.3)
                    outer.send_text(outer_pi, "hi测试")
                    pi_echo = wait_until(lambda: "hi测试" in outer.capture(outer_pi), timeout=5.0)
                    time.sleep(0.15)
                    pi_scr = outer.capture(outer_pi)
                    pcx, pcy, _, pw, _ = outer.cursor(outer_pi)
                    ppos = find_pane_coords(pi_scr, "hi测试")
                    pi_cur_ok = ppos is not None and pcx == ppos[0] + display_width("hi测试") and pcy == ppos[1] and pcx < pw - 2
                    ok12 = tui_pi_ready and pi_echo and pi_cur_ok
                    results.append(CaseResult("real_pi_smoke", ok12, round(time.monotonic() - c_t0, 3), f"ready={tui_pi_ready} echo={pi_echo} cursor=({pcx},{pcy}) expected=({ppos[0] + display_width('hi测试') if ppos else -1},{ppos[1] if ppos else -1})", None if ok12 else pi_scr.splitlines()[-8:]))

    finally:
        outer.kill_server()
        inner.kill_server()
        shutil.rmtree(tmp_root, ignore_errors=True)

    all_ok = all(r.ok for r in results)
    return {
        "ok": all_ok,
        "platform": "windows" if IS_WINDOWS else sys.platform,
        "tmux_bin": tmux_bin,
        "tui_bin": tui_bin,
        "elapsed_sec": round(time.monotonic() - t_start, 2),
        "passed": sum(1 for r in results if r.ok),
        "total": len(results),
        "cases": [asdict(r) for r in results],
    }


def run_remote_win(ssh_host: str, tui_bin_arg: str | None, *, with_real_pi: bool = False) -> dict:
    tag = f"{os.getpid()}_{int(time.time() * 1000) % 100000}"
    remote_rel = f"corral_tui_e2e_{tag}.py"
    scp = subprocess.run(
        ["scp", "-q", "-o", "ConnectTimeout=5", "-o", "BatchMode=yes", str(Path(__file__)), f"{ssh_host}:{remote_rel}"],
        capture_output=True,
        timeout=20,
    )
    if scp.returncode != 0:
        return {
            "ok": False,
            "platform": f"ssh:{ssh_host}",
            "error": f"scp failed (rc={scp.returncode}): {scp.stderr.decode('utf-8', errors='replace')}",
            "cases": [],
        }
    extra_arg = f' --tui-bin "{tui_bin_arg}"' if tui_bin_arg else ""
    if with_real_pi:
        extra_arg += " --with-real-pi"
    remote_cmd = f"python -X utf8 {remote_rel} --target local --json{extra_arg}; Remove-Item {remote_rel} -Force -EA SilentlyContinue"
    proc = subprocess.run(
        ["ssh", "-o", "ConnectTimeout=5", "-o", "BatchMode=yes", ssh_host, remote_cmd],
        capture_output=True,
        timeout=120,
    )
    stdout = proc.stdout.decode("utf-8", errors="replace").strip()
    stderr = proc.stderr.decode("utf-8", errors="replace").strip()
    idx = stdout.find("{")
    if idx >= 0:
        return json.loads(stdout[idx:])
    return {
        "ok": False,
        "platform": f"ssh:{ssh_host}",
        "error": f"Remote runner failed (rc={proc.returncode}): {stdout[-400:]} | {stderr[-400:]}",
        "cases": [],
    }


def print_human(report: dict) -> None:
    if "targets" in report:
        for t in report["targets"]:
            print_human(t)
        print(f"\nOVERALL: {'PASS' if report['ok'] else 'FAIL'}")
        return
    plat = report.get("platform", "unknown")
    print(f"=== Corral TUI Real-PTY E2E [{plat}] ({report.get('passed', 0)}/{report.get('total', 0)} passed in {report.get('elapsed_sec', 0)}s) ===")
    if "error" in report:
        print(f"  ERROR: {report['error']}")
    for c in report.get("cases", []):
        mark = "✓" if c["ok"] else "✗"
        print(f"  {mark} {c['name']} ({c['seconds']}s) — {c['detail']}")
        if not c["ok"] and c.get("snapshot_tail"):
            for line in c["snapshot_tail"]:
                print(f"      | {line}")


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(description="Real-PTY E2E test suite for corral-tui-rs")
    parser.add_argument(
        "--target",
        default="local",
        help="Execution target: 'local', 'ssh:<host>' (e.g. 'ssh:win'), or 'all' (local + ssh:win)",
    )
    parser.add_argument("--tui-bin", help="Explicit path to corral-tui-rs binary")
    parser.add_argument("--with-real-pi", action="store_true", help="Include real `pi` CLI cursor/IME smoke test")
    parser.add_argument("--json", action="store_true", help="Emit JSON report")
    args = parser.parse_args(argv)

    if args.target == "local":
        report = run_local_suite(args.tui_bin, with_real_pi=args.with_real_pi)
    elif args.target.startswith("ssh:"):
        report = run_remote_win(args.target.split(":", 1)[1], args.tui_bin, with_real_pi=args.with_real_pi)
    elif args.target == "all":
        with ThreadPoolExecutor(max_workers=2) as pool:
            f_local = pool.submit(run_local_suite, args.tui_bin, with_real_pi=args.with_real_pi)
            f_win = pool.submit(run_remote_win, "win", None, with_real_pi=args.with_real_pi)
            local_rep = f_local.result()
            win_rep = f_win.result()
        report = {
            "ok": bool(local_rep.get("ok") and win_rep.get("ok")),
            "targets": [local_rep, win_rep],
        }
    else:
        print(f"Unsupported --target: {args.target}", file=sys.stderr)
        return 2

    if args.json:
        print(json.dumps(report, ensure_ascii=IS_WINDOWS, indent=2))
    else:
        print_human(report)
    return 0 if report.get("ok") else 1


if __name__ == "__main__":
    sys.exit(main())
