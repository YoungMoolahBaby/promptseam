//! Thin, pluggable harness adapters translating native agent hook JSON into Protocol v1.
//!
//! Adding a new coding harness requires only one small parser module returning `TranslatedEvent`.

pub mod claude;
pub mod gemini;

use std::{
    io::{self, Read},
    path::{Path, PathBuf},
};

use serde_json::Value;

use crate::{
    emit, git,
    protocol::{self, Event, EventPayload, PROTOCOL_VERSION},
    store,
};

/// Harness-agnostic intermediate event returned by any adapter's pure `translate()` function.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TranslatedEvent {
    pub harness: &'static str,
    pub session_id: String,
    pub cwd: PathBuf,
    pub time: Option<String>,
    pub payload: EventPayload,
}

/// Shared hook envelope extracted from native JSON payloads.
pub(crate) struct HookEnvelope {
    pub hook: String,
    pub session_id: String,
    pub cwd: PathBuf,
    pub time: Option<String>,
    pub raw: Value,
}

/// Parses common fields (`hook_event_name`, `session_id`, `cwd`, optional `timestamp`) from hook JSON.
pub(crate) fn parse_hook_envelope(
    event_hint: Option<&str>,
    raw_json: &str,
    default_session: &str,
) -> Result<Option<HookEnvelope>, String> {
    let trimmed = raw_json.trim();
    if trimmed.is_empty() {
        return Ok(None);
    }
    let raw: Value = serde_json::from_str(trimmed).map_err(|e| format!("invalid json: {e}"))?;

    let hook = raw
        .get("hook_event_name")
        .and_then(Value::as_str)
        .filter(|s| !s.trim().is_empty())
        .or(event_hint)
        .ok_or_else(|| "missing hook_event_name".to_string())?
        .to_string();
    let session_id = raw
        .get("session_id")
        .and_then(Value::as_str)
        .filter(|s| !s.trim().is_empty())
        .unwrap_or(default_session)
        .to_string();
    let cwd = raw
        .get("cwd")
        .and_then(Value::as_str)
        .filter(|s| !s.trim().is_empty())
        .map(PathBuf::from)
        .or_else(|| std::env::current_dir().ok())
        .ok_or_else(|| "missing cwd".to_string())?;
    let time = raw
        .get("timestamp")
        .and_then(Value::as_str)
        .map(ToString::to_string);

    Ok(Some(HookEnvelope {
        hook,
        session_id,
        cwd,
        time,
        raw,
    }))
}

/// Checks whether a hook's `tool_response` (or root payload) indicates command failure.
/// Treats `"error": false` and `"error": ""` as non-errors.
pub(crate) fn response_indicates_failure(val: &Value) -> bool {
    if let Some(resp) = val.get("tool_response") {
        if resp.get("is_error").and_then(Value::as_bool) == Some(true)
            || resp.get("interrupted").and_then(Value::as_bool) == Some(true)
            || resp.get("error").is_some_and(json_value_is_truthy_error)
        {
            return true;
        }
        if let Some(code) = resp
            .get("exit_code")
            .or_else(|| resp.get("exitCode"))
            .or_else(|| resp.get("return_code"))
            .and_then(Value::as_i64)
            && code != 0
        {
            return true;
        }
    }
    val.get("is_error").and_then(Value::as_bool) == Some(true)
}

fn json_value_is_truthy_error(v: &Value) -> bool {
    match v {
        Value::Null => false,
        Value::Bool(b) => *b,
        Value::String(s) => !s.trim().is_empty(),
        Value::Number(n) => n.as_i64() != Some(0),
        Value::Array(a) => !a.is_empty(),
        Value::Object(m) => !m.is_empty(),
    }
}

/// Runs `promptseam ingest <harness> [hook_event]`.
///
/// Fail-open contract: always prints `{}` and exits `0` on valid harness selection so a
/// broken hook payload or non-Git directory never blocks the user's coding agent.
pub fn run_ingest(args: &[String]) -> Result<(), String> {
    let Some(harness) = args.first().map(String::as_str) else {
        return Err("usage: promptseam ingest <claude|gemini> [event_name]".to_string());
    };
    if matches!(harness, "-h" | "--help") {
        print!("{}", emit::USAGE);
        return Ok(());
    }
    let event_hint = args.get(1).map(String::as_str);

    let mut raw = String::new();
    let _ = io::stdin().read_to_string(&mut raw);

    let translated = match harness {
        "claude" => claude::translate(event_hint, &raw),
        "gemini" => gemini::translate(event_hint, &raw),
        other => {
            return Err(format!(
                "unknown harness '{other}' (supported: claude, gemini; or use `promptseam emit`)"
            ));
        }
    };

    if let Ok(Some(item)) = translated {
        let _ = persist_translated(item, emit::env_slot());
    }

    println!("{{}}");
    Ok(())
}

/// Resolves repo + shadow Git snapshot and persists a translated event.
pub fn persist_translated(item: TranslatedEvent, slot: Option<u8>) -> Result<(), String> {
    let discovered = git::discover_repo(&item.cwd)
        .ok_or_else(|| format!("not inside a Git repo: {}", item.cwd.display()))?;

    let payload = attach_snapshot(item.payload, &discovered.root, &discovered.git_dir);
    let time = item
        .time
        .filter(|t| protocol::short_clock(t).is_some())
        .unwrap_or_else(protocol::now_rfc3339);

    let event = Event {
        v: PROTOCOL_VERSION,
        time,
        harness: item.harness.to_string(),
        session_id: item.session_id,
        repo: store::normalize_path(&discovered.root),
        slot,
        payload,
    };

    store::persist_event(&discovered.git_dir, &event).map_err(|e| e.to_string())
}

/// Attaches a zero-impact shadow Git snapshot to state-bearing payloads that have `git: None`.
pub fn attach_snapshot(payload: EventPayload, repo: &Path, git_dir: &Path) -> EventPayload {
    let take = || {
        let snap = git::snapshot_working_tree(repo, git_dir);
        (!snap.is_empty()).then_some(snap)
    };
    match payload {
        EventPayload::PromptStart { prompt, git: None } => EventPayload::PromptStart {
            prompt,
            git: take(),
        },
        EventPayload::PromptEnd { git: None } => EventPayload::PromptEnd { git: take() },
        EventPayload::Check {
            cmd,
            passed,
            git: None,
        } => EventPayload::Check {
            cmd,
            passed,
            git: take(),
        },
        other => other,
    }
}

/// Classifies a shell command as a verification check (tests, linters, typechecks, builds).
/// Handles quote-aware chaining (`&&`, `||`, `;`) and leading `KEY=VAL` env prefixes.
pub fn classify_check_command(command: &str) -> Option<String> {
    const PREFIXES: &[&str] = &[
        "cargo test",
        "cargo nextest run",
        "cargo clippy",
        "cargo check",
        "cargo fmt --check",
        "pytest",
        "python -m pytest",
        "python3 -m pytest",
        "python -m unittest",
        "python3 -m unittest",
        "uv run pytest",
        "uv run ruff check",
        "uv run mypy",
        "mypy",
        "pyright",
        "ruff check",
        "flake8",
        "npm test",
        "npm run test",
        "npm run lint",
        "npm run check",
        "npm run typecheck",
        "pnpm test",
        "pnpm run test",
        "pnpm run lint",
        "pnpm run check",
        "pnpm run typecheck",
        "yarn test",
        "bun test",
        "bun run test",
        "vitest",
        "npx vitest",
        "jest",
        "npx jest",
        "playwright test",
        "npx playwright test",
        "tsc",
        "npx tsc",
        "eslint",
        "npx eslint",
        "biome check",
        "npx biome check",
        "go test",
        "go vet",
        "golangci-lint",
        "make test",
        "make check",
        "ctest",
        "dotnet test",
        "rspec",
        "bundle exec rspec",
        "mvn test",
        "gradle test",
        "mix test",
        "zig build test",
    ];

    let mut matched: Option<String> = None;
    for raw_seg in split_shell_segments(command) {
        let seg = strip_env_assignments(raw_seg.trim());
        let lower = seg.to_ascii_lowercase();
        for prefix in PREFIXES {
            if matches_prefix(&lower, prefix) {
                matched = Some(truncate_cmd(seg, 60));
                break;
            }
        }
    }
    matched
}

/// Splits shell command chains on `;`, `&&`, and `||` while ignoring delimiters inside quotes.
fn split_shell_segments(cmd: &str) -> Vec<&str> {
    let mut out = Vec::new();
    let bytes = cmd.as_bytes();
    let mut quote: Option<u8> = None;
    let mut start = 0;
    let mut i = 0;

    while i < bytes.len() {
        let b = bytes[i];
        match quote {
            Some(q) => {
                if b == b'\\' && q == b'"' {
                    i += 1;
                } else if b == q {
                    quote = None;
                }
            }
            None => {
                if b == b'\'' || b == b'"' {
                    quote = Some(b);
                } else if b == b';' || b == b'\n' || b == b'\r' {
                    out.push(&cmd[start..i]);
                    start = i + 1;
                } else if i + 1 < bytes.len()
                    && ((b == b'&' && bytes[i + 1] == b'&') || (b == b'|' && bytes[i + 1] == b'|'))
                {
                    out.push(&cmd[start..i]);
                    i += 1;
                    start = i + 1;
                }
            }
        }
        i += 1;
    }
    if start < cmd.len() {
        out.push(&cmd[start..]);
    }
    out
}

/// Strips leading POSIX env assignments like `RUST_BACKTRACE=1 ` before matching command prefixes.
fn strip_env_assignments(mut seg: &str) -> &str {
    loop {
        let Some((first, rest)) = seg.split_once(char::is_whitespace) else {
            return seg;
        };
        if let Some((key, _)) = first.split_once('=')
            && !key.is_empty()
            && key.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_')
        {
            seg = rest.trim_start();
        } else {
            return seg;
        }
    }
}

fn matches_prefix(lower_seg: &str, prefix: &str) -> bool {
    if !lower_seg.starts_with(prefix) {
        return false;
    }
    match lower_seg.as_bytes().get(prefix.len()) {
        None => true,
        Some(b) => b.is_ascii_whitespace(),
    }
}

fn truncate_cmd(cmd: &str, max_chars: usize) -> String {
    let collapsed: String = cmd.split_whitespace().collect::<Vec<_>>().join(" ");
    if collapsed.chars().count() <= max_chars {
        collapsed
    } else {
        let mut s: String = collapsed
            .chars()
            .take(max_chars.saturating_sub(1))
            .collect();
        s.push('…');
        s
    }
}

/// Prints copy-pasteable hook configuration snippets (never silently mutates user dotfiles).
pub fn run_setup(args: &[String]) -> Result<(), String> {
    let target = args.first().map(String::as_str).unwrap_or("all");
    match target {
        "-h" | "--help" => {
            print!("{}", emit::USAGE);
            Ok(())
        }
        "claude" => {
            print!("{SETUP_NOTE}{CLAUDE_SETUP}");
            Ok(())
        }
        "gemini" => {
            print!("{SETUP_NOTE}{GEMINI_SETUP}");
            Ok(())
        }
        "generic" => {
            print!("{SETUP_NOTE}{GENERIC_SETUP}");
            Ok(())
        }
        "all" => {
            print!("{SETUP_NOTE}{CLAUDE_SETUP}\n{GEMINI_SETUP}\n{GENERIC_SETUP}");
            Ok(())
        }
        other => Err(format!(
            "unknown setup target '{other}' (expected: claude, gemini, generic, or all)"
        )),
    }
}

const SETUP_NOTE: &str =
    "# Ensure `promptseam` is on PATH (or replace `promptseam` below with its full path).\n\n";

const CLAUDE_SETUP: &str = r#"# Claude Code — add to .claude/settings.json (or ~/.claude/settings.json)
{
  "hooks": {
    "SessionStart":      [{ "hooks": [{ "type": "command", "command": "promptseam ingest claude SessionStart" }] }],
    "UserPromptSubmit":  [{ "hooks": [{ "type": "command", "command": "promptseam ingest claude UserPromptSubmit" }] }],
    "PostToolUse":       [{ "matcher": "Bash", "hooks": [{ "type": "command", "command": "promptseam ingest claude PostToolUse" }] }],
    "PostToolUseFailure":[{ "matcher": "Bash", "hooks": [{ "type": "command", "command": "promptseam ingest claude PostToolUseFailure" }] }],
    "Stop":              [{ "hooks": [{ "type": "command", "command": "promptseam ingest claude Stop" }] }],
    "Notification":      [{ "hooks": [{ "type": "command", "command": "promptseam ingest claude Notification" }] }],
    "PermissionRequest": [{ "hooks": [{ "type": "command", "command": "promptseam ingest claude PermissionRequest" }] }]
  }
}
"#;

const GEMINI_SETUP: &str = r#"# Gemini CLI — add to .gemini/settings.json (or ~/.gemini/settings.json)
{
  "hooks": {
    "SessionStart": [{ "hooks": [{ "name": "promptseam", "type": "command", "command": "promptseam ingest gemini SessionStart" }] }],
    "BeforeAgent":  [{ "hooks": [{ "name": "promptseam", "type": "command", "command": "promptseam ingest gemini BeforeAgent" }] }],
    "AfterTool":    [{ "matcher": "run_shell_command|shell|bash", "hooks": [{ "name": "promptseam", "type": "command", "command": "promptseam ingest gemini AfterTool" }] }],
    "AfterAgent":   [{ "hooks": [{ "name": "promptseam", "type": "command", "command": "promptseam ingest gemini AfterAgent" }] }],
    "Notification": [{ "hooks": [{ "name": "promptseam", "type": "command", "command": "promptseam ingest gemini Notification" }] }]
  }
}
"#;

const GENERIC_SETUP: &str = r#"# Any other harness (Cursor, OpenCode, Codex, Aider, shell scripts)
promptseam emit session-start --harness <name> --session <id> [--slot 1..4]
promptseam emit prompt-start  --harness <name> --session <id> --prompt "<text>"
promptseam emit check         --harness <name> --session <id> --cmd "cargo test" --exit 0
promptseam emit prompt-end    --harness <name> --session <id>
promptseam emit attention     --harness <name> --session <id> --state waiting --reason "Approve"
"#;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn classifies_verification_commands_with_env_prefixes_and_quotes() {
        assert_eq!(
            classify_check_command("cargo test --all-targets"),
            Some("cargo test --all-targets".to_string())
        );
        assert_eq!(
            classify_check_command("RUST_BACKTRACE=1 cargo test"),
            Some("cargo test".to_string())
        );
        assert_eq!(
            classify_check_command("cargo fmt --check && cargo clippy -- -D warnings"),
            Some("cargo clippy -- -D warnings".to_string())
        );
        assert_eq!(
            classify_check_command("pytest tests/test_auth.py"),
            Some("pytest tests/test_auth.py".to_string())
        );
        assert_eq!(
            classify_check_command("cd backend\nuv run pytest -q"),
            Some("uv run pytest -q".to_string())
        );
        // Delimiters inside quotes must not trigger false matches.
        assert_eq!(classify_check_command(r#"echo "done; cargo test""#), None);
        assert_eq!(classify_check_command("git status"), None);
        assert_eq!(classify_check_command("pytest_helper run"), None);
    }

    #[test]
    fn blank_hook_event_name_falls_back_to_event_hint() {
        let raw = r#"{"hook_event_name":"  ","session_id":"s1","cwd":"C:/dev/app"}"#;
        let env = parse_hook_envelope(Some("Stop"), raw, "default")
            .unwrap()
            .unwrap();
        assert_eq!(env.hook, "Stop");
    }

    #[test]
    fn truthy_error_check_does_not_flag_false_or_empty_error_fields() {
        let ok = serde_json::json!({ "tool_response": { "error": false, "exit_code": 0 } });
        assert!(!response_indicates_failure(&ok));

        let empty_err = serde_json::json!({ "tool_response": { "error": "" } });
        assert!(!response_indicates_failure(&empty_err));

        let real_err = serde_json::json!({ "tool_response": { "error": "test failed" } });
        assert!(response_indicates_failure(&real_err));
    }
}
