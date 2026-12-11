//! End-to-end tests for `corral-tui` automatic update checking, background staging,
//! atomic replacement with rollback, Homebrew Cellar relaunch resolution, and real
//! subprocess `exec()` restart verification.

#![cfg(unix)]

use corral_tui::infra::updater::{
    apply_staged_dir, archive_name_for, check_and_stage_update, check_for_update_blocking,
    current_release_target, execute_upgrade_and_restart_for_exe, is_dismissed_today_at,
    is_version_staged_in, last_update_error_path, mark_dismissed_today, resolve_relaunch_exe,
    sha256_file, staging_root_dir, update_state_path, UpdateOffer, UpgradeRestartPlan,
};
use std::collections::HashMap;
use std::io::{Read, Write};
use std::net::TcpListener;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::thread;

fn unique_temp_dir(label: &str) -> PathBuf {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let dir = std::env::temp_dir().join(format!(
        "corral-updater-e2e-{label}-{}-{nanos}",
        std::process::id()
    ));
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

fn write_executable_script(path: &Path, body: &str) {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).unwrap();
    }
    std::fs::write(path, body).unwrap();
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o755)).unwrap();
}

#[derive(Clone)]
struct MockResponse {
    status: String,
    headers: Vec<(String, String)>,
    body: Vec<u8>,
}

struct MockHttpServer {
    base_url: String,
    stop: Arc<AtomicBool>,
    handle: Option<thread::JoinHandle<()>>,
}

impl MockHttpServer {
    fn start(routes: HashMap<String, MockResponse>) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        listener.set_nonblocking(true).unwrap();
        let stop = Arc::new(AtomicBool::new(false));
        let stop_bg = Arc::clone(&stop);
        let base_url = format!("http://{addr}");

        let handle = thread::spawn(move || {
            while !stop_bg.load(Ordering::Relaxed) {
                match listener.accept() {
                    Ok((mut stream, _)) => {
                        let _ = stream.set_nonblocking(false);
                        let _ = stream.set_read_timeout(Some(std::time::Duration::from_secs(2)));
                        let mut buf = [0u8; 4096];
                        let n = stream.read(&mut buf).unwrap_or(0);
                        let req = String::from_utf8_lossy(&buf[..n]);
                        let mut first_line = req.lines().next().unwrap_or("").split_whitespace();
                        let method = first_line.next().unwrap_or("GET");
                        let req_path = first_line.next().unwrap_or("/");

                        let resp = routes.get(req_path).cloned().unwrap_or(MockResponse {
                            status: "404 Not Found".to_string(),
                            headers: vec![("Content-Type".to_string(), "text/plain".to_string())],
                            body: b"not found".to_vec(),
                        });

                        let mut raw = format!(
                            "HTTP/1.1 {}\r\nContent-Length: {}\r\nConnection: close\r\n",
                            resp.status,
                            resp.body.len()
                        );
                        for (k, v) in &resp.headers {
                            raw.push_str(&format!("{k}: {v}\r\n"));
                        }
                        raw.push_str("\r\n");
                        let _ = stream.write_all(raw.as_bytes());
                        if method != "HEAD" {
                            let _ = stream.write_all(&resp.body);
                        }
                        let _ = stream.flush();
                    }
                    Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                        thread::sleep(std::time::Duration::from_millis(10));
                    }
                    Err(_) => break,
                }
            }
        });

        Self {
            base_url,
            stop,
            handle: Some(handle),
        }
    }
}

impl Drop for MockHttpServer {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(h) = self.handle.take() {
            let _ = h.join();
        }
    }
}

fn build_release_bundle(root: &Path, version: &str, target: &str) -> (String, Vec<u8>, String) {
    let payload_dir = root.join("payload");
    std::fs::create_dir_all(&payload_dir).unwrap();
    write_executable_script(
        &payload_dir.join("corral-tui-rs"),
        &format!("#!/bin/sh\necho \"LAUNCHED_NEW_TUI={version} ARGS=$*\"\n"),
    );
    write_executable_script(
        &payload_dir.join("corral-rs"),
        &format!("#!/bin/sh\necho \"LAUNCHED_NEW_CLI={version} ARGS=$*\"\n"),
    );

    let archive_name = archive_name_for(version, target);
    let archive_path = root.join(&archive_name);
    let status = Command::new("tar")
        .args(["-czf"])
        .arg(&archive_path)
        .arg("-C")
        .arg(&payload_dir)
        .args(["corral-tui-rs", "corral-rs"])
        .status()
        .unwrap();
    assert!(status.success(), "tar failed creating release bundle");

    let digest = sha256_file(&archive_path).unwrap();
    let bytes = std::fs::read(&archive_path).unwrap();
    let sums = format!("{digest}  {archive_name}\n");
    (archive_name, bytes, sums)
}

fn run_child_test(test_fn_name: &str, envs: &[(&str, String)]) -> std::process::Output {
    let test_exe = std::env::current_exe().unwrap();
    let mut cmd = Command::new(test_exe);
    cmd.args(["--exact", test_fn_name, "--ignored", "--nocapture"]);
    // Clear any inherited update overrides so each child is completely isolated.
    for key in [
        "CORRAL_DISABLE_UPDATE_CHECK",
        "CORRAL_DISABLE_AUTO_DOWNLOAD",
        "CORRAL_CHANNEL",
        "CORRAL_CACHE_DIR",
        "CORRAL_RELEASE_API_URL",
        "CORRAL_RELEASE_LATEST_URL",
        "CORRAL_UPDATE_BASE_URL",
        "CORRAL_UPDATE_NO_PAUSE",
    ] {
        cmd.env_remove(key);
    }
    for (k, v) in envs {
        cmd.env(k, v);
    }
    cmd.output().unwrap()
}

// ---------------------------------------------------------------------------
// Ignored child helpers (invoked by the E2E tests below via subprocess)
// ---------------------------------------------------------------------------

#[test]
#[ignore]
fn child_script_check_stage_and_exec_restart() {
    let target_exe = PathBuf::from(std::env::var("E2E_TARGET_EXE").unwrap());
    let mut offers: Vec<Option<UpdateOffer>> = Vec::new();
    check_and_stage_update(|offer| {
        offers.push(offer);
    });

    assert_eq!(
        offers.len(),
        2,
        "expected initial available offer + background ready offer, got: {offers:?}"
    );
    let first = offers[0].as_ref().expect("first offer");
    let second = offers[1].as_ref().expect("second offer");
    assert_eq!(first.latest, "9.9.9");
    assert_eq!(first.channel, "script");
    assert!(!first.ready);
    assert_eq!(second.latest, "9.9.9");
    assert_eq!(second.channel, "script");
    assert!(second.ready);

    let target = current_release_target().unwrap();
    assert!(is_version_staged_in(&staging_root_dir(), "9.9.9", target));

    let plan = UpgradeRestartPlan {
        version: second.latest.clone(),
        channel: second.channel.clone(),
    };
    let args = vec!["--demo".to_string(), "--lang".to_string(), "zh".to_string()];
    // On Unix, this replaces the process image via exec() with the newly installed corral-tui-rs!
    execute_upgrade_and_restart_for_exe(&plan, &target_exe, &args);
    panic!("execute_upgrade_and_restart_for_exe should have exec()'d the new binary");
}

#[test]
#[ignore]
fn child_api_fallback_and_dismiss() {
    let offer = check_for_update_blocking().expect("expected update offer from API fallback");
    assert_eq!(offer.latest, "9.9.8");
    assert_eq!(offer.channel, "script");
    assert!(!offer.ready);

    // Dismiss with leading 'v' prefix and verify both normalized and raw forms are dismissed.
    mark_dismissed_today("v9.9.8");
    let today = chrono::Local::now().format("%Y-%m-%d").to_string();
    assert!(is_dismissed_today_at(&update_state_path(), "9.9.8", &today));
    assert!(is_dismissed_today_at(
        &update_state_path(),
        "v9.9.8",
        &today
    ));

    // Subsequent update check must now return None.
    assert!(check_for_update_blocking().is_none());
}

#[test]
#[ignore]
fn child_brew_upgrade_and_exec_restart() {
    let old_cellar_exe = PathBuf::from(std::env::var("E2E_TARGET_EXE").unwrap());
    let plan = UpgradeRestartPlan {
        version: "9.9.9".to_string(),
        channel: "brew".to_string(),
    };
    let args = vec!["--project".to_string(), "demo".to_string()];
    execute_upgrade_and_restart_for_exe(&plan, &old_cellar_exe, &args);
    panic!("brew upgrade should have exec()'d the new Homebrew binary");
}

#[test]
#[ignore]
fn child_failed_stage_and_failed_upgrade_relaunch_old() {
    let target_exe = PathBuf::from(std::env::var("E2E_TARGET_EXE").unwrap());
    let mut offers: Vec<Option<UpdateOffer>> = Vec::new();
    check_and_stage_update(|offer| {
        offers.push(offer);
    });
    // Server returned 404 for SHA256SUMS: initial offer emitted, ready offer NOT emitted,
    // and error recorded to last-update-error.txt.
    assert_eq!(
        offers.len(),
        1,
        "expected only initial offer, got {offers:?}"
    );
    assert!(!offers[0].as_ref().unwrap().ready);
    let err_log = std::fs::read_to_string(last_update_error_path())
        .expect("background staging error should be recorded");
    assert!(
        err_log.contains("background staging v9.9.9 failed"),
        "unexpected error log: {err_log}"
    );

    let plan = UpgradeRestartPlan {
        version: "9.9.9".to_string(),
        channel: "script".to_string(),
    };
    let args = vec!["--keep".to_string()];
    execute_upgrade_and_restart_for_exe(&plan, &target_exe, &args);
    panic!("failed upgrade should have relaunched the old binary");
}

// ---------------------------------------------------------------------------
// Top-level E2E tests
// ---------------------------------------------------------------------------

#[test]
fn e2e_script_channel_auto_check_stage_upgrade_and_exec_restart() {
    let Some(target) = current_release_target() else {
        return;
    };
    let root = unique_temp_dir("script-e2e");
    let cache_dir = root.join("cache");
    let install_dir = root.join("bin");
    std::fs::create_dir_all(&cache_dir).unwrap();
    std::fs::create_dir_all(&install_dir).unwrap();

    let installed_tui = install_dir.join("corral-tui-rs");
    write_executable_script(
        &installed_tui,
        "#!/bin/sh\necho \"LAUNCHED_OLD_TUI=1.0.29 ARGS=$*\"\n",
    );

    let (archive_name, archive_bytes, sums_text) = build_release_bundle(&root, "9.9.9", target);

    let mut routes = HashMap::new();
    routes.insert(
        "/releases/latest".to_string(),
        MockResponse {
            status: "302 Found".to_string(),
            headers: vec![("Location".to_string(), "/releases/tag/v9.9.9".to_string())],
            body: Vec::new(),
        },
    );
    routes.insert(
        "/releases/tag/v9.9.9".to_string(),
        MockResponse {
            status: "200 OK".to_string(),
            headers: vec![("Content-Type".to_string(), "text/html".to_string())],
            body: b"ok".to_vec(),
        },
    );
    routes.insert(
        "/download/SHA256SUMS".to_string(),
        MockResponse {
            status: "200 OK".to_string(),
            headers: vec![("Content-Type".to_string(), "text/plain".to_string())],
            body: sums_text.into_bytes(),
        },
    );
    routes.insert(
        format!("/download/{archive_name}"),
        MockResponse {
            status: "200 OK".to_string(),
            headers: vec![(
                "Content-Type".to_string(),
                "application/octet-stream".to_string(),
            )],
            body: archive_bytes,
        },
    );

    let server = MockHttpServer::start(routes);

    let out = run_child_test(
        "child_script_check_stage_and_exec_restart",
        &[
            ("CORRAL_CHANNEL", "script".to_string()),
            ("CORRAL_CACHE_DIR", cache_dir.display().to_string()),
            (
                "CORRAL_RELEASE_LATEST_URL",
                format!("{}/releases/latest", server.base_url),
            ),
            (
                "CORRAL_UPDATE_BASE_URL",
                format!("{}/download", server.base_url),
            ),
            ("E2E_TARGET_EXE", installed_tui.display().to_string()),
        ],
    );

    let stdout = String::from_utf8_lossy(&out.stdout);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        out.status.success(),
        "child failed: status={:?}\nstdout={stdout}\nstderr={stderr}",
        out.status
    );
    assert!(
        stdout.contains("LAUNCHED_NEW_TUI=9.9.9 ARGS=--demo --lang zh"),
        "expected exec() of upgraded binary with preserved args, got stdout={stdout}\nstderr={stderr}"
    );

    // Verify sibling `corral` symlink -> `corral-rs` was also upgraded and works.
    let cli_out = Command::new(install_dir.join("corral"))
        .arg("--version")
        .output()
        .unwrap();
    assert!(cli_out.status.success());
    let cli_stdout = String::from_utf8_lossy(&cli_out.stdout);
    assert!(
        cli_stdout.contains("LAUNCHED_NEW_CLI=9.9.9 ARGS=--version"),
        "unexpected upgraded cli output: {cli_stdout}"
    );

    // Staging dir for 9.9.9 should be cleaned up and no error file should remain.
    assert!(!cache_dir.join("update-staging").join("9.9.9").exists());
    assert!(!cache_dir.join("last-update-error.txt").exists());

    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn e2e_api_fallback_and_dismiss_for_today() {
    let root = unique_temp_dir("api-dismiss");
    let cache_dir = root.join("cache");
    std::fs::create_dir_all(&cache_dir).unwrap();

    let mut routes = HashMap::new();
    routes.insert(
        "/api/releases/latest".to_string(),
        MockResponse {
            status: "200 OK".to_string(),
            headers: vec![("Content-Type".to_string(), "application/json".to_string())],
            body: br#"{"tag_name":"v9.9.8"}"#.to_vec(),
        },
    );
    let server = MockHttpServer::start(routes);

    let out = run_child_test(
        "child_api_fallback_and_dismiss",
        &[
            ("CORRAL_CHANNEL", "script".to_string()),
            ("CORRAL_CACHE_DIR", cache_dir.display().to_string()),
            (
                "CORRAL_RELEASE_API_URL",
                format!("{}/api/releases/latest", server.base_url),
            ),
        ],
    );
    let stdout = String::from_utf8_lossy(&out.stdout);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        out.status.success(),
        "child failed: status={:?}\nstdout={stdout}\nstderr={stderr}",
        out.status
    );

    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn e2e_homebrew_upgrade_exec_restarts_new_cellar_version() {
    let root = unique_temp_dir("brew-e2e");
    let cache_dir = root.join("cache");
    let prefix = root.join("homebrew");
    let old_bin_dir = prefix.join("Cellar/corral/1.0.29/bin");
    let new_bin_dir = prefix.join("Cellar/corral/9.9.9/bin");
    let linked_bin_dir = prefix.join("bin");
    std::fs::create_dir_all(&cache_dir).unwrap();
    std::fs::create_dir_all(&old_bin_dir).unwrap();
    std::fs::create_dir_all(&linked_bin_dir).unwrap();

    let old_tui = old_bin_dir.join("corral-tui-rs");
    write_executable_script(
        &old_tui,
        "#!/bin/sh\necho \"LAUNCHED_BREW_OLD=1.0.29 ARGS=$*\"\n",
    );

    let linked_tui = linked_bin_dir.join("corral-tui-rs");
    std::os::unix::fs::symlink(&old_tui, &linked_tui).unwrap();

    // Fake sibling `corral` CLI simulating `corral update --version 9.9.9`:
    // installs 9.9.9 Cellar binary, relinks prefix/bin/corral-tui-rs, and removes old Cellar.
    let fake_corral = old_bin_dir.join("corral");
    write_executable_script(
        &fake_corral,
        &format!(
            r#"#!/bin/sh
set -eu
mkdir -p "{new_dir}"
cat <<'EOF' > "{new_tui}"
#!/bin/sh
echo "LAUNCHED_BREW_NEW=9.9.9 ARGS=$*"
EOF
chmod 755 "{new_tui}"
ln -sf "{new_tui}" "{linked}"
rm -rf "{old_cellar}"
exit 0
"#,
            new_dir = new_bin_dir.display(),
            new_tui = new_bin_dir.join("corral-tui-rs").display(),
            linked = linked_tui.display(),
            old_cellar = prefix.join("Cellar/corral/1.0.29").display(),
        ),
    );

    let out = run_child_test(
        "child_brew_upgrade_and_exec_restart",
        &[
            ("CORRAL_CHANNEL", "brew".to_string()),
            ("CORRAL_CACHE_DIR", cache_dir.display().to_string()),
            ("E2E_TARGET_EXE", old_tui.display().to_string()),
        ],
    );
    let stdout = String::from_utf8_lossy(&out.stdout);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        out.status.success(),
        "brew upgrade child failed: status={:?}\nstdout={stdout}\nstderr={stderr}",
        out.status
    );
    assert!(
        stdout.contains("LAUNCHED_BREW_NEW=9.9.9 ARGS=--project demo"),
        "expected Homebrew relaunch to exec new 9.9.9 binary, got stdout={stdout}\nstderr={stderr}"
    );
    assert!(
        !old_tui.exists(),
        "old Cellar binary should have been cleaned up"
    );

    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn e2e_failed_stage_and_upgrade_records_error_and_relaunches_old_binary() {
    let root = unique_temp_dir("fail-e2e");
    let cache_dir = root.join("cache");
    let install_dir = root.join("bin");
    std::fs::create_dir_all(&cache_dir).unwrap();
    std::fs::create_dir_all(&install_dir).unwrap();

    let installed_tui = install_dir.join("corral-tui-rs");
    write_executable_script(
        &installed_tui,
        "#!/bin/sh\necho \"LAUNCHED_OLD_TUI=1.0.29 ARGS=$*\"\n",
    );

    // Server advertises 9.9.9 but returns 404 for /download/SHA256SUMS.
    let mut routes = HashMap::new();
    routes.insert(
        "/releases/latest".to_string(),
        MockResponse {
            status: "302 Found".to_string(),
            headers: vec![("Location".to_string(), "/releases/tag/v9.9.9".to_string())],
            body: Vec::new(),
        },
    );
    routes.insert(
        "/releases/tag/v9.9.9".to_string(),
        MockResponse {
            status: "200 OK".to_string(),
            headers: vec![("Content-Type".to_string(), "text/html".to_string())],
            body: b"ok".to_vec(),
        },
    );
    let server = MockHttpServer::start(routes);

    let out = run_child_test(
        "child_failed_stage_and_failed_upgrade_relaunch_old",
        &[
            ("CORRAL_CHANNEL", "script".to_string()),
            ("CORRAL_CACHE_DIR", cache_dir.display().to_string()),
            (
                "CORRAL_RELEASE_LATEST_URL",
                format!("{}/releases/latest", server.base_url),
            ),
            (
                "CORRAL_UPDATE_BASE_URL",
                format!("{}/download", server.base_url),
            ),
            ("CORRAL_UPDATE_NO_PAUSE", "1".to_string()),
            ("E2E_TARGET_EXE", installed_tui.display().to_string()),
        ],
    );
    let stdout = String::from_utf8_lossy(&out.stdout);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        out.status.success(),
        "failed-upgrade fallback child failed: status={:?}\nstdout={stdout}\nstderr={stderr}",
        out.status
    );
    assert!(
        stdout.contains("LAUNCHED_OLD_TUI=1.0.29 ARGS=--keep"),
        "expected fallback relaunch of old binary, got stdout={stdout}\nstderr={stderr}"
    );
    let err_log = std::fs::read_to_string(cache_dir.join("last-update-error.txt")).unwrap();
    assert!(
        err_log.contains("upgrade to v9.9.9 failed"),
        "expected upgrade failure in error log, got: {err_log}"
    );

    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn e2e_apply_staged_dir_rolls_back_tui_when_cli_replace_fails() {
    let root = unique_temp_dir("rollback-e2e");
    let staged_dir = root.join("staged");
    let install_dir = root.join("bin");
    std::fs::create_dir_all(&staged_dir).unwrap();
    std::fs::create_dir_all(&install_dir).unwrap();

    std::fs::write(staged_dir.join("corral-tui-rs"), b"new-tui-v9.9.9").unwrap();
    std::fs::write(staged_dir.join("corral-rs"), b"new-cli-v9.9.9").unwrap();

    let installed_tui = install_dir.join("corral-tui-rs");
    std::fs::write(&installed_tui, b"old-tui-v1.0.29").unwrap();
    // Putting a directory at `corral-rs` forces `rename(file, dir)` to fail on Unix.
    std::fs::create_dir_all(install_dir.join("corral-rs")).unwrap();

    let err = apply_staged_dir(&staged_dir, &installed_tui).unwrap_err();
    assert!(
        err.contains("corral-rs"),
        "expected error mentioning corral-rs, got: {err}"
    );
    // corral-tui-rs MUST have been rolled back to the original bytes!
    assert_eq!(
        std::fs::read(&installed_tui).unwrap(),
        b"old-tui-v1.0.29",
        "corral-tui-rs was not rolled back after corral-rs replacement failed"
    );
    // No leftover .bak.* files should remain.
    for entry in std::fs::read_dir(&install_dir).unwrap().flatten() {
        let name = entry.file_name().to_string_lossy().to_string();
        assert!(
            !name.contains(".bak."),
            "leftover backup file after rollback: {name}"
        );
    }

    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn resolve_relaunch_exe_handles_brew_bin_opt_and_script_paths() {
    let root = unique_temp_dir("resolve-relaunch");
    let prefix = root.join("homebrew");
    let cellar_exe = prefix.join("Cellar/corral/1.0.29/bin/corral-tui-rs");
    let opt_exe = prefix.join("opt/corral/bin/corral-tui-rs");
    let linked_exe = prefix.join("bin/corral-tui-rs");
    std::fs::create_dir_all(cellar_exe.parent().unwrap()).unwrap();
    std::fs::write(&cellar_exe, b"old").unwrap();

    let brew_plan = UpgradeRestartPlan {
        version: "9.9.9".to_string(),
        channel: "brew".to_string(),
    };

    // Neither bin nor opt exists -> falls back to original_exe.
    assert_eq!(resolve_relaunch_exe(&brew_plan, &cellar_exe), cellar_exe);

    // Only opt/corral/bin/corral-tui-rs exists -> prefers opt.
    std::fs::create_dir_all(opt_exe.parent().unwrap()).unwrap();
    std::fs::write(&opt_exe, b"opt").unwrap();
    assert_eq!(resolve_relaunch_exe(&brew_plan, &cellar_exe), opt_exe);

    // Linked prefix/bin/corral-tui-rs exists -> prefers linked bin.
    std::fs::create_dir_all(linked_exe.parent().unwrap()).unwrap();
    std::fs::write(&linked_exe, b"linked").unwrap();
    assert_eq!(resolve_relaunch_exe(&brew_plan, &cellar_exe), linked_exe);

    // Script channel always returns original_exe.
    let script_plan = UpgradeRestartPlan {
        version: "9.9.9".to_string(),
        channel: "script".to_string(),
    };
    assert_eq!(resolve_relaunch_exe(&script_plan, &cellar_exe), cellar_exe);

    let _ = std::fs::remove_dir_all(&root);
}
