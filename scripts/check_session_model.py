"""Capture only Chat model badges from isolated, zero-prompt hosted sessions."""

import argparse
import os
import subprocess
import tempfile
import time
from pathlib import Path


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument(
        "runtime",
        choices=["claude", "codex", "cursor", "antigravity", "pi", "opencode"],
    )
    parser.add_argument("--bin", default="corral")
    parser.add_argument("--expect")
    parser.add_argument("--frame", type=Path)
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
            start = time.monotonic()
            while time.monotonic() - start < 22:
                time.sleep(0.4)
                rows = mux(outer, "capture-pane", "-p").splitlines()
                if len(rows) < 2 or "◇" not in rows[-2]:
                    continue
                label = rows[-2].rsplit("◇", 1)[-1].split("[", 1)[0].strip()
                if label != last:
                    print(
                        args.runtime,
                        round(time.monotonic() - start, 1),
                        label,
                        flush=True,
                    )
                    last = label
                if label not in ("Model", "模型") and time.monotonic() - start > 5:
                    break
            if args.frame:
                args.frame.write_text("\n".join(row[39:] for row in rows[-5:-1]))
            if not last or (args.expect and args.expect.lower() not in last.lower()):
                raise SystemExit(
                    f"{args.runtime}: expected {args.expect or 'a model control'}, got {last}"
                )
            for width in (96, 112, 140):
                mux(outer, "resize-window", "-x", str(width), "-y", "42")
                time.sleep(0.35)
                row = mux(outer, "capture-pane", "-p").splitlines()[-2]
                if "◇" not in row:
                    raise SystemExit(f"{args.runtime}: model control lost at {width}")
                print(
                    args.runtime,
                    width,
                    row.rsplit("◇", 1)[1].split("[", 1)[0].strip(),
                    flush=True,
                )
        finally:
            mux(outer, "send-keys", "C-q", check=False)
            mux(inner, "kill-server", check=False)
            mux(outer, "kill-server", check=False)


if __name__ == "__main__":
    main()
