//! End-to-end subprocess tests for `promptseam ingest` (Claude Code & Gemini CLI) and `setup`.

use std::{
    fs,
    io::Write,
    path::{Path, PathBuf},
    process::{Command, Stdio},
    sync::atomic::{AtomicU64, Ordering},
};

use promptseam::{
    app::App,
    chain::{CheckStatus, SeamStatus},
    store,
};

static NEXT_ID: AtomicU64 = AtomicU64::new(0);

fn temp_repo(name: &str) -> (PathBuf, PathBuf, PathBuf) {
    let id = NEXT_ID.fetch_add(1, Ordering::Relaxed);
    let root = std::env::temp_dir().join(format!(
        "promptseam-ingest-test-{}-{}-{}",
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
    let mut child = Command::new(env!("CARGO_BIN_EXE_promptseam"))
        .args(["ingest", harness, event])
        .env("PROMPTSEAM_HOME", home)
        .env_remove("PROMPTSEAM_SLOT")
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

    // 2. Full Gemini CLI flow in a second repo: BeforeAgent -> edit -> AfterTool fail -> AfterAgent.
    let (root2, _, repo2) = temp_repo("gemini-flow");
    let cwd2 = store::normalize_path(&repo2);
    assert_eq!(
        run_ingest(
            &home,
            "gemini",
            "SessionStart",
            &format!(r#"{{"session_id":"g1","cwd":"{cwd2}","hook_event_name":"SessionStart"}}"#)
        ),
        "{}"
    );
    assert_eq!(
        run_ingest(
            &home,
            "gemini",
            "BeforeAgent",
            &format!(
                r#"{{"session_id":"g1","cwd":"{cwd2}","hook_event_name":"BeforeAgent","prompt":"Add three()"}}"#
            )
        ),
        "{}"
    );
    fs::write(repo2.join("lib.rs"), "pub fn three() -> i32 { 3 }\n").unwrap();
    run_ingest(
        &home,
        "gemini",
        "AfterTool",
        &format!(
            r#"{{"session_id":"g1","cwd":"{cwd2}","hook_event_name":"AfterTool","tool_name":"run_shell_command","tool_input":{{"command":"cargo test"}},"tool_response":{{"exitCode":1}}}}"#
        ),
    );
    run_ingest(
        &home,
        "gemini",
        "AfterAgent",
        &format!(r#"{{"session_id":"g1","cwd":"{cwd2}","hook_event_name":"AfterAgent"}}"#),
    );

    // App discovers BOTH sessions (Claude + Gemini) from the shared global registry!
    let multi = App::load(repo.clone(), Some(home.join("sessions.json")));
    assert_eq!(multi.sessions.len(), 2);
    let gem = multi
        .sessions
        .iter()
        .find(|s| s.chain.harness.as_deref() == Some("gemini"))
        .unwrap();
    assert_eq!(gem.chain.active.prompts.len(), 1);
    assert_eq!(gem.chain.active.check_summary, CheckStatus::Failed);
    assert_eq!(gem.chain.active.live_seam, SeamStatus::Clean);

    // 3. Malformed stdin still exits 0 and prints {} (fail-open contract).
    assert_eq!(run_ingest(&home, "gemini", "BeforeAgent", "{broken"), "{}");

    // 4. `promptseam setup` prints both Claude & Gemini configs.
    let setup = Command::new(env!("CARGO_BIN_EXE_promptseam"))
        .args(["setup", "all"])
        .output()
        .unwrap();
    assert!(setup.status.success());
    let text = String::from_utf8_lossy(&setup.stdout);
    assert!(text.contains("promptseam ingest claude UserPromptSubmit"));
    assert!(text.contains("promptseam ingest gemini BeforeAgent"));
    assert!(text.contains("promptseam ingest antigravity PreInvocation"));
    let agy_only = Command::new(env!("CARGO_BIN_EXE_promptseam"))
        .args(["setup", "antigravity"])
        .output()
        .unwrap();
    let agy_only = String::from_utf8_lossy(&agy_only.stdout);
    assert!(agy_only.contains("promptseam ingest antigravity PostToolUse"));
    assert!(!agy_only.contains("promptseam ingest claude"));

    let _ = fs::remove_dir_all(&root);
    let _ = fs::remove_dir_all(&root2);
}

#[test]
fn antigravity_ingest_records_a_prompt_and_a_check() {
    let (root, home, repo) = temp_repo("agy-flow");
    // Antigravity, with the event name only on the command line, as `setup` prints it.
    let agy = |event: &str, extra: &str| {
        let cwd = serde_json::json!(store::normalize_path(&repo));
        let payload = format!(r#"{{ "conversationId": "agy-live", "cwd": {cwd}{extra} }}"#);
        assert_eq!(run_ingest(&home, "antigravity", event, &payload), "{}");
    };
    agy("SessionStart", "");
    agy(
        "PreInvocation",
        r#", "invocationNum": 0, "lastUserInput": "Test it""#,
    );
    fs::write(repo.join("lib.rs"), "pub fn one() -> i32 { 2 }\n").unwrap();
    agy(
        "PostToolUse",
        r#", "error": "", "result": "Command exited with code 0.\n\nCommand output:\nok\n",
           "toolCall": { "name": "run_command", "args": { "CommandLine": "cargo test" } }"#,
    );
    agy("Stop", "");
    let app = App::load(repo.clone(), Some(home.join("sessions.json")));
    assert_eq!(app.sessions.len(), 1);
    let chain = &app.sessions[0].chain;
    assert_eq!(chain.harness.as_deref(), Some("antigravity"));
    assert_eq!(chain.active.prompts.len(), 1);
    assert_eq!(chain.active.check_summary, CheckStatus::Passed);
    assert_eq!(chain.active.live_seam, SeamStatus::Clean);

    let _ = fs::remove_dir_all(&root);
}
