"""Module entry point for ``python -m corral_smartlist``."""

from __future__ import annotations

from corral_smartlist.cli import entrypoint

if __name__ == "__main__":
    raise SystemExit(entrypoint())
