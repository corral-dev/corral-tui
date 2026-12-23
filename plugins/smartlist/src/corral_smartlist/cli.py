"""CLI entry point for ``corral smartlist`` / ``corral sl``."""

from __future__ import annotations

import argparse
import json
import sys
from typing import Any

from corral_smartlist.engine import SmartlistEngine
from corral_smartlist.errors import EXIT_OK, EXIT_USAGE, SmartlistError, error_envelope, ok_envelope
from corral_smartlist.ingest import DEFAULT_SESSION_TTL_SECONDS
from corral_smartlist.rpc import run_rpc_stdio


class _SmartlistArgParser(argparse.ArgumentParser):
    def error(self, message: str) -> None:
        raise SmartlistError("usage_error", message, EXIT_USAGE, hint="Run 'corral smartlist --help'")


def _tsv_cell(value: Any) -> str:
    return str(value or "").replace("\t", " ").replace("\n", " ").replace("\r", " ").strip()


def _emit_json(payload: dict[str, Any]) -> None:
    print(json.dumps(payload, ensure_ascii=False, indent=2))


def _format_list_tsv(snapshot: dict[str, Any]) -> str:
    lines = ["group_id\tgroup_name\tparent_domain\tsession_key\truntime\tproject\tlive\tattention\ttitle"]
    if "sections" in snapshot:
        sections = snapshot.get("sections") if isinstance(snapshot.get("sections"), list) else []
        legacy_groups = {
            str(grp.get("id")): grp
            for grp in snapshot.get("groups") or []
            if isinstance(grp, dict) and grp.get("id") is not None
        }
        for section in sections:
            if not isinstance(section, dict):
                continue
            section_id = _tsv_cell(section.get("id"))
            section_name = _tsv_cell(section.get("name"))
            parent_name = ""
            if section.get("kind") == "topic":
                legacy = legacy_groups.get(str(section.get("id") or ""))
                if isinstance(legacy, dict):
                    parent_name = _tsv_cell(legacy.get("parent_domain_name") or "")
            for sess in section.get("sessions") or []:
                if not isinstance(sess, dict):
                    continue
                lines.append(
                    "\t".join(
                        (
                            section_id,
                            section_name,
                            parent_name,
                            _tsv_cell(sess.get("key")),
                            _tsv_cell(sess.get("runtime")),
                            _tsv_cell(sess.get("project")),
                            "true" if sess.get("live") else "false",
                            _tsv_cell(sess.get("attention_kind")),
                            _tsv_cell(sess.get("title")),
                        )
                    )
                )
        group_count = sum(1 for section in sections if isinstance(section, dict) and section.get("kind") == "topic")
        fallback_count = sum(
            len(section.get("sessions") or [])
            for section in sections
            if isinstance(section, dict) and section.get("kind") == "other"
        )
        pinned_count = sum(
            len(section.get("sessions") or [])
            for section in sections
            if isinstance(section, dict) and section.get("kind") == "pinned_active"
        )
    else:
        for grp in snapshot.get("groups") or []:
            for sess in grp.get("sessions") or []:
                lines.append(
                    "\t".join(
                        (
                            _tsv_cell(grp.get("id")),
                            _tsv_cell(grp.get("name")),
                            _tsv_cell(grp.get("parent_domain_name") or ""),
                            _tsv_cell(sess.get("key")),
                            _tsv_cell(sess.get("runtime")),
                            _tsv_cell(sess.get("project")),
                            "true" if sess.get("live") else "false",
                            _tsv_cell(sess.get("attention_kind")),
                            _tsv_cell(sess.get("title")),
                        )
                    )
                )
        for sess in snapshot.get("fallback_recent") or []:
            lines.append(
                "\t".join(
                    (
                        "unassigned",
                        "Recent / Uncategorized",
                        "",
                        _tsv_cell(sess.get("key")),
                        _tsv_cell(sess.get("runtime")),
                        _tsv_cell(sess.get("project")),
                        "true" if sess.get("live") else "false",
                        _tsv_cell(sess.get("attention_kind")),
                        _tsv_cell(sess.get("title")),
                    )
                )
            )
        group_count = len(snapshot.get("groups") or [])
        fallback_count = len(snapshot.get("fallback_recent") or [])
        pinned_count = len(snapshot.get("pinned_active") or [])
    lines.append(
        f"# revision={snapshot.get('revision', 0)} groups={group_count} "
        f"fallback={fallback_count} "
        f"pinned_active={pinned_count}"
    )
    return "\n".join(lines)


def main(argv: list[str] | None = None, *, engine: SmartlistEngine | None = None) -> int:
    raw_argv = list(sys.argv[1:] if argv is None else argv)
    # Corral plugin dispatch prepends the invoked command token (e.g. "smartlist" or "sl").
    if raw_argv and raw_argv[0] in {"smartlist", "sl"}:
        raw_argv = raw_argv[1:]

    if "--rpc-stdio" in raw_argv:
        return run_rpc_stdio(engine)

    parser = _SmartlistArgParser(
        prog="corral smartlist",
        description="LLM-powered active work-domain grouping and recent smart session list.",
    )
    sub = parser.add_subparsers(dest="subcommand")

    p_list = sub.add_parser("list", help="Show active domains and recent sessions (never blocks on LLM)")
    p_list.add_argument("--format", choices=["json", "tsv"], default="json")
    p_list.add_argument("--json", action="store_const", const="json", dest="format")
    p_list.add_argument("--ttl-hours", type=float, default=DEFAULT_SESSION_TTL_SECONDS / 3600.0)

    p_refresh = sub.add_parser("refresh", help="Run incremental assignment, split/collapse, and optional consolidation")
    p_refresh.add_argument("--consolidate", action="store_true", help="Force slow-track consolidation")
    p_refresh.add_argument("--force", action="store_true", help="Bypass cooldown and change probe")
    p_refresh.add_argument("--json", action="store_true", dest="json_mode")

    p_status = sub.add_parser("status", help="Show smartlist state, counts, cooldown, and recent audit")
    p_status.add_argument("--json", action="store_true", dest="json_mode")

    p_reset = sub.add_parser("reset", help="Clear derived smartlist taxonomy state")
    p_reset.add_argument("--yes", action="store_true", help="Confirm state reset")
    p_reset.add_argument("--purge-locks", action="store_true", help="Also clear pinned assignments and locked names")
    p_reset.add_argument("--json", action="store_true", dest="json_mode")

    try:
        args = parser.parse_args(raw_argv)
    except SystemExit as exc:
        return int(exc.code) if isinstance(exc.code, int) else EXIT_OK
    except SmartlistError as exc:
        _emit_json(
            error_envelope(
                exc.code,
                exc.message,
                hint=exc.hint,
                retryable=exc.retryable,
                next_commands=exc.next_commands,
            )
        )
        return exc.exit_code

    if not args.subcommand:
        parser.print_help()
        return EXIT_OK

    eng = engine or SmartlistEngine()
    try:
        if args.subcommand == "list":
            ttl_sec = max(60.0, float(args.ttl_hours) * 3600.0)
            snap = eng.snapshot(session_ttl=ttl_sec)
            if args.format == "tsv":
                print(_format_list_tsv(snap))
            else:
                _emit_json(ok_envelope(snap))
            return EXIT_OK

        if args.subcommand == "refresh":
            data = eng.refresh(consolidate=bool(args.consolidate), force=bool(args.force))
            _emit_json(ok_envelope(data))
            return EXIT_OK

        if args.subcommand == "status":
            data = eng.status()
            _emit_json(ok_envelope(data))
            return EXIT_OK

        if args.subcommand == "reset":
            if not args.yes:
                raise SmartlistError(
                    "confirmation_required",
                    "Pass --yes to confirm resetting smartlist derived taxonomy state.",
                    EXIT_USAGE,
                    next_commands=["corral smartlist reset --yes --json"],
                )
            data = eng.reset(purge_locks=bool(args.purge_locks))
            _emit_json(ok_envelope(data))
            return EXIT_OK
    except SmartlistError as exc:
        _emit_json(
            error_envelope(
                exc.code,
                exc.message,
                hint=exc.hint,
                retryable=exc.retryable,
                next_commands=exc.next_commands,
            )
        )
        return exc.exit_code

    return EXIT_OK


def entrypoint() -> int:
    return main()
