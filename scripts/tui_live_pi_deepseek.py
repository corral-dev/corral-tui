#!/usr/bin/env python3
"""One opt-in Corral TUI → native Pi → DeepSeek turn, or an offline streaming fixture.

From the Corral CLI checkout, with a built Corral and Pi/tmux installed:
    python3 scripts/tui_live_pi_deepseek.py --offline-fixture
    python3 scripts/tui_live_pi_deepseek.py --offline-fixture --scenario stream
    python3 scripts/tui_live_pi_deepseek.py --live-pi-deepseek --go-position 2

The marker checks Working, one turn, native transcript and a fresh Corral reopen.
The optional long case additionally requires partial assistant text in Corral Chat.
Live mode consumes existing OpenCode Go quota only and will not switch accounts.
This script is not invoked by default CI.
"""

from __future__ import annotations

import argparse
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
import json
import os
from pathlib import Path
import re
import shlex
import shutil
import subprocess
import tempfile
import threading
import time
import uuid

from tui_e2e import IS_WINDOWS, Mux, find_pane_coords, resolve_tmux_bin, resolve_tui_bin, sgr_click, wait_until

GO_MODEL = "opencode-go/deepseek-v4.1-flash"
REPLY = "CORRAL_SMOKE_DONE"
PROMPT = "Reply with only the result of joining CORRAL, SMOKE, and DONE with underscores."
STREAM_PROMPT = (
    "Print 16 lines: CORRAL STREAM NN alpha bravo charlie delta echo foxtrot golf hotel. "
    "NN runs 01–16. Final line joins CORRAL, SMOKE and DONE with underscores."
)
WORKING = ("Working…", "Working...", "处理中…", "処理中…")
MAX_OUTPUT = 48
TIMEOUT = 30


class SmokeFailure(Exception):
    pass


def require(predicate, message):
    if not predicate:
        raise SmokeFailure(message)


def go_preflight(account, position=None):
    """Read only status metadata; never print account details or export credentials."""
    subswap = shutil.which("subswap")
    require(subswap is not None, "Subswap CLI is not on PATH")
    result = subprocess.run([subswap, "status", "--json", "--no-metrics"],
                            capture_output=True, timeout=6, check=False)
    require(result.returncode == 0, "Cannot read cached Subswap status")
    data = json.loads(result.stdout)
    pool = [a for a in data["accounts"] if a.get("provider") == "pi" and a.get("channel") == "opencode-go"]
    if account:
        selected = [a for a in pool if account in (a.get("id"), a.get("display_label"))]
        require(len(selected) == 1, "Explicit label/ID must match one existing Pi OpenCode Go account")
    elif position is not None:
        require(1 <= position <= len(pool), "Go position not present in Subswap status Pi section")
        selected = [pool[position - 1]]
    else:
        active = [a for a in pool if a.get("active") is True]
        require(len(active) == 1, f"Go pool has {len(pool)} account(s), {len(active)} active; "
                "pass --go-position from Subswap status or --account with an exact Go label")
        selected = active
    chosen = selected[0]
    require(chosen.get("fetch_state") == "ready",
            "Selected account quota snapshot is missing or stale; refusing a live request")
    windows = chosen.get("quotas", [])
    require(any(q.get("window") == "month" and isinstance(q.get("used"), (int, float))
                and isinstance(q.get("limit"), (int, float)) and 0 <= q["used"] < q["limit"]
                for q in windows), "Positive monthly Go quota could not be verified")
    require(not any(q.get("status") in {"exhausted", "error", "failed"} or
                    (isinstance(q.get("used"), (int, float)) and
                     isinstance(q.get("limit"), (int, float)) and
                     q["limit"] > 0 and q["used"] >= q["limit"])
                    for q in windows), "Selected account has an exhausted or unusable quota window")
    account_id = chosen.get("id")
    require(isinstance(account_id, str) and account_id and not account_id.startswith("-"),
            "Selected Pi account has no usable local reference")
    # Native subprocess-only isolation; never export or inspect its credential.
    return [subswap, "run", "pi", f"pi/{account_id}", "--"]


def entries(path):
    try:
        lines = path.read_text(encoding="utf-8").splitlines()
    except FileNotFoundError:
        return []
    records = []
    for line in lines:
        try:
            records.append(json.loads(line))
        except json.JSONDecodeError:
            # Pi can still be writing the final line on this polling tick.
            pass
    return records


def message_text(message):
    content = message.get("content", "")
    if isinstance(content, str):
        return content
    return "".join(part.get("text", "") for part in content if part.get("type") == "text")


def provider_failure(message):
    text = str(message.get("errorMessage", "")).lower()
    if "429" in text or "quota" in text or "rate limit" in text:
        return "provider quota/rate limit"
    if "401" in text or "403" in text or "auth" in text or "credential" in text:
        return "provider authentication/permission"
    if "timeout" in text or "network" in text:
        return "provider transport/timeout"
    return "native Pi/model error or aborted turn"


def fixture_provider(streaming):
    """A real HTTP SSE stream on loopback, with no upstream credentials or traffic."""
    calls = []

    class Handler(BaseHTTPRequestHandler):
        def log_message(self, *_args):
            pass

        def do_POST(self):
            payload = json.loads(self.rfile.read(int(self.headers["Content-Length"])))
            calls.append(payload)
            self.send_response(200)
            self.send_header("Content-Type", "text/event-stream")
            self.end_headers()
            if streaming:
                lines = [f"CORRAL STREAM {n:02} alpha bravo charlie delta echo foxtrot golf hotel\n"
                         for n in range(1, 17)]
                frames = [(text, None) for text in [*lines, REPLY]] + [("", "stop")]
            else:
                frames = [("CORRAL_", None), ("SMOKE_", None), ("DONE", None), ("", "stop")]
            for text, reason in frames:
                frame = {"id": "smoke-fixture", "object": "chat.completion.chunk", "created": 0,
                         "model": "smoke", "choices": [{"index": 0, "delta": {"content": text},
                                                       "finish_reason": reason}]}
                self.wfile.write(("data: " + json.dumps(frame) + "\n\n").encode())
                self.wfile.flush()
                if reason is None:
                    time.sleep(0.18 if streaming else 0.35)
            self.wfile.write(b"data: [DONE]\n\n")

    server = ThreadingHTTPServer(("127.0.0.1", 0), Handler)
    threading.Thread(target=server.serve_forever, daemon=True).start()
    return server, calls


def run(args):
    require(not IS_WINDOWS, "This smoke currently requires Unix tmux")
    delegated_launch = go_preflight(args.account, args.go_position) if args.live_pi_deepseek else None
    pi = shutil.which("pi")
    require(pi is not None, "Pi executable was not found")
    mux = resolve_tmux_bin()
    tui = str(Path(resolve_tui_bin(args.tui_bin)).resolve())
    streaming = args.scenario == "stream"
    prompt = STREAM_PROMPT if streaming else PROMPT
    draft_prefix = "Print 16 lines" if streaming else "Reply with only"
    max_tokens = 384 if streaming else MAX_OUTPUT
    partial_marker = re.compile(r"CORRAL STREAM [0-9]{2} alpha" if streaming else "CORRAL_")

    def expected_reply(text):
        if not streaming:
            return text.strip() == REPLY
        lines = text.strip().splitlines()
        return len(lines) == 17 and lines[-1] == REPLY and all(
            line == f"CORRAL STREAM {idx:02} alpha bravo charlie delta echo foxtrot golf hotel"
            for idx, line in enumerate(lines[:-1], 1)
        )

    run_id = uuid.uuid4().hex[:12]
    inner, outer = Mux(mux, f"corral-smoke-in-{run_id}"), Mux(mux, f"corral-smoke-out-{run_id}")
    hosted = f"corral-pi-{run_id}"
    outer_name = "corral-smoke"
    server = None
    calls = []
    with tempfile.TemporaryDirectory(prefix="corral-pi-tui-smoke-") as work:
        root = Path(work)
        project, agent, fake_home = root / "project", root / "agent", root / "home"
        for directory in (project, agent, fake_home, root / "cache", root / "config", root / "state", root / "data"):
            directory.mkdir()
        (agent / "settings.json").write_text(json.dumps({
            "retry": {"enabled": False},
            "compaction": {"enabled": False},
            "quietStartup": True, "hideThinkingBlock": True,
        }))
        if args.offline_fixture:
            server, calls = fixture_provider(streaming)
            identity = "fixture/smoke"
            endpoint = f"http://127.0.0.1:{server.server_port}/v1"
            (agent / "models.json").write_text(json.dumps({"providers": {"fixture": {
                "baseUrl": endpoint, "api": "openai-completions", "apiKey": "fixture",
                "models": [{"id": "smoke", "maxTokens": max_tokens}],
            }}}))
        else:
            identity = GO_MODEL
        provider, model = identity.split("/", 1)
        session = str(uuid.uuid4())
        guard = root / "request-limit.ts"
        receipt = root / "safe-receipt.jsonl"
        guard.write_text(fr"""
import {{ appendFileSync }} from "node:fs";
export default function(pi) {{
  const upstream = globalThis.fetch;
  let sent = false;
  const record = (event, detail = {{}}) =>
    appendFileSync({json.dumps(str(receipt))}, JSON.stringify({{ event, ...detail }}) + "\n",
                   {{ mode: 0o600 }});
  pi.on("session_start", (_event, ctx) => record("session_start", {{
    expected_model: ctx.model?.provider === {json.dumps(provider)} &&
                    ctx.model?.id === {json.dumps(model)}
  }}));
  pi.on("input", (event) => record("pi_input", {{
    expected_prompt: event.text === {json.dumps(prompt)}
  }}));
  const allowedOrigin = {json.dumps(endpoint if args.offline_fixture else "https://opencode.ai")};
  globalThis.fetch = function(input, init) {{
    const url = new URL(typeof input === "string" || input instanceof URL ? input : input.url);
    const allowed = new URL(allowedOrigin);
    const prefix = allowed.hostname === "127.0.0.1" ? "/v1/" : "/inference/go/";
    if (url.origin !== allowed.origin || !url.pathname.startsWith(prefix) || sent ||
        (init?.method ?? input?.method ?? "GET").toUpperCase() !== "POST") {{
      record("http_blocked");
      throw new Error("Corral smoke refused unexpected or repeated HTTP request");
    }}
    const body = typeof init?.body === "string" ? JSON.parse(init.body) : undefined;
    if (body?.model !== {json.dumps(model)} || body?.max_tokens !== {max_tokens}) {{
      record("http_bad_payload");
      throw new Error("Corral smoke refused incorrect model or missing output cap");
    }}
    sent = true;
    record("http_dispatch");
    return upstream(input, init).then(
      (response) => {{ record("http_status", {{ status: response.status }}); return response; }},
      (error) => {{ record("http_error"); throw error; }}
    );
  }};
  pi.on("before_provider_request", (event) => {{
    record("pi_request_prepared");
    const payload = {{ ...event.payload }};
    delete payload.max_tokens;
    delete payload.max_completion_tokens;
    payload.max_tokens = {max_tokens};
    return payload;
  }});
}}
""")
        pi_argv = [pi, "--agent-dir", str(agent), "--session-id", session,
                   "--model", model, "--provider", provider, "--thinking", "off",
                   "--no-tools", "--no-mcp", "--no-context-files", "--no-prompt-templates",
                   "--no-themes", "--no-skills", "--no-approve", "--no-extensions",
                   "--system-prompt", "Answer this short text-only test. No tools.",
                   "--extension", str(guard)]
        if delegated_launch:
            pi_argv = [*delegated_launch, *pi_argv[1:]]
        outer_env = {
            "HOME": str(fake_home), "XDG_CACHE_HOME": str(root / "cache"),
            "XDG_CONFIG_HOME": str(root / "config"), "XDG_STATE_HOME": str(root / "state"),
            "XDG_DATA_HOME": str(root / "data"),
            "CORRAL_CACHE_DIR": str(root / "cache"), "CORRAL_STATE_DIR": str(root / "state"),
            "CORRAL_TMUX_SOCKET": inner.socket, "CORRAL_ISOLATE_MANAGED_HOSTS": "1",
            "CORRAL_DISABLE_KITTY_KEY": "1", "CORRAL_DISABLE_UPDATE_CHECK": "1",
            "CORRAL_DISABLE_DEFAULT_PLUGIN_BOOTSTRAP": "1",
            "CORRAL_SKILLS_AUTO": "0", "PI_CODING_AGENT_DIR": str(agent),
            "LANG": "en_US.UTF-8", "LC_ALL": "en_US.UTF-8",
        }

        def launch(attach):
            command = shlex.join(["env", *[f"{k}={v}" for k, v in outer_env.items()], tui, "--theme", "dark", *attach])
            outer.run(["new-session", "-d", "-s", outer_name, "-c", str(project), "-x", "120", "-y", "38", command])
            outer.attach_control(outer_name)

        def native_records():
            # Both early fixture headers and final messages stay inside the private Pi agent dir.
            return [row for source in agent.glob("sessions/**/*.jsonl") for row in entries(source)]

        def receipt_items():
            return entries(receipt)

        def receipt_summary():
            raw = receipt_items()
            count = lambda event: sum(row.get("event") == event for row in raw)
            status = [r["status"] for r in raw
                      if r.get("event") == "http_status" and type(r.get("status")) is int]
            has_expected_model = any(r.get("event") == "session_start" and r.get("expected_model") is True for r in raw)
            pi_input = sum(r.get("event") == "pi_input" and r.get("expected_prompt") is True for r in raw)
            return (f"pi_model_match={has_expected_model} pi_input={pi_input} "
                    f"prepared={count('pi_request_prepared')} dispatched={count('http_dispatch')} "
                    f"http_status={status} transport_errors={count('http_error')} "
                    f"blocked={count('http_blocked') + count('http_bad_payload')}")

        try:
            inner.run(["new-session", "-d", "-s", hosted, "-c", str(project), "-x", "96", "-y", "34", shlex.join(["env", "CORRAL_SKILLS_AUTO=0", *pi_argv])])
            inner.attach_control(hosted)
            require(wait_until(lambda: any(row.get("event") == "session_start" for row in receipt_items()), timeout=10),
                    "Pi did not produce the synthetic session-start receipt")
            require(any(row.get("event") == "session_start" and row.get("expected_model") is True
                        for row in receipt_items()), f"Pi did not select expected provider/model ({identity})")
            require(wait_until(lambda: "────────" in inner.capture(hosted), timeout=10), "Pi did not open its composer")
            launch(["--tmux", hosted])
            def composer_coords():
                screen = outer.capture(outer_name)
                return next((found for token in ("Message Pi", "给 Pi 发消息", "Pi にメッセージ")
                             if (found := find_pane_coords(screen, token))), None)

            require(wait_until(lambda: composer_coords() is not None, timeout=12), "Corral chat composer did not open")
            coords = composer_coords()
            require(coords is not None, "Corral chat composer disappeared")
            x, y = coords
            outer.send_hex(outer_name, sgr_click(x, y))
            outer.send_hex(outer_name, b"\x1b[200~" + prompt.encode("utf-8") + b"\x1b[201~")

            def draft_visible():
                screen = outer.capture(outer_name)
                return draft_prefix in screen or "with underscores." in " ".join(screen.split())

            require(wait_until(draft_visible, timeout=4), "Corral chat did not receive the draft")
            outer.send_key(outer_name, "Enter")  # exactly one submission; no retries
            started = time.monotonic()
            working, partial, final = False, False, False
            pi_partial = False
            native_terminal = None
            terminal_row_prefixes = set()

            def completed():
                nonlocal working, partial, final, pi_partial, native_terminal
                screen = outer.capture(outer_name)
                if streaming and not final:
                    pi_screen = inner.capture(hosted)
                    if REPLY not in pi_screen:
                        for row in pi_screen.splitlines():
                            hit = partial_marker.search(row)
                            if hit is not None:
                                pi_partial = True
                                prefix = row[:hit.start()]
                                # Record layout only; not the runtime output or any account data.
                                terminal_row_prefixes.add(f"whitespace={len(prefix)-len(prefix.rstrip())},"
                                                          f"bullet={prefix.strip() in ('⏺', '•', '●')},"
                                                          f"indent={len(prefix)-len(prefix.lstrip())}")
                screen_final = REPLY in screen
                if not final and not screen_final:
                    working |= any(token in screen for token in WORKING)
                    partial |= partial_marker.search(screen) is not None
                final |= screen_final
                assistants = [row["message"] for row in native_records() if row.get("type") == "message"
                              and row.get("message", {}).get("role") == "assistant"]
                for message in assistants:
                    require((message.get("provider"), message.get("model")) == (provider, model),
                            "Pi recorded a different provider/model; no fallback accepted")
                    reason = message.get("stopReason")
                    native_terminal = reason if reason in ("stop", "end_turn", "error", "aborted", "length", "toolUse") else "unknown"
                    if reason in {"error", "aborted"}:
                        raise SmokeFailure(provider_failure(message))
                    if reason == "length":
                        raise SmokeFailure("Pi stopped at the bounded output cap; exact transcript incomplete")
                    if reason in {"stop", "end_turn"} and not expected_reply(message_text(message)):
                        raise SmokeFailure("Pi finished, but native reply did not match the deterministic fixture")
                return bool(assistants and native_terminal in {"stop", "end_turn"}
                            and final and not any(token in screen for token in WORKING))

            require(wait_until(completed, timeout=TIMEOUT, interval=0.06),
                    f"Final/idle transcript deadline ({TIMEOUT}s): working={working} partial={partial} "
                    f"screen_final={final} native_terminal={native_terminal} pi_partial={pi_partial}")
            require(working, "Final response appeared without a visible Corral Working state")
            records = native_records()
            users = [row["message"] for row in records if row.get("type") == "message"
                     and row.get("message", {}).get("role") == "user"]
            require(len(users) == 1 and message_text(users[0]) == prompt, "Native transcript did not contain exactly one test prompt")
            require(sum(row.get("type") == "message" and row.get("message", {}).get("role") == "assistant"
                        for row in records) == 1, "Native transcript did not contain exactly one assistant turn")
            outer.close_control(outer_name)
            outer.run(["kill-session", "-t", outer_name])
            launch(["--focus", session])
            require(wait_until(lambda: REPLY in outer.capture(outer_name), timeout=12),
                    "Persisted Pi reply not visible after reopening Corral by session ID")
            require(outer.capture(outer_name).count(REPLY) == 1,
                    "Reopened Corral renders the same assistant response multiple times")
            if args.offline_fixture:
                require(len(calls) == 1 and calls[0].get("model") == model
                        and calls[0].get("max_tokens") == max_tokens, "Fixture observed a repeat/wrong/unbounded request")
            raw = receipt_items()
            require(sum(r.get("event") == "http_dispatch" for r in raw) == 1 and
                    any(r.get("event") == "http_status" and type(r.get("status")) is int
                        and 200 <= r["status"] < 300 for r in raw), "HTTP approval or single dispatch not evidenced")
            if streaming:
                require(partial, "Native final transcript, Working→idle and reopen passed; no partial text appeared in Corral; "
                        f"pi_partial={pi_partial} layouts={sorted(terminal_row_prefixes)}")
            print(f"PASS: {'offline loopback (no real inference)' if args.offline_fixture else identity}; "
                  f"scenario={args.scenario}, working→idle, native transcript and fresh Corral reopen; "
                  f"partial TUI text observed={partial}; elapsed={time.monotonic()-started:.1f}s; {receipt_summary()}")
        except SmokeFailure as error:
            raise SmokeFailure(f"{error}; {receipt_summary()}") from None
        finally:
            outer.kill_server()
            inner.kill_server()
            if server is not None:
                server.shutdown()
                server.server_close()


def main():
    parser = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    mode = parser.add_mutually_exclusive_group(required=True)
    mode.add_argument("--live-pi-deepseek", action="store_true", help="Allow one genuine existing OpenCode Go request (uses quota)")
    mode.add_argument("--offline-fixture", action="store_true", help="Real Corral + real Pi, fake streaming provider over loopback")
    parser.add_argument("--scenario", choices=("smoke", "stream"), default="smoke",
                        help="Tiny marker or longer streaming/transcript regression")
    selector = parser.add_mutually_exclusive_group()
    selector.add_argument("--account", help="Exact existing Pi OpenCode Go account label/ID (not an API key)")
    selector.add_argument("--go-position", type=int, help="1-based position among Go accounts in the Pi section of subswap status")
    parser.add_argument("--tui-bin", help="Explicit path to a built corral-tui-rs")
    args = parser.parse_args()
    if args.offline_fixture and (args.account or args.go_position is not None):
        parser.error("Account selection is only accepted with --live-pi-deepseek")
    try:
        run(args)
    except SmokeFailure as error:
        print(f"FAIL: {error}; no automatic retry")
        return 1
    except (OSError, subprocess.SubprocessError, ValueError, KeyError, TypeError) as error:
        # Raw subprocess output may contain local configuration or account details.
        print(f"FAIL: local harness setup/execution ({type(error).__name__}); no automatic retry")
        return 1
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
