//! End-to-end subprocess tests for `promptseam emit`.

use std::{
    fs,
    io::Write,
    path::PathBuf,
    process::{Command, Stdio},
    sync::atomic::{AtomicU64, Ordering},
};

use promptseam::{
    protocol::{AttentionState, EventPayload},
    store,
};

static NEXT_ID: AtomicU64 = AtomicU64::new(0);

fn temp_dir(name: &str) -> PathBuf {
    let id = NEXT_ID.fetch_add(1, Ordering::Relaxed);
    let dir = std::env::temp_dir().join(format!(
        "promptseam-cli-test-{}-{}-{}",
        name,
        std::process::id(),
        id
    ));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).unwrap();
    dir
}

fn bin() -> &'static str {
    env!("CARGO_BIN_EXE_promptseam")
}

#[test]
fn emit_records_all_five_event_kinds_and_updates_registry() {
    let root = temp_dir("all-events");
    let home = root.join("home");
    let repo = root.join("repo");
    let git_dir = repo.join(".git");
    fs::create_dir_all(&git_dir).unwrap();

    let run = |args: &[&str]| {
        let out = Command::new(bin())
            .args(args)
            .env("PROMPTSEAM_HOME", &home)
            .env_remove("PROMPTSEAM_SLOT")
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "command failed: {:?}\nstderr: {}",
            args,
            String::from_utf8_lossy(&out.stderr)
        );
    };

    let repo_s = repo.to_string_lossy().to_string();
    let git_s = git_dir.to_string_lossy().to_string();

    run(&[
        "emit",
        "session-start",
        "--harness",
        "claude",
        "--session",
        "s1",
        "--repo",
        &repo_s,
        "--git-dir",
        &git_s,
        "--slot",
        "2",
    ]);
    run(&[
        "emit",
        "prompt-start",
        "--harness",
        "claude",
        "--session",
        "s1",
        "--repo",
        &repo_s,
        "--git-dir",
        &git_s,
        "--prompt",
        "Wire protocol v1",
        "--head",
        "0f142ae",
        "--tree",
        "4b825dc",
    ]);
    run(&[
        "emit",
        "check",
        "--harness",
        "claude",
        "--session",
        "s1",
        "--repo",
        &repo_s,
        "--git-dir",
        &git_s,
        "--cmd",
        "cargo test",
        "--exit",
        "0",
        "--head",
        "0f142ae",
        "--tree",
        "9c11a0f",
    ]);
    run(&[
        "emit",
        "prompt-end",
        "--harness",
        "claude",
        "--session",
        "s1",
        "--repo",
        &repo_s,
        "--git-dir",
        &git_s,
        "--head",
        "0f142ae",
        "--tree",
        "9c11a0f",
    ]);
    run(&[
        "emit",
        "attention",
        "--harness",
        "claude",
        "--session",
        "s1",
        "--repo",
        &repo_s,
        "--git-dir",
        &git_s,
        "--state",
        "waiting",
        "--reason",
        "Approve bash",
    ]);

    let loaded = store::load_events(&store::events_path(&git_dir)).unwrap();
    assert_eq!(loaded.skipped_lines, 0);
    assert_eq!(loaded.events.len(), 5);
    assert_eq!(loaded.events[0].payload, EventPayload::SessionStart);
    assert!(matches!(
        loaded.events[1].payload,
        EventPayload::PromptStart { .. }
    ));
    assert!(matches!(
        loaded.events[2].payload,
        EventPayload::Check { passed: true, .. }
    ));
    assert!(matches!(
        loaded.events[3].payload,
        EventPayload::PromptEnd { .. }
    ));
    assert_eq!(
        loaded.events[4].payload,
        EventPayload::Attention {
            state: AttentionState::Waiting,
            reason: Some("Approve bash".to_string()),
        }
    );

    // Registry kept slot 2 even after subsequent events omitted --slot.
    let reg = store::load_registry(&home.join("sessions.json")).unwrap();
    assert_eq!(reg.sessions.len(), 1);
    assert_eq!(reg.sessions[0].slot, Some(2));
    assert_eq!(reg.sessions[0].harness, "claude");

    let _ = fs::remove_dir_all(&root);
}

#[test]
fn emit_json_stdin_and_rejects_invalid_args() {
    let root = temp_dir("json-stdin");
    let home = root.join("home");
    let repo = root.join("repo");
    let git_dir = repo.join(".git");
    fs::create_dir_all(&git_dir).unwrap();

    let repo_norm = repo.to_string_lossy().replace('\\', "/");
    let line = format!(
        r#"{{"v":1,"time":"2026-12-22T22:15:00-08:00","kind":"session_start","harness":"gemini","session_id":"g1","repo":"{repo_norm}","slot":3}}"#
    );

    let mut child = Command::new(bin())
        .args(["emit", "--json", "--git-dir"])
        .arg(&git_dir)
        .env("PROMPTSEAM_HOME", &home)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    child
        .stdin
        .take()
        .unwrap()
        .write_all(line.as_bytes())
        .unwrap();
    let out = child.wait_with_output().unwrap();
    assert!(
        out.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );

    let loaded = store::load_events(&store::events_path(&git_dir)).unwrap();
    assert_eq!(loaded.events.len(), 1);
    assert_eq!(loaded.events[0].harness, "gemini");
    assert_eq!(loaded.events[0].slot, Some(3));

    // Invalid slot fails cleanly without appending.
    let bad = Command::new(bin())
        .args([
            "emit",
            "session-start",
            "--harness",
            "gemini",
            "--session",
            "g1",
            "--slot",
            "9",
        ])
        .env("PROMPTSEAM_HOME", &home)
        .output()
        .unwrap();
    assert!(!bad.status.success());

    let _ = fs::remove_dir_all(&root);
}

#[test]
fn cli_version_and_subcommand_help_succeed() {
    for flag in ["--version", "-V", "version"] {
        let out = Command::new(bin()).arg(flag).output().unwrap();
        assert!(out.status.success(), "{flag} failed");
        let stdout = String::from_utf8_lossy(&out.stdout);
        assert!(
            stdout.contains(env!("CARGO_PKG_VERSION")),
            "expected version in '{stdout}'"
        );
    }

    for args in [
        &["--help"][..],
        &["emit", "--help"][..],
        &["ingest", "--help"][..],
        &["setup", "--help"][..],
    ] {
        let out = Command::new(bin()).args(args).output().unwrap();
        assert!(out.status.success(), "{args:?} failed");
        let stdout = String::from_utf8_lossy(&out.stdout);
        assert!(stdout.contains("Usage:"), "expected usage in '{stdout}'");
    }
}
