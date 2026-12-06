# corral-rs (Decoupled Pure-Rust Corral Workspace)

Zero-Python, zero-PyO3 Rust workspace for Corral, built directly on pinned remote `seshkit-core` (`97a4bd7`) and `seshctl-core` (`cf5b63d`). Local CLI entry `~/.local/bin/corral` symlinks directly to `~/.local/bin/corral-rs` (full Rust cutover; no Python parser fallback).

## Crate Architecture

- `crates/corral-core`: Pure domain library owning Corral's on-disk contracts (`paths`, `snapshot`, `attention`, `layout`, `scanner`, `search`, `control`) — byte-identical SHA-256 pane lock paths (`terminal-navigation/*.lock`), read-only `RunStore` A2A observation, schema-compatible `sidebar-snapshot.json`, `sidebar-layout.sqlite3`, and `session-attention.sqlite3`, plus in-process multi-runtime scanning via `seshkit-core`.
- `crates/corral-daemon`: Low-RSS background scanner, attention state machine, and orphan/dead-pane reclaimer (`DaemonLockGuard` single-instance lock, content-hash deduplicated atomic snapshot writes including title/excerpt fields, `seen_token`-preserving attention sync, and `reclaim.rs` with live-PID viewer verification and all-panes-dead session aggregation).
- `crates/corral-remote`: Pure-Rust high-availability `corral.v2` WebSocket/UDS remote gateway (`gateway.rs`), X25519 4-DH + ChaCha20-Poly1305 crypto (`crypto.rs`, contributory DH check, post-auth nonce increment, drop zeroization), persistent state/pairing store (`config.rs`), UDS bridge worker (`worker.rs`), and outbound Go relay client (`relay_client.rs`). Both `worker.rs` and `relay_client.rs` enforce fail-closed `allowed_device_keys` (decoding 64-char hex or base64 paired keys from `remote.json`) and offload RPC execution to `spawn_blocking`.
- `crates/corral-cli`: Unified `corral-rs` binary exposing `version`, `doctor`, `scan`, `list`, `search`, `runs`, `control`, `daemon`, `reclaim`, `gateway`, `worker`, `remote-status`, `remote-pair`, `serve`, and `tui` (delegating to `corral-tui-rs`).

For cross-project Rust cutover, Cargo dependency unification, ACP concurrency, and E2EE worker invariants, see `~/.config/agentsync/docs/AGENT_SESSION_INTEGRATION_GUIDE.md`.

## Build & Verify

```bash
cargo fmt --all --check
cargo clippy --workspace --all-targets -- -D warnings
cargo test --workspace
cargo build --release
```

## Install Locally

```bash
cp target/release/corral-rs ~/.local/bin/corral-rs
ln -sf ~/.local/bin/corral-rs ~/.local/bin/corral
cp ../spikes/corral-tui-rs/target/release/corral-tui-rs ~/.local/bin/corral-tui-rs
```
