# Release runbook

Single entry for publishing the CLI, the Mac client and the iPhone client. When asked to release,
read only this page. Open another guide only when a phase failure names it.

## Decisions (owner, 2026-10-27)

- `scripts/release.py` drives every release. Do not hand-edit version files, copy export recipes
  from task directories, or write one-off build, install or verification scripts.
- For a full release explicitly including all changes, reconcile remote commits and review tracked and untracked local product changes before preparing notes. Commit the complete set on `main` and compare the worktree with the snapshot before `start`. The driver clones committed files only. Do not include secrets or transient build outputs.
- Default scope: every component that `plan` recommends, meaning product commits since its
  current version and release notes ready. Ask the owner only when `plan` recommends nothing,
  or when it reports a hold or missing notes that you cannot resolve from the commits.
- Gates: a new test failure or new compiler/build warning blocks publication. An entry
  registered in `scripts/release_known_issues.json` (in `cli/` or `apple/`) passes and is
  listed in the summary. Register an entry only with its origin, reason, residual risk,
  follow-up and evidence. On macOS the CLI suite must pass completely. Linux test failures may
  match registered environment-specific entries.
- Versions below 1.0 jump straight to 1.0.0 (owner, 2026-11-19): select those components and pass
  `--bump major`, which takes each of them to `1.0.0` in one step. A component already at 1.0 or
  above keeps its normal step and stays unpublished when only the 0.x components are being
  raised, because a version milestone changes no code of its own.
- **Coupled CLI, Mac & iPhone versions and release order (owner, 2026-11-20; expanded to iPhone 2026-12-14):** `cli`, `mac`, and `ios` share one synchronized `X.Y.Z` version line (`1.1.0+`, converging the legacy `1.0.34` CLI/Mac and `1.0.247` iPhone lines monotonically at `1.1.0`, then stepping `1.1.1`, `1.1.2`, … together; per-platform Apple `CURRENT_PROJECT_VERSION` build numbers continue incrementing monotonically). Whenever any of `cli`, `mac`, or `ios` has product changes (or their current versions differ), `plan` recommends **all three** at the same synchronized next version (`max(cli, mac, ios)` plus the highest requested step, auto-promoting the one-time `1.0.34`/`1.0.247` convergence to `1.1.0`). If one repository (`cli/` or `apple/`) has zero product commits and no manual `## Unreleased` entry, `start` automatically prepends bilingual version-sync notes (without ASCII semicolons) for that side; any block or `Release: hold` on any of the three holds all three. `start` automatically couples `cli`, `mac`, and `ios` whenever any of them is selected, and `mac.publish` waits for `cli.verify` to succeed before publishing Mac assets and Homebrew Cask so Mac clients always find the matching CLI version already published.
- Version-only milestone release: `plan` recommends nothing by design because no product commits
  exist. Write notes that state behavior is unchanged from the current version, commit only the
  changelogs, then `start --components <list> --bump major`.
- Per-release evidence (logs, receipts, checksums, screenshots) stays in the release workspace.
  Guides record only durable findings. Cross-project release speed patterns (persistent caches,
  16 GB Mac heavy-build locking, overlapped notarization, server-digest verification and
  `.leakignore` comment hygiene) live in [OPEN_SOURCE_GITHUB_GUIDE.md](~/.config/agentsync/docs/OPEN_SOURCE_GITHUB_GUIDE.md#63-发布收尾不能强依赖-ci本机一条命令跑完) and [macos-signing-notarization-distribution.md](~/Codes/_standards/workspace-docs/swift-docs/macos-signing-notarization-distribution.md#七发版脚本骨架与本机优先原则).
- iPhone delivery succeeds once the AppShelf upload is verified. If direct installation fails,
  report it together with the Safari installation steps. Diagnosing MDM or AppShelf is a
  separate task. Report `verified_mdm` as an installation confirmed on enrolled devices,
  while keeping the configured target's installation unverified unless separately checked:
  the MDM records do not map device IDs to CoreDevice names. An unavailable or unverified
  target is not proof that the app is absent. The 1.0.12 release driver's summary incorrectly
  labels these states as `not installed`; inspect `logs/ios.deliver.log` for older releases and
  check the target directly when it becomes available.

## Commands

Run from the Corral workspace root. Every command prints one compact JSON object.
`start` launches the release drivers in the background. Run the potentially nine-minute `wait`
in a background worker with completion/failure notification, never as a blocking foreground tool call;
continue the same run through publication and verification. Use `status` for a one-shot check.

```bash
python3 cli/scripts/release.py sync-deps --commit      # sync seshkit-core / seshctl-core git revs
python3 cli/scripts/release.py plan                    # versions, changes, notes, recommendation
python3 cli/scripts/release.py start                   # preflight, bump, commit, snapshot, start background run
python3 cli/scripts/release.py start --components cli,ios
python3 cli/scripts/release.py wait                    # until done, a new failure, or 9 minutes
python3 cli/scripts/release.py status                  # one-shot state without waiting
python3 cli/scripts/release.py resume                  # restart stopped lanes after fixing the cause
python3 cli/scripts/release.py summary                 # links and limits for the final reply
python3 cli/scripts/release.py rehearse --components mac,ios   # non-publishing phases only
```

When the iPhone screen cannot be checked before a direct install and launch, use
`start --ios-upload-only`. This keeps the AppShelf delivery and MDM readback without
attempting to foreground Corral on the phone. The choice is saved for `resume`.

`--bump minor|major` overrides the patch step. A `Release: minor` or `Release: major` line
under `## Unreleased` has the same effect. `Release: hold <reason>` keeps the component out
of the default scope. `start` runs a fast preflight (`gh auth`, `linux_host` SSH, export recipe,
Developer ID identity) before cloning or bumping versions.

## Release notes

`plan` reads `## Unreleased` in `cli/CHANGELOG.md` and `apple/CHANGELOG.md`. Each must hold
`### English` and `### 简体中文` with user-visible changes. When `plan` reports
`notes: missing`, write the notes from the listed commit subjects, commit only the changelog,
and rerun `plan`. `start` turns the section into the version heading for publication.
The iPhone driver passes the complete bilingual body to `ios-deliver`. Verify the uploaded
`app.Notes` in the saved delivery receipt against `apple-notes.md` in the release workspace.
Until the shared uploader uses literal multipart fields, keep ASCII semicolons out of the
body (see the [shared AppShelf guide](~/.config/agentsync/docs/APPSHELF_INSTALL_SHELF_GUIDE.md)).

## Phases

`start` commits only the version files and changelogs, clones each repository at that commit
into `~/.config/corral/development/releases/<id>/`, and runs one detached driver per lane.
Release progress lives in the workspace state and is read via `status` or `wait`; release
commands do not update repository taskboards.
Each phase runs through `agent_workflow.py`, so the machine-wide resource locks shared with other
agents apply, and a busy resource is awaited rather than failed:

| Lane | Phases |
|---|---|
| CLI | `cli.env` (verify Rust toolchain + tmux) → `cli.gate` (pure-Rust fmt, clippy, cargo test & smoke) → `cli.build` (4 pure-Rust tarballs + Windows zip using persistent `~/.cache/corral-release/cargo-target`; stages real binary as `corral` with `corral-rs -> corral` compatibility symlink, packages and Developer ID signs `CorralHost.app` (`com.caozc.corral.host`, `--options runtime`, `LSBackgroundOnly`) inside macOS archives via `corral-rs/scripts/package-macos-host-app.sh`; fails if Developer ID signing is unavailable; serialized on `corral-heavy-build`; warnings gate) → `cli.linux` (verify Linux binary archive & pure-Rust suite on Linux host) → `cli.tag` (skips duplicate pre-push test gate while keeping `leakgate`) → `cli.publish` (parallel GitHub upload, API digest verification, `SHA256SUMS`, pure-Rust Homebrew formula; skips duplicate `ci-test.py`) → `cli.verify` → `cli.install` (install `CorralHost.app` to `~/Library/Application Support/Corral/CorralHost.app` with `lsregister -f` and symlink `~/.local/bin/corral` + `corral-rs`, plus Homebrew upgrade/test). GitHub's `release.yml` builds only Linux archives; macOS archives are published exclusively by this local signed build, and `install.sh` preserves an existing Developer ID-signed CLI's signing identity on upgrade. |
| iPhone | `ios.build` (Release device build using persistent `~/.cache/corral-release/derived-data/ios-release`; serialized on `corral-heavy-build`; warnings gate) → `ios.deliver` (`ios-deliver`: AppShelf upload plus direct install when the phone is reachable) → `ios.push` (only without a Mac release, which pushes the commit itself) |
| Mac | `mac.export` (sanitized public tree; privacy preflight) → `mac.public` (public checkout commit) → `mac.analyze` (Debug build and static analysis using persistent `mac-debug` DerivedData; skipped on version-sync-only releases; warnings gate) → `mac.prepare` (Developer ID `arm64` archive — `Iroh.xcframework` is `macos-arm64` only — using persistent `mac-release` DerivedData; warnings gate) → `mac.install` (local install, relaunch, host connection check) → `mac.notarize` (notarize/staple app + DMG and build appcast immediately without waiting for `cli.verify`) → `mac.publish` (wait for `cli.verify`, then GitHub release, update feed, Homebrew Cask) |

A gate failure stops its own lane before anything is published. The other lanes continue.
`rehearse` runs the same phases in a scratch workspace with versions bumped only inside the
clones. It skips tagging, pushing, uploading, publishing and installing.

## When a phase fails

`wait` and `status` report the failed phase, the reason, the log path and at most 20 relevant
lines. Read the full log only when those lines do not explain the failure. `wait` returns as soon
as a phase fails, so you can fix that lane while the others keep running. Fix the cause, then run
`resume`: it restarts only stopped lanes and skips phases that already succeeded. Code fixes to
`release.py` itself take effect on resume. For a source fix the release needs, commit it on
`main`, then run `resume --refresh cli` (or `apple`): the pinned clone fast-forwards to it and
that repository's lanes rerun from the start. Refresh is refused once a lane has published.

- If `sync-deps` finds multiple `seshkit-core` revisions (including a transitive pin through SeshCtl), Cargo needs the source-qualified package ID for the previous direct revision. Keep the transitive pin intact and verify the lockfile diff before starting.
- A delivered Apple build must never be overwritten or reused. When an unpublished desktop release needs replacement after an iPhone upload and Mac local install, preserve all prior receipts and use a separate pinned release workspace with higher builds for both Apple platforms. Confirm public tags are absent and build only from reviewed commits. Never resume a stale Apple artifact based on notes or commit messages alone.
- 1.2.0 excludes Ideas. Inspect both client bundles, executable symbols/strings, public export trees, change logs and delivery notes before publishing. Do not include the journal, its RPCs or UI in the release. A private development source file is not a shipping entry point. The CLI broker must compile without unused mutable bindings on non-macOS targets.
- Privacy preflight: add the value to `replace_all` in the private recipe so every exported
  file is covered, or add a per-path rule there. If a `replacement_file` is stale, refresh the
  file and its `source_sha256`. The recipe format is in
  [PUBLIC_SOURCE_EXPORT_GUIDE](PUBLIC_SOURCE_EXPORT_GUIDE.md).
- Fresh iOS-only workspace reports missing `logs/ios.deliver.log` after delivery: reconcile the durable `ios-deliver` job before retrying any external effect. A workflow-backed build writes its log outside the release workspace, so it does not create the release's `logs/` directory. `Context.log()` must create that parent for directly written phase logs. For affected older drivers, create only the release workspace's `logs/` directory and `resume`; the existing artifact/device job reuses its confirmed upload and installation. Do not rebuild, reinstall or upload a different artifact merely because recording its result failed.
- `CoupledReleaseTests` must run in a standalone CLI checkout. The CLI CI checkout has no sibling Apple repository; use temporary CLI and Apple changelog/version fixtures for the release planner and starter tests. A missing sibling `apple/CHANGELOG.md` or `apple/project.yml` is a fixture defect, and does not justify skipping the coupling checks.
- Python 3.10 public CI can fail editable official-plugin installation with `invalid_plugin` when console-script discovery imports the Python 3.11-only `tomllib`. The supported Python 3.10 path needs the `tomli` backport declared in the runtime dependencies and used for TOML parsing; verify the actual installed Python 3.10 path and the tagged CI before treating the release workflow as healthy.
- New warning: fix it if it is in owned code. Otherwise register it with an assessment.
- New Linux failure: fix it. Register it only after showing that it also fails on the
  previous release tag on the same host, or after you have identified an environment cause.
  CLI history fixtures that expect Claude Code and Codex in query results provide disposable
  executables on their own `PATH`; the installed-runtime filter must not depend on the CI host's setup.
  The Linux release gate requires Cargo on its configured host and a real full-suite report;
  the version, describe, and TUI archive smoke checks alone do not establish suite coverage.
- Leak-gate block on the public tag push (2026-11-17): the updated `generic-api-key` rule
  flagged three public-by-design values — the Developer Team ID inside the Keychain access
  group (also public in `project.yml`), a SHA-256 asset hash in the ChatDiagrams manifest and
  the Sparkle `SUPublicEDKey`. Verify each is a non-secret, then append the reported `fp:`
  lines with a review comment to the private `.leakignore` **and** to
  `~/.config/corral/release/apple-export/files/.leakignore`, and set the recipe's
  `.leakignore` `source_sha256` to the private file's digest. The prepared public checkout is
  one commit that publish must recreate, and `resume --refresh` is refused once `mac.install`
  succeeded, so the exempted copy reaches a tag only through a new release: restate the
  pending notes under `## Unreleased` and replace the unpublished version's section with one
  `Not published. Its changes ship in <next>.` line.
- A private tag can land before the same public CLI tag is rejected. Compare the pinned tag's
  history with the fetched public `main`, and validate any flagged test literal against the
  infrastructure inventory without printing the address. In the 1.0.4 run, both flagged fixture
  values matched live interfaces; the offending commit was not present on public `main`.
  Never allowlist real endpoints, skip the gate or move the accepted private tag. Per owner
  decision (2026-11-27), `cli.tag` now pushes full history only to private `origin` and exports
  a sanitized `git archive HEAD` snapshot commit onto public `github/main` (retaining full
  `leakgate` checks on the public push) so private commit ancestry never reaches GitHub. Future
  network tests should use deliberately synthetic fixtures unrelated to any actual interface or
  overlay address.
- A concurrent iPhone shipment can advance private Apple `main` while a Mac release notarizes. If the Mac tag was accepted and only `main` was rejected as non-fast-forward, use a clean checkout of current private `main` to merge the pinned Mac release commit. Review the merge against the new parent: only the Mac version/build and its release notes should change; the iPhone version and source must stay intact. Push a fast-forward update, confirm the original tag did not move, then `resume` the same prepared artifacts. The merged main commit does not become the Mac artifact source.
- Network or notarization interruption: `resume` reuses confirmed artifacts and receipts. Reconcile an unknown external outcome against the target first; do not assume every backend offers exactly-once publication. If a newer version has since shipped, do not resume an older release over its current feed or Homebrew entry.
- A detached Mac `public-source-push` can fail with Keychain error `-25320` and `could not read Username for 'https://github.com'`, even after notarization (observed in 1.0.12). Inspect the phase's `public-source-push*.log` and reconcile the public state before retrying. A later release succeeded; the original credential failure was not independently repaired or retested.
- `mac.publish` read timeout after upload (2026-11-19): the anonymous digest check of an already
  uploaded asset (`download()` in `publish_public_release`) read-timed out, so the release existed
  with every asset while the latest flag, feeds, source release and Homebrew Cask stayed undone.
  Compare the release's asset digests with the workspace artifacts, then `resume`: an existing
  release and its matching assets are re-verified instead of recreated, no duplicate appears, and
  the remaining steps complete. In particular, the shared AppShelf guide documents that an upload retry without a confirmed receipt can create a duplicate shelf release.

### Hosted CLI release diagnostics

The v1.1.1 public release and checksums were verified separately from the installed binary. Archived preparation runs
flagged the real-PTY Chat → TUI / mock-agent stage: the harness assumed legacy footer labels and the default
Actions-menu item. The local gate now clicks the visible Chat and Terminal tabs by rendered terminal columns,
requires real inner-screen output across the round trip, then continues with typing, scroll, resize and keepalive.
On macOS, the mock must redraw on a terminal resize signal even if consecutive size samples match. A quick
round trip can clip the inner screen before it returns to the same dimensions. The test now returns to Terminal
as soon as the Chat composer is visible, with no fixed sleep. Passing this synthetic PTY check still does not
certify a real Pi provider, Windows, or a newly packaged release. Keep those gates distinct.


The 1.0.1 GitHub release workflow ran the Node 20 declarations in checkout, setup-python, artifact upload/download, and the release action under Node 24. Their bundles emitted `punycode`, `url.parse()`, and `Buffer()` deprecations. The full release workflow passed; these are action-runtime dependencies, not modules shipped in Corral. Upgrade to releases whose action metadata declares a supported runtime and recheck every build and publication job before the legacy runner path is removed. See [GitHub's runtime notice](https://github.blog/changelog/2025-09-19-deprecation-of-node-20-on-github-actions-runners).

Root-pip notices came from Maturin's disposable Linux wheel build containers. They did not change the host or installation path, and all four Linux wheels were published with verified checksums. If the builder image starts enforcing a different interpreter policy, validate a supported image or isolated build environment rather than suppressing the warning on runners.

## Private configuration

`~/.config/corral/release/` stays outside every repository:

- `config.json`: `linux_host` (an SSH alias) and `ios_device` (the `ios-deliver` device name).
- `apple-export/recipe.json` and its replacement files: the single maintained public-export
  recipe for the Apple repository.

## Final reply

Report what `summary` returns: the published version links, the local installation result,
the iPhone delivery outcome, matched known issues and remaining limits. Do not copy logs.

<!-- 该文档整理/压缩于 2026-11-15 -->
