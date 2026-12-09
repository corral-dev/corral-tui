"""LLM transport (shared Corral gateway + isolated local CLI fallback) and three-tier prompts."""

from __future__ import annotations

import json
import os
import re
import shutil
import signal
import subprocess
import tempfile
import time
import urllib.error
import urllib.request
from dataclasses import dataclass
from pathlib import Path
from typing import Any, Protocol

from corral_smartlist.storage import config_dir

PROMPT_MARKER = "[corral-smartlist:"
PREFERRED_MODEL_ALIAS = "budget-chat"
GATEWAY_MAX_TOKENS = 8192
_MODEL_CATALOG_TTL_SECONDS = 60.0
_FENCE_RE = re.compile(r"^```(?:json)?\s*\n?(.*?)\n?```$", re.DOTALL | re.IGNORECASE)

_model_cache: tuple[float, str] | None = None


def clear_model_cache() -> None:
    global _model_cache
    _model_cache = None


def _gateway_max_tokens() -> int:
    raw = os.environ.get("CORRAL_SMARTLIST_MAX_TOKENS", "").strip()
    if raw:
        try:
            val = int(raw)
            if val >= 512:
                return val
        except ValueError:
            pass
    return GATEWAY_MAX_TOKENS


def _gateway_config_path() -> Path:
    configured = os.environ.get("CORRAL_LLM_GATEWAY_CONFIG", "").strip()
    if configured:
        return Path(configured).expanduser()
    return config_dir() / "llm-gateway.json"


def _read_gateway_config() -> dict[str, Any]:
    path = _gateway_config_path()
    if not path.is_file():
        return {}
    try:
        raw = json.loads(path.read_text(encoding="utf-8"))
        return raw if isinstance(raw, dict) else {}
    except (OSError, ValueError):
        return {}


def gateway_url() -> str:
    env_val = os.environ.get("CORRAL_LLM_GATEWAY_URL", "").strip()
    if env_val:
        return env_val.rstrip("/")
    cfg = _read_gateway_config()
    return str(cfg.get("base_url") or "").strip().rstrip("/")


def gateway_key() -> str | None:
    env_val = os.environ.get("CORRAL_LLM_GATEWAY_KEY", "").strip()
    if env_val:
        return env_val
    cfg = _read_gateway_config()
    val = str(cfg.get("api_key") or "").strip()
    return val or None


def configured_model() -> str | None:
    for env_name in ("CORRAL_SMARTLIST_MODEL", "CORRAL_TITLE_MODEL"):
        val = os.environ.get(env_name, "").strip()
        if val:
            return val
    cfg = _read_gateway_config()
    for key in ("smartlist_model", "model"):
        val = str(cfg.get(key) or "").strip()
        if val:
            return val
    return None


def _fetch_live_model_aliases(url: str) -> list[str]:
    req = urllib.request.Request(
        f"{url}/models",
        headers={"Accept": "application/json"},
        method="GET",
    )
    try:
        with urllib.request.urlopen(req, timeout=5) as resp:
            body = json.loads(resp.read(1_000_000).decode("utf-8"))
    except (OSError, TimeoutError, ValueError, UnicodeError, urllib.error.HTTPError):
        return []
    if not isinstance(body, dict) or not isinstance(body.get("data"), list):
        return []
    aliases: list[str] = []
    for item in body["data"]:
        if isinstance(item, dict) and isinstance(item.get("id"), str) and item["id"].strip():
            aliases.append(item["id"].strip())
    return aliases


def resolve_gateway_model(url: str | None = None) -> str | None:
    explicit = configured_model()
    if explicit:
        return explicit
    global _model_cache
    now = time.monotonic()
    if _model_cache is not None and (now - _model_cache[0]) < _MODEL_CATALOG_TTL_SECONDS:
        return _model_cache[1]
    base = (url or gateway_url()).rstrip("/")
    if not base:
        return None
    aliases = _fetch_live_model_aliases(base)
    if not aliases:
        return None
    chosen = PREFERRED_MODEL_ALIAS if PREFERRED_MODEL_ALIAS in aliases else aliases[0]
    _model_cache = (now, chosen)
    return chosen


@dataclass
class LlmCallResult:
    ok: bool
    text: str | None = None
    parsed: Any = None
    error_reason: str | None = None
    finish_reason: str | None = None
    model: str = ""
    channel: str = "gateway"
    latency_ms: int = 0


class LlmTransport(Protocol):
    channel: str

    def is_available(self) -> bool: ...

    def complete(self, prompt: str, *, track: str, timeout: int = 75) -> LlmCallResult: ...


def strip_markdown_fences(text: str) -> str:
    cleaned = text.strip()
    match = _FENCE_RE.match(cleaned)
    if match:
        return match.group(1).strip()
    if cleaned.startswith("```"):
        lines = cleaned.splitlines()
        if len(lines) >= 2 and lines[-1].strip() == "```":
            return "\n".join(lines[1:-1]).strip()
    return cleaned


def parse_json_payload(text: str) -> tuple[Any | None, str | None]:
    cleaned = strip_markdown_fences(text)
    if not cleaned:
        return None, "invalid_json"
    try:
        return json.loads(cleaned), None
    except ValueError:
        # Try extracting the outermost JSON object if surrounded by short prose.
        start = cleaned.find("{")
        end = cleaned.rfind("}")
        if start != -1 and end > start:
            try:
                return json.loads(cleaned[start : end + 1]), None
            except ValueError:
                pass
        return None, "invalid_json"


def _assistant_text_and_finish(body: Any) -> tuple[str | None, str | None]:
    if not isinstance(body, dict):
        return None, None
    choices = body.get("choices")
    if not isinstance(choices, list) or not choices or not isinstance(choices[0], dict):
        return None, None
    first = choices[0]
    finish_reason = str(first.get("finish_reason") or "").strip() or None
    msg = first.get("message")
    if not isinstance(msg, dict):
        return None, finish_reason
    content = msg.get("content")
    if isinstance(content, str):
        return content, finish_reason
    if isinstance(content, list):
        parts: list[str] = []
        for block in content:
            if isinstance(block, str):
                parts.append(block)
            elif isinstance(block, dict) and isinstance(block.get("text"), str):
                parts.append(block["text"])
        joined = "".join(parts)
        return (joined or None), finish_reason
    return None, finish_reason


class GatewayLlmTransport:
    """OpenAI-compatible shared gateway transport (same config channel as titlegen)."""

    channel = "gateway"

    def is_available(self) -> bool:
        return bool(gateway_url()) and gateway_key() is not None

    def complete(self, prompt: str, *, track: str, timeout: int = 75) -> LlmCallResult:
        t0 = time.monotonic()
        url = gateway_url()
        key = gateway_key()
        if not url or not key:
            return LlmCallResult(ok=False, error_reason="missing_config", channel=self.channel)
        model = resolve_gateway_model(url)
        if not model:
            return LlmCallResult(ok=False, error_reason="unreachable", channel=self.channel)

        payload = json.dumps(
            {
                "model": model,
                "messages": [{"role": "user", "content": prompt}],
                "temperature": 0,
                "max_tokens": _gateway_max_tokens(),
                "stream": False,
            },
            ensure_ascii=False,
        ).encode("utf-8")
        request = urllib.request.Request(
            f"{url}/chat/completions",
            data=payload,
            headers={
                "Accept": "application/json",
                "Authorization": f"Bearer {key}",
                "Content-Type": "application/json",
            },
            method="POST",
        )
        try:
            with urllib.request.urlopen(request, timeout=timeout) as response:
                body = json.loads(response.read(2_000_000).decode("utf-8"))
        except urllib.error.HTTPError as exc:
            latency_ms = int((time.monotonic() - t0) * 1000)
            if exc.code in (401, 403):
                reason = "auth"
            elif exc.code == 429:
                reason = "rate_limited"
            else:
                reason = "unreachable"
            return LlmCallResult(
                ok=False, error_reason=reason, model=model, channel=self.channel, latency_ms=latency_ms
            )
        except (OSError, TimeoutError, ValueError, UnicodeError):
            latency_ms = int((time.monotonic() - t0) * 1000)
            return LlmCallResult(
                ok=False, error_reason="unreachable", model=model, channel=self.channel, latency_ms=latency_ms
            )

        latency_ms = int((time.monotonic() - t0) * 1000)
        text, finish_reason = _assistant_text_and_finish(body)
        if finish_reason == "length":
            return LlmCallResult(
                ok=False,
                text=text,
                error_reason="truncated",
                finish_reason=finish_reason,
                model=model,
                channel=self.channel,
                latency_ms=latency_ms,
            )
        if not text:
            return LlmCallResult(
                ok=False,
                error_reason="invalid_json",
                finish_reason=finish_reason,
                model=model,
                channel=self.channel,
                latency_ms=latency_ms,
            )
        parsed, parse_err = parse_json_payload(text)
        if parse_err is not None:
            return LlmCallResult(
                ok=False,
                text=text,
                error_reason=parse_err,
                finish_reason=finish_reason,
                model=model,
                channel=self.channel,
                latency_ms=latency_ms,
            )
        return LlmCallResult(
            ok=True,
            text=text,
            parsed=parsed,
            finish_reason=finish_reason or "stop",
            model=model,
            channel=self.channel,
            latency_ms=latency_ms,
        )


def _isolated_job_env(cwd: Path) -> dict[str, str]:
    env = os.environ.copy()
    for key in tuple(env):
        if key.startswith(("CORRAL_", "PICKUP_", "SC_")) and any(
            word in key for word in ("SESSION", "RUNTIME", "CLAIM", "INSTANCE")
        ):
            env.pop(key)
    for key in ("CLAUDECODE", "CLAUDE_CODE_ENTRYPOINT", "PI_CODING_AGENT_SESSION_DIR"):
        env.pop(key, None)
    env.update(CORRAL_SHIM_ACTIVE="1", NO_OPEN_BROWSER="1", PWD=str(cwd))
    return env


def _run_ephemeral_cli(argv: list[str], prompt: str, timeout: int, cwd: Path, env: dict[str, str]) -> str | None:
    with tempfile.TemporaryFile() as output:
        try:
            proc = subprocess.Popen(
                argv,
                stdin=subprocess.PIPE,
                stdout=output,
                stderr=subprocess.DEVNULL,
                text=True,
                encoding="utf-8",
                cwd=cwd,
                env=env,
                start_new_session=True,
            )
        except OSError:
            return None
        try:
            proc.communicate(prompt, timeout=timeout)
            if proc.returncode != 0:
                return None
            output.seek(0)
            raw = output.read(1_000_001)
            return raw.decode("utf-8") if len(raw) <= 1_000_000 else None
        except (OSError, UnicodeError, subprocess.TimeoutExpired):
            return None
        finally:
            try:
                os.killpg(proc.pid, signal.SIGKILL)
            except ProcessLookupError:
                pass
            proc.wait()


class LocalCliLlmTransport:
    """Isolated ephemeral local-CLI fallback running inside a ``.seshkit-ignore`` workspace."""

    channel = "local_cli"

    _CANDIDATES = (
        ("claude", "claude"),
        ("codex", "codex"),
        ("pi", "pi"),
        ("opencode", "opencode"),
    )

    def _pick_runtime(self) -> tuple[str, str] | None:
        if os.environ.get("CORRAL_SMARTLIST_DISABLE_LOCAL_CLI") == "1":
            return None
        for runtime_id, exe in self._CANDIDATES:
            found = shutil.which(exe)
            if found:
                return runtime_id, found
        return None

    def is_available(self) -> bool:
        return self._pick_runtime() is not None

    def _command(self, runtime_id: str, executable: str, cwd: Path, env: dict[str, str]) -> list[str]:
        if runtime_id == "claude":
            return [
                executable,
                "-p",
                "--no-session-persistence",
                "--tools",
                "",
                "--strict-mcp-config",
                "--mcp-config",
                '{"mcpServers":{}}',
                "--disable-slash-commands",
                "--settings",
                '{"disableAllHooks":true}',
                "--dangerously-skip-permissions",
            ]
        if runtime_id == "codex":
            return [
                executable,
                "-a",
                "never",
                "exec",
                "--skip-git-repo-check",
                "--ephemeral",
                "--sandbox",
                "read-only",
                "--color",
                "never",
                "--disable",
                "shell_tool",
                "--disable",
                "unified_exec",
                "--disable",
                "multi_agent",
                "-c",
                'web_search="disabled"',
                "-c",
                "project_doc_max_bytes=0",
                "-o",
                str(cwd / "answer.txt"),
                "-",
            ]
        if runtime_id == "pi":
            return [
                executable,
                "--approve",
                "--no-session",
                "--no-tools",
                "--no-skills",
                "--no-prompt-templates",
                "--no-context-files",
                "--print",
            ]
        env["OPENCODE_DB"] = str(cwd / "opencode.db")
        env["OPENCODE_CONFIG_CONTENT"] = json.dumps(
            {"permissions": [{"action": "*", "resource": "*", "effect": "deny"}]}
        )
        return [executable, "run", "--standalone", "--auto", "--format", "json"]

    def complete(self, prompt: str, *, track: str, timeout: int = 75) -> LlmCallResult:
        t0 = time.monotonic()
        picked = self._pick_runtime()
        if picked is None:
            return LlmCallResult(ok=False, error_reason="missing_config", channel=self.channel)
        runtime_id, executable = picked
        worker_root = config_dir() / "smartlist-worker"
        marked_prompt = f"{PROMPT_MARKER}{track}]\n{prompt}"
        try:
            worker_root.mkdir(parents=True, exist_ok=True, mode=0o700)
            (worker_root / ".seshkit-ignore").touch(mode=0o600, exist_ok=True)
            with tempfile.TemporaryDirectory(prefix=f"{runtime_id}-", dir=worker_root) as tmp:
                cwd = Path(tmp)
                env = _isolated_job_env(cwd)
                argv = self._command(runtime_id, executable, cwd, env)
                raw = _run_ephemeral_cli(argv, marked_prompt, timeout, cwd, env)
                if raw is None:
                    return LlmCallResult(
                        ok=False,
                        error_reason="unreachable",
                        model=runtime_id,
                        channel=self.channel,
                        latency_ms=int((time.monotonic() - t0) * 1000),
                    )
                if runtime_id == "codex":
                    out_file = cwd / "answer.txt"
                    raw = out_file.read_text(encoding="utf-8") if out_file.is_file() else ""
                elif runtime_id == "opencode":
                    parts: list[str] = []
                    for line in raw.splitlines():
                        try:
                            ev = json.loads(line)
                        except ValueError:
                            continue
                        part = ev.get("part") if isinstance(ev, dict) else None
                        if isinstance(part, dict) and ev.get("type") == "text" and isinstance(part.get("text"), str):
                            parts.append(part["text"])
                    raw = "".join(parts)
        except OSError:
            return LlmCallResult(
                ok=False,
                error_reason="unreachable",
                model=runtime_id,
                channel=self.channel,
                latency_ms=int((time.monotonic() - t0) * 1000),
            )

        latency_ms = int((time.monotonic() - t0) * 1000)
        parsed, parse_err = parse_json_payload(raw)
        if parse_err is not None:
            return LlmCallResult(
                ok=False,
                text=raw,
                error_reason=parse_err,
                model=runtime_id,
                channel=self.channel,
                latency_ms=latency_ms,
            )
        return LlmCallResult(
            ok=True,
            text=raw,
            parsed=parsed,
            finish_reason="stop",
            model=runtime_id,
            channel=self.channel,
            latency_ms=latency_ms,
        )


def resolve_default_transport() -> LlmTransport:
    gw = GatewayLlmTransport()
    if gw.is_available():
        return gw
    return LocalCliLlmTransport()


def _format_age(seconds: float) -> str:
    sec = max(0, int(seconds))
    if sec < 3600:
        return f"{max(1, sec // 60)}m"
    if sec < 48 * 3600:
        return f"{sec // 3600}h"
    return f"{sec // 86400}d"


def _session_prompt_rows(sessions: list[dict[str, Any]], *, now: float) -> tuple[list[dict[str, str]], dict[str, str]]:
    """Build compact session rows with short IDs ``s1..sN``, ``user_intent``, and distinct ``latest_msg``."""
    rows: list[dict[str, str]] = []
    sid_to_key: dict[str, str] = {}
    for idx, sess in enumerate(sessions, start=1):
        sid = f"s{idx}"
        sid_to_key[sid] = sess["key"]
        user_intent = str(sess.get("user_intent") or "").strip()[:180]
        latest_msg = str(sess.get("last_user") or "").strip()[:180]
        row: dict[str, str] = {
            "sid": sid,
            "title": str(sess.get("title") or "")[:120],
            "user_intent": user_intent,
            "project": str(sess.get("project") or ""),
            "age": _format_age(now - float(sess.get("effective_active_at") or now)),
        }
        if latest_msg and latest_msg != user_intent:
            row["latest_msg"] = latest_msg
        rows.append(row)
    return rows, sid_to_key


def _group_prompt_rows(groups: dict[str, dict[str, Any]]) -> tuple[list[dict[str, Any]], dict[str, str]]:
    rows: list[dict[str, Any]] = []
    gid_to_real: dict[str, str] = {}
    for idx, (real_id, grp) in enumerate(sorted(groups.items()), start=1):
        short_id = f"g{idx}"
        gid_to_real[short_id] = real_id
        rows.append(
            {
                "gid": short_id,
                "name": str(grp.get("name") or ""),
                "desc": str(grp.get("desc") or "")[:160],
            }
        )
    return rows, gid_to_real


def build_fast_track_prompt(
    active_groups: dict[str, dict[str, Any]],
    pending_sessions: list[dict[str, Any]],
    *,
    now: float,
) -> tuple[str, dict[str, str], dict[str, str]]:
    g_rows, gid_map = _group_prompt_rows(active_groups)
    s_rows, sid_map = _session_prompt_rows(pending_sessions, now=now)
    prompt = (
        f"{PROMPT_MARKER}fast]\n"
        "You classify coding sessions into existing active work-domain groups.\n"
        "Rules:\n"
        "1. Classify strictly by the session's PRIMARY work goal/product/topic (weigh title and latest_msg heavily; do NOT match by generic parent folders like Codes, ~, tmp, proj).\n"
        "2. Do NOT force-match a session to a group merely because a tool, protocol, or buzzword (e.g. MCP, Skill, CLI, Agent, E2E) is mentioned in passing inside pasted background text in user_intent.\n"
        "3. Use \"unassigned\" for one-off unrelated chores, generic/unclear intents, or whenever no active group genuinely shares the same primary workstream.\n"
        "4. Use ONLY the provided sid and gid identifiers. Do not invent new groups.\n"
        "5. Output ONLY compact raw JSON (no markdown fences, no commentary) with key 'decisions' mapping each sid to:\n"
        "   {\"action\": \"assign_active\", \"gid\": \"gX\", \"fit\": \"fit\"}\n"
        "   or {\"action\": \"unassigned\", \"fit\": \"no_fit\"}.\n\n"
        f"Active groups:\n{json.dumps(g_rows, ensure_ascii=False)}\n\n"
        f"Pending sessions:\n{json.dumps(s_rows, ensure_ascii=False)}\n"
    )
    return prompt, sid_map, gid_map


def validate_fast_track_response(
    parsed: Any,
    sid_map: dict[str, str],
    gid_map: dict[str, str],
) -> tuple[dict[str, str | None] | None, str | None]:
    if not isinstance(parsed, dict) or not isinstance(parsed.get("decisions"), dict):
        return None, "schema_rejected"
    decisions: dict[str, str | None] = {}
    for sid, item in parsed["decisions"].items():
        if sid not in sid_map or not isinstance(item, dict):
            return None, "schema_rejected"
        action = str(item.get("action") or "").strip()
        fit = str(item.get("fit") or "").strip()
        skey = sid_map[sid]
        if action == "assign_active":
            gid = str(item.get("gid") or "").strip()
            if gid not in gid_map:
                return None, "schema_rejected"
            if fit == "fit":
                decisions[skey] = gid_map[gid]
            else:
                decisions[skey] = None
        elif action == "unassigned":
            decisions[skey] = None
        else:
            return None, "schema_rejected"
    return decisions, None


def build_flush_prompt(
    buffered_sessions: list[dict[str, Any]],
    dormant_groups: dict[str, dict[str, Any]],
    active_root_names: list[str],
    *,
    now: float,
) -> tuple[str, dict[str, str], dict[str, str]]:
    d_rows, gid_map = _group_prompt_rows(dormant_groups)
    s_rows, sid_map = _session_prompt_rows(buffered_sessions, now=now)
    prompt = (
        f"{PROMPT_MARKER}flush]\n"
        "You organize unassigned sessions into dormant or new work-domain groups.\n"
        "Rules:\n"
        "1. Reactivate a dormant group ONLY when a session's PRIMARY work goal (weighing title and latest_msg heavily) clearly belongs to that dormant group's exact domain. Do NOT force-fit a session into a dormant group merely because of incidental keywords (e.g. mentioning 'MCP', 'Skill', 'CLI', 'Agent') in pasted background text.\n"
        "2. Group strictly by shared primary work goal/product/topic, NOT by generic parent folders (e.g. Codes, ~, tmp, proj).\n"
        "3. Create a new group ONLY for >= 2 genuinely related sessions (or 1 session only if it is a clear standalone product/workstream). Put isolated one-off chores or uncertain sessions into keep_unassigned.\n"
        "4. Domain names MUST be natural, grammatical, and sidebar-friendly (concise 1-4 word phrase or equivalent length in the sessions' dominant language). Connect multi-facet topics with a natural conjunction rather than stacking bare nouns; keep desc to one short phrase.\n"
        "5. Avoid duplicating any existing active domain name.\n"
        "6. Output ONLY compact raw JSON (no markdown fences, no commentary):\n"
        "   {\"reactivate\": [{\"gid\": \"g1\", \"sids\": [\"s1\"]}],\n"
        "    \"create\": [{\"name\": \"...\", \"desc\": \"...\", \"sids\": [\"s2\", \"s3\"]}],\n"
        "    \"keep_unassigned\": [\"s4\"]}\n\n"
        f"Existing active domain names (do not duplicate):\n{json.dumps(active_root_names, ensure_ascii=False)}\n\n"
        f"Dormant groups:\n{json.dumps(d_rows, ensure_ascii=False)}\n\n"
        f"Buffered unassigned sessions:\n{json.dumps(s_rows, ensure_ascii=False)}\n"
    )
    return prompt, sid_map, gid_map


def validate_flush_response(
    parsed: Any,
    sid_map: dict[str, str],
    gid_map: dict[str, str],
) -> tuple[dict[str, Any] | None, str | None]:
    if not isinstance(parsed, dict):
        return None, "schema_rejected"
    seen_sids: set[str] = set()
    reactivate: list[dict[str, Any]] = []
    for item in parsed.get("reactivate") or []:
        if not isinstance(item, dict):
            return None, "schema_rejected"
        gid = str(item.get("gid") or "").strip()
        sids = item.get("sids")
        if gid not in gid_map or not isinstance(sids, list) or not sids:
            return None, "schema_rejected"
        keys: list[str] = []
        for sid in sids:
            if sid not in sid_map or sid in seen_sids:
                return None, "schema_rejected"
            seen_sids.add(sid)
            keys.append(sid_map[sid])
        reactivate.append({"group_id": gid_map[gid], "session_keys": keys})

    create: list[dict[str, Any]] = []
    for item in parsed.get("create") or []:
        if not isinstance(item, dict):
            return None, "schema_rejected"
        name = str(item.get("name") or "").strip()
        desc = str(item.get("desc") or "").strip()
        sids = item.get("sids")
        if not name or not isinstance(sids, list) or not sids:
            return None, "schema_rejected"
        keys = []
        for sid in sids:
            if sid not in sid_map or sid in seen_sids:
                return None, "schema_rejected"
            seen_sids.add(sid)
            keys.append(sid_map[sid])
        create.append({"name": name[:80], "desc": desc[:200], "session_keys": keys})

    keep: list[str] = []
    for sid in parsed.get("keep_unassigned") or []:
        if sid not in sid_map or sid in seen_sids:
            return None, "schema_rejected"
        seen_sids.add(sid)
        keep.append(sid_map[sid])

    return {"reactivate": reactivate, "create": create, "keep_unassigned": keep}, None


def build_split_prompt(
    parent_name: str,
    parent_desc: str,
    sessions: list[dict[str, Any]],
    *,
    now: float,
) -> tuple[str, dict[str, str]]:
    s_rows, sid_map = _session_prompt_rows(sessions, now=now)
    prompt = (
        f"{PROMPT_MARKER}split]\n"
        f"Domain '{parent_name}' ({parent_desc}) has grown large ({len(sessions)} active sessions).\n"
        "Decide whether to split it into 2 to 4 cohesive sub-groups (each with >= 2 sessions) or keep_unified.\n"
        "Rules:\n"
        "1. Every provided sid must appear in exactly one sub-group if splitting.\n"
        "2. Subtopic names MUST be natural, grammatical, and self-explanatory (concise 2-4 word phrase or equivalent length in the sessions' dominant language, without repeating the parent domain name). When covering multiple facets, join them with a natural conjunction in that language rather than stacking bare nouns together.\n"
        "3. Output ONLY compact raw JSON (no markdown fences, no commentary):\n"
        "   {\"action\": \"split\", \"sub_groups\": ["
        "{\"subtopic\": \"...\", \"desc\": \"...\", \"sids\": [\"s1\", \"s2\"]}]}\n"
        "   or {\"action\": \"keep_unified\"}.\n\n"
        f"Sessions in '{parent_name}':\n{json.dumps(s_rows, ensure_ascii=False)}\n"
    )
    return prompt, sid_map


def validate_split_response(
    parsed: Any,
    sid_map: dict[str, str],
) -> tuple[dict[str, Any] | None, str | None]:
    if not isinstance(parsed, dict):
        return None, "schema_rejected"
    action = str(parsed.get("action") or "").strip()
    if action == "keep_unified":
        return {"action": "keep_unified", "sub_groups": []}, None
    if action != "split":
        return None, "schema_rejected"
    raw_subs = parsed.get("sub_groups")
    if not isinstance(raw_subs, list) or not (2 <= len(raw_subs) <= 4):
        return None, "schema_rejected"
    seen: set[str] = set()
    sub_groups: list[dict[str, Any]] = []
    for item in raw_subs:
        if not isinstance(item, dict):
            return None, "schema_rejected"
        subtopic = str(item.get("subtopic") or item.get("name") or "").strip()
        desc = str(item.get("desc") or "").strip()
        sids = item.get("sids")
        if not subtopic or not isinstance(sids, list) or len(sids) < 2:
            return None, "schema_rejected"
        keys: list[str] = []
        for sid in sids:
            if sid not in sid_map or sid in seen:
                return None, "schema_rejected"
            seen.add(sid)
            keys.append(sid_map[sid])
        sub_groups.append({"subtopic": subtopic[:60], "desc": desc[:200], "session_keys": keys})
    if seen != set(sid_map.keys()):
        return None, "schema_rejected"
    return {"action": "split", "sub_groups": sub_groups}, None


def build_consolidate_prompt(
    active_groups: dict[str, dict[str, Any]],
    member_titles_by_group: dict[str, list[str]],
    *,
    members_by_group: dict[str, list[dict[str, Any]]] | None = None,
) -> tuple[str, dict[str, str], dict[str, str]]:
    g_rows: list[dict[str, Any]] = []
    gid_map: dict[str, str] = {}
    sid_map: dict[str, str] = {}
    s_counter = 0
    for idx, (real_id, grp) in enumerate(sorted(active_groups.items()), start=1):
        short_id = f"g{idx}"
        gid_map[short_id] = real_id
        row: dict[str, Any] = {
            "gid": short_id,
            "name": str(grp.get("name") or ""),
            "desc": str(grp.get("desc") or "")[:160],
            "is_root": not bool(grp.get("parent_domain_id")),
            "locked_name": bool(grp.get("locked_name", False)),
        }
        if members_by_group is not None:
            member_rows: list[dict[str, str]] = []
            for sess in (members_by_group.get(real_id) or [])[:8]:
                s_counter += 1
                sid = f"s{s_counter}"
                sid_map[sid] = sess["key"]
                m_row = {
                    "sid": sid,
                    "title": str(sess.get("title") or "")[:100],
                    "project": str(sess.get("project") or ""),
                }
                latest = str(sess.get("last_user") or "").strip()[:120]
                if latest:
                    m_row["latest_msg"] = latest
                member_rows.append(m_row)
            row["members"] = member_rows
        else:
            row["sample_titles"] = member_titles_by_group.get(real_id, [])[:6]
        g_rows.append(row)
    prompt = (
        f"{PROMPT_MARKER}consolidate]\n"
        "Review active work-domain groups for consolidation and clear misfit correction.\n"
        "Rules:\n"
        "1. Merge ONLY semantically overlapping root groups (is_root=true). Never merge child sub-groups.\n"
        "2. Keep high name inertia; NEVER rename groups with locked_name=true.\n"
        "3. In 'reassignments', move or evict ONLY clear misfit sessions whose primary topic clearly does not belong in their current group (e.g. matched only by an incidental keyword). Use target_gid='gX' to move to a clearly better active group, or target_gid=null to unassign. Leave well-placed sessions untouched.\n"
        "4. Output ONLY compact raw JSON (no markdown fences, no commentary):\n"
        "   {\"merges\": [{\"target_gid\": \"g1\", \"source_gids\": [\"g2\"]}],\n"
        "    \"desc_updates\": {\"g1\": \"updated 1-line description\"},\n"
        "    \"reassignments\": [{\"sid\": \"s3\", \"target_gid\": \"g1\"}, {\"sid\": \"s4\", \"target_gid\": null}]}\n\n"
        f"Groups:\n{json.dumps(g_rows, ensure_ascii=False)}\n"
    )
    return prompt, gid_map, sid_map


def validate_consolidate_response(
    parsed: Any,
    gid_map: dict[str, str],
    active_groups: dict[str, dict[str, Any]],
    *,
    pinned_group_ids: set[str] | None = None,
    sid_map: dict[str, str] | None = None,
) -> tuple[dict[str, Any] | None, str | None]:
    if not isinstance(parsed, dict):
        return None, "schema_rejected"
    protected_sources = pinned_group_ids or set()
    merges: list[dict[str, Any]] = []
    merged_sources: set[str] = set()
    for item in parsed.get("merges") or []:
        if not isinstance(item, dict):
            return None, "schema_rejected"
        tgid = str(item.get("target_gid") or "").strip()
        sources = item.get("source_gids")
        if tgid not in gid_map or not isinstance(sources, list) or not sources:
            return None, "schema_rejected"
        real_target = gid_map[tgid]
        if active_groups[real_target].get("parent_domain_id"):
            return None, "schema_rejected"
        real_sources: list[str] = []
        for sgid in sources:
            if sgid not in gid_map or sgid == tgid:
                return None, "schema_rejected"
            real_src = gid_map[sgid]
            if active_groups[real_src].get("parent_domain_id") or real_src in merged_sources:
                return None, "schema_rejected"
            if active_groups[real_src].get("locked_name") or real_src in protected_sources:
                return None, "schema_rejected"
            merged_sources.add(real_src)
            real_sources.append(real_src)
        merges.append({"target_id": real_target, "source_ids": real_sources})

    desc_updates: dict[str, str] = {}
    raw_desc = parsed.get("desc_updates") or {}
    if not isinstance(raw_desc, dict):
        return None, "schema_rejected"
    for gid, desc in raw_desc.items():
        if gid not in gid_map or not isinstance(desc, str):
            return None, "schema_rejected"
        real_id = gid_map[gid]
        if desc.strip():
            desc_updates[real_id] = desc.strip()[:200]

    reassignments: list[dict[str, str | None]] = []
    raw_reassignments = parsed.get("reassignments")
    if raw_reassignments is not None:
        if not isinstance(raw_reassignments, list):
            return None, "schema_rejected"
        valid_sids = sid_map or {}
        seen_sids: set[str] = set()
        for item in raw_reassignments:
            if not isinstance(item, dict):
                return None, "schema_rejected"
            sid = str(item.get("sid") or "").strip()
            if sid not in valid_sids or sid in seen_sids:
                return None, "schema_rejected"
            raw_target = item.get("target_gid")
            if raw_target is None or (isinstance(raw_target, str) and not raw_target.strip()):
                real_target_id: str | None = None
            else:
                tgid = str(raw_target).strip()
                if tgid not in gid_map:
                    return None, "schema_rejected"
                real_target_id = gid_map[tgid]
                if real_target_id in merged_sources:
                    return None, "schema_rejected"
            seen_sids.add(sid)
            reassignments.append({"session_key": valid_sids[sid], "target_id": real_target_id})

    return {"merges": merges, "desc_updates": desc_updates, "reassignments": reassignments}, None


def build_bootstrap_prompt(
    sessions: list[dict[str, Any]],
    existing_domain_names: list[str],
    *,
    now: float,
) -> tuple[str, dict[str, str]]:
    s_rows, sid_map = _session_prompt_rows(sessions, now=now)
    prompt = (
        f"{PROMPT_MARKER}bootstrap]\n"
        "Seed coarse active work-domain groups from these recent coding sessions.\n"
        "Rules:\n"
        "1. Group strictly by shared PRIMARY work goal/product/topic across repositories (weigh title and latest_msg heavily; do NOT group by generic parent folders like Codes, ~, tmp, proj or incidental tool/protocol keywords like MCP, Skill, CLI).\n"
        "2. Put isolated one-off chores (e.g. uninstalling an app, checking an email, random lookup) into unassigned rather than forcing them into a catch-all group.\n"
        "3. Reuse an existing domain name when sessions belong to it.\n"
        "4. Domain names MUST be natural, grammatical, and sidebar-friendly (concise 1-4 word phrase or equivalent length in the sessions' dominant language). Connect multi-facet topics with a natural conjunction rather than stacking bare nouns; keep desc to one short phrase.\n"
        "5. Output ONLY compact raw JSON (no markdown fences, no commentary):\n"
        "   {\"groups\": [{\"name\": \"...\", \"desc\": \"...\", \"sids\": [\"s1\", \"s2\"]}],\n"
        "    \"unassigned\": [\"s3\"]}\n\n"
        f"Already seeded domain names:\n{json.dumps(existing_domain_names, ensure_ascii=False)}\n\n"
        f"Sessions:\n{json.dumps(s_rows, ensure_ascii=False)}\n"
    )
    return prompt, sid_map


def validate_bootstrap_response(
    parsed: Any,
    sid_map: dict[str, str],
) -> tuple[dict[str, Any] | None, str | None]:
    if not isinstance(parsed, dict) or not isinstance(parsed.get("groups"), list):
        return None, "schema_rejected"
    seen: set[str] = set()
    groups: list[dict[str, Any]] = []
    for item in parsed["groups"]:
        if not isinstance(item, dict):
            return None, "schema_rejected"
        name = str(item.get("name") or "").strip()
        desc = str(item.get("desc") or "").strip()
        sids = item.get("sids")
        if not name or not isinstance(sids, list) or not sids:
            return None, "schema_rejected"
        keys: list[str] = []
        for sid in sids:
            if sid not in sid_map or sid in seen:
                return None, "schema_rejected"
            seen.add(sid)
            keys.append(sid_map[sid])
        groups.append({"name": name[:80], "desc": desc[:200], "session_keys": keys})

    unassigned: list[str] = []
    for sid in parsed.get("unassigned") or []:
        if sid not in sid_map or sid in seen:
            return None, "schema_rejected"
        seen.add(sid)
        unassigned.append(sid_map[sid])

    return {"groups": groups, "unassigned": unassigned}, None
