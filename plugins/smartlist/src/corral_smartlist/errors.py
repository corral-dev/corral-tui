"""Structured error types and agent-friendly JSON envelope helpers."""

from __future__ import annotations

from typing import Any

EXIT_OK = 0
EXIT_ERROR = 1
EXIT_USAGE = 2
EXIT_NOT_FOUND = 3
EXIT_CONFLICT = 4


class SmartlistError(Exception):
    """Structured plugin error rendered as an agent-friendly JSON envelope."""

    def __init__(
        self,
        code: str,
        message: str,
        exit_code: int = EXIT_ERROR,
        *,
        hint: str | None = None,
        retryable: bool = False,
        next_commands: list[str] | None = None,
    ) -> None:
        super().__init__(message)
        self.code = code
        self.message = message
        self.exit_code = exit_code
        self.hint = hint
        self.retryable = retryable
        self.next_commands = list(next_commands or [])


def ok_envelope(data: Any, *, meta: dict[str, Any] | None = None) -> dict[str, Any]:
    out_meta = {"version": 1}
    if meta:
        out_meta.update(meta)
    return {"ok": True, "data": data, "error": None, "meta": out_meta}


def error_envelope(
    code: str,
    message: str,
    *,
    hint: str | None = None,
    retryable: bool = False,
    next_commands: list[str] | None = None,
) -> dict[str, Any]:
    err: dict[str, Any] = {"code": code, "message": message}
    if hint:
        err["hint"] = hint
    if retryable:
        err["retryable"] = True
    if next_commands:
        err["next_commands"] = list(next_commands)
    return {"ok": False, "data": None, "error": err, "meta": {"version": 1}}
