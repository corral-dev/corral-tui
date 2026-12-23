"""Capture only Chat model badges from isolated, zero-prompt hosted sessions."""

import argparse
import os
import subprocess
import tempfile
import time
from pathlib import Path

NEUTRAL_MODEL_LABELS = {"model", "模型"}
MODEL_SCAN_ROWS = 12


def extract_model_label(row):
    if "◇" not in row:
        return None
    return row.rsplit("◇", 1)[-1].split("[", 1)[0].strip()


def find_model_badge(rows):
    """Locate the model control in the bottom composer region of captured rows."""
    start = max(0, len(rows) - MODEL_SCAN_ROWS)
    for idx in range(len(rows) - 1, start - 1, -1):
        label = extract_model_label(rows[idx])
        if label is not None:
            return idx, label
    return None, None


def is_neutral_model_label(label):
    return label.strip().casefold() in NEUTRAL_MODEL_LABELS


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument(
        "runtime",
        choices=["claude", "codex", "cursor", "antigravity", "pi", "opencode"],
    )
    parser.add_argument("--bin", default="corral")
    parser.add_argument("--expect")
    parser.add_argument("--frame", type=Path)
    parser.add_argument(
        "--require-resolved",
        action="store_true",
        help="Fail when the model badge stays neutral Model/模型 (also after resize)",
    )
    args = parser.parse_args()
    with tempfile.TemporaryDirectory(prefix="corral-model-test-") as work:
        outer = f"corral-model-{os.getpid()}"
        inner = outer + "-agents"

        def mux(sock, *cmd, check=True):
            result = subprocess.run(
                ["tmux", "-L", sock, *cmd],
                capture_output=True,
                text=True,
                timeout=8,
                check=check,
            )
            return result.stdout

        env = [
            "env",
            "-u",
            "TMUX",
            "-u",
            "CORRAL_SESSION_ID",
            "-u",
            "CORRAL_PI_INSTANCE_ID",
            "-u",
            "CORRAL_PI_CLAIM_PATH",
            f"CORRAL_TMUX_SOCKET={inner}",
            f"CORRAL_CACHE_DIR={work}/cache",
            f"XDG_STATE_HOME={work}/state",
            f"XDG_CONFIG_HOME={work}/config",
        ]
        try:
            mux(
                outer,
                "-f",
                "/dev/null",
                "new-session",
                "-d",
                "-x",
                "140",
                "-y",
                "50",
                "--",
                *env,
                args.bin,
                "tui",
                "--theme",
                "light",
                "--direct-launch",
                args.runtime,
                os.getcwd(),
            )
            last = None
            rows = []
            model_idx = None
            start = time.monotonic()
            while time.monotonic() - start < 22:
                time.sleep(0.4)
                rows = mux(outer, "capture-pane", "-p").splitlines()
                idx, label = find_model_badge(rows)
                if idx is None:
                    continue
                model_idx = idx
                if label != last:
                    print(
                        args.runtime,
                        round(time.monotonic() - start, 1),
                        label,
                        flush=True,
                    )
                    last = label
                if not is_neutral_model_label(label) and time.monotonic() - start > 5:
                    break
            if args.frame:
                frame_start = (
                    model_idx if model_idx is not None else max(0, len(rows) - 6)
                )
                frame_end = max(frame_start + 1, len(rows) - 1)
                args.frame.write_text(
                    "\n".join(row[39:] for row in rows[frame_start:frame_end])
                )
            if not last or (args.expect and args.expect.lower() not in last.lower()):
                raise SystemExit(
                    f"{args.runtime}: expected {args.expect or 'a model control'}, got {last}"
                )
            if args.require_resolved and is_neutral_model_label(last):
                raise SystemExit(
                    f"{args.runtime}: expected a resolved model, got neutral {last}"
                )
            for width in (96, 112, 140):
                mux(outer, "resize-window", "-x", str(width), "-y", "42")
                time.sleep(0.35)
                rows = mux(outer, "capture-pane", "-p").splitlines()
                idx, label = find_model_badge(rows)
                if idx is None:
                    raise SystemExit(f"{args.runtime}: model control lost at {width}")
                if args.require_resolved and is_neutral_model_label(label):
                    raise SystemExit(
                        f"{args.runtime}: neutral model control after resize to {width}: {label}"
                    )
                print(
                    args.runtime,
                    width,
                    label,
                    flush=True,
                )
        finally:
            mux(outer, "send-keys", "C-q", check=False)
            mux(inner, "kill-server", check=False)
            mux(outer, "kill-server", check=False)


if __name__ == "__main__":
    main()
