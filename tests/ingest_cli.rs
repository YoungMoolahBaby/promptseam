//! End-to-end subprocess tests for `clearhead ingest` (Claude Code & Gemini CLI) and `setup`.

use std::{
    fs,
    io::Write,
    path::{Path, PathBuf},
    process::{Command, Stdio},
    sync::atomic::{AtomicU64, Ordering},
};

use clearhead::{
    app::App,
    chain::{CheckStatus, SeamStatus},
    store,
};

static NEXT_ID: AtomicU64 = AtomicU64::new(0);

fn temp_repo(name: &str) -> (PathBuf, PathBuf, PathBuf) {
    let id = NEXT_ID.fetch_add(1, Ordering::Relaxed);
    let root = std::env::temp_dir().join(format!(
        "clearhead-ingest-test-{}-{}-{}",
        name,
        std::process::id(),
        id
    ));
    let _ = fs::remove_dir_all(&root);
    let home = root.join("home");
    let repo = root.join("repo");
    fs::create_dir_all(&repo).unwrap();

    let git = |args: &[&str]| {
        let out = Command::new("git")
            .arg("-C")
            .arg(&repo)
            .args(args)
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "git {:?} failed: {}",
            args,
            String::from_utf8_lossy(&out.stderr)
        );
    };
    git(&["init", "-b", "main"]);
    git(&["config", "user.name", "Test User"]);
    git(&["config", "user.email", "test@example.com"]);
    fs::write(repo.join("lib.rs"), "pub fn one() -> i32 { 1 }\n").unwrap();
    git(&["add", "lib.rs"]);
    git(&["commit", "-m", "Initial"]);

    (root, home, repo)
}

fn run_ingest(home: &Path, harness: &str, event: &str, payload: &str) -> String {
    let mut child = Command::new(env!("CARGO_BIN_EXE_clearhead"))
        .args(["ingest", harness, event])
        .env("CLEARHEAD_HOME", home)
        .env_remove("CLEARHEAD_SLOT")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    child
        .stdin
        .take()
        .unwrap()
        .write_all(payload.as_bytes())
        .unwrap();
    let out = child.wait_with_output().unwrap();
    assert!(
        out.status.success(),
        "ingest failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8_lossy(&out.stdout).trim().to_string()
}

#[test]
fn claude_and_gemini_ingest_build_verified_chains_with_real_git_snapshots() {
    let (root, home, repo) = temp_repo("full-flow");
    let cwd = store::normalize_path(&repo);

    // 1. Claude session starts, submits prompt, edits file, passes test, ends turn.
    assert_eq!(
        run_ingest(
            &home,
            "claude",
            "UserPromptSubmit",
            &format!(
                r#"{{"session_id":"c1","cwd":"{cwd}","hook_event_name":"UserPromptSubmit","prompt":"Add two()"}}"#
            )
        ),
        "{}"
    );
    fs::write(
        repo.join("lib.rs"),
        "pub fn one() -> i32 { 1 }\npub fn two() -> i32 { 2 }\n",
    )
    .unwrap();
    run_ingest(
        &home,
        "claude",
        "PostToolUse",
        &format!(
            r#"{{"session_id":"c1","cwd":"{cwd}","hook_event_name":"PostToolUse","tool_name":"Bash","tool_input":{{"command":"cargo test"}},"tool_response":{{"exit_code":0}}}}"#
        ),
    );
    run_ingest(
        &home,
        "claude",
        "Stop",
        &format!(r#"{{"session_id":"c1","cwd":"{cwd}","hook_event_name":"Stop"}}"#),
    );

    // Load via App — should see verified clean seam + passing check on live working tree!
    let app = App::load(repo.clone(), Some(home.join("sessions.json")));
    assert_eq!(app.sessions.len(), 1);
    let chain = &app.sessions[0].chain;
    assert_eq!(chain.harness.as_deref(), Some("claude"));
    assert_eq!(chain.active.prompts.len(), 1);
    assert_eq!(chain.active.check_summary, CheckStatus::Passed);
    assert_eq!(chain.active.live_seam, SeamStatus::Clean);

    // 2. Malformed stdin still exits 0 and prints {} (fail-open contract).
    assert_eq!(run_ingest(&home, "gemini", "BeforeAgent", "{broken"), "{}");

    // 3. `clearhead setup` prints both Claude & Gemini configs.
    let setup = Command::new(env!("CARGO_BIN_EXE_clearhead"))
        .args(["setup", "all"])
        .output()
        .unwrap();
    assert!(setup.status.success());
    let text = String::from_utf8_lossy(&setup.stdout);
    assert!(text.contains("clearhead ingest claude UserPromptSubmit"));
    assert!(text.contains("clearhead ingest gemini BeforeAgent"));

    let _ = fs::remove_dir_all(&root);
}
