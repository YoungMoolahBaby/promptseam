//! Thin, pluggable harness adapters translating native agent hook JSON into Protocol v1.
//!
//! Adding a new coding harness requires only one small parser module returning `TranslatedEvent`.

pub mod claude;
pub mod gemini;

use std::{
    io::{self, Read},
    path::{Path, PathBuf},
};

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

/// Runs `clearhead ingest <harness> [hook_event]`.
///
/// Fail-open contract: always returns `Ok(())` after printing `{}` to stdout so a broken
/// hook payload or non-Git directory never blocks the user's coding agent.
pub fn run_ingest(args: &[String]) -> Result<(), String> {
    let Some(harness) = args.first().map(String::as_str) else {
        return Err("usage: clearhead ingest <claude|gemini> [event_name]".to_string());
    };
    let event_hint = args.get(1).map(String::as_str);

    let mut raw = String::new();
    let _ = io::stdin().read_to_string(&mut raw);

    let translated = match harness {
        "claude" => claude::translate(event_hint, &raw),
        "gemini" => gemini::translate(event_hint, &raw),
        other => {
            return Err(format!(
                "unknown harness '{other}' (supported: claude, gemini; or use `clearhead emit`)"
            ));
        }
    };

    if let Ok(Some(item)) = translated {
        let _ = persist_translated(item, emit::env_slot());
    }

    // Always output empty JSON object and exit 0 so hooks never block the agent.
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

fn attach_snapshot(payload: EventPayload, repo: &Path, git_dir: &Path) -> EventPayload {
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
/// Returns a concise normalized label if matched, or `None` for ordinary shell commands.
pub fn classify_check_command(command: &str) -> Option<String> {
    const PREFIXES: &[&str] = &[
        "cargo test",
        "cargo clippy",
        "cargo check",
        "cargo fmt --check",
        "pytest",
        "python -m pytest",
        "python3 -m pytest",
        "python -m unittest",
        "python3 -m unittest",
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
        "yarn test",
        "bun test",
        "vitest",
        "npx vitest",
        "jest",
        "npx jest",
        "tsc",
        "npx tsc",
        "eslint",
        "npx eslint",
        "biome check",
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
    ];

    // Inspect each chained segment (split on &&, ||, ;) and pick the last check command.
    let mut matched: Option<String> = None;
    for raw_seg in split_shell_segments(command) {
        let seg = raw_seg.trim();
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

fn split_shell_segments(cmd: &str) -> Vec<&str> {
    let mut out = Vec::new();
    let bytes = cmd.as_bytes();
    let mut start = 0;
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b';' {
            out.push(&cmd[start..i]);
            start = i + 1;
        } else if i + 1 < bytes.len()
            && ((bytes[i] == b'&' && bytes[i + 1] == b'&')
                || (bytes[i] == b'|' && bytes[i + 1] == b'|'))
        {
            out.push(&cmd[start..i]);
            i += 1;
            start = i + 1;
        }
        i += 1;
    }
    if start < cmd.len() {
        out.push(&cmd[start..]);
    }
    out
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
        "claude" => {
            print!("{}", CLAUDE_SETUP);
            Ok(())
        }
        "gemini" => {
            print!("{}", GEMINI_SETUP);
            Ok(())
        }
        "generic" => {
            print!("{}", GENERIC_SETUP);
            Ok(())
        }
        "all" => {
            print!("{CLAUDE_SETUP}\n{GEMINI_SETUP}\n{GENERIC_SETUP}");
            Ok(())
        }
        other => Err(format!(
            "unknown setup target '{other}' (expected: claude, gemini, generic, or all)"
        )),
    }
}

const CLAUDE_SETUP: &str = r#"# Claude Code — add to .claude/settings.json (or ~/.claude/settings.json)
{
  "hooks": {
    "SessionStart":      [{ "hooks": [{ "type": "command", "command": "clearhead ingest claude SessionStart" }] }],
    "UserPromptSubmit":  [{ "hooks": [{ "type": "command", "command": "clearhead ingest claude UserPromptSubmit" }] }],
    "PostToolUse":       [{ "matcher": "Bash", "hooks": [{ "type": "command", "command": "clearhead ingest claude PostToolUse" }] }],
    "PostToolUseFailure":[{ "matcher": "Bash", "hooks": [{ "type": "command", "command": "clearhead ingest claude PostToolUseFailure" }] }],
    "Stop":              [{ "hooks": [{ "type": "command", "command": "clearhead ingest claude Stop" }] }],
    "Notification":      [{ "hooks": [{ "type": "command", "command": "clearhead ingest claude Notification" }] }],
    "PermissionRequest": [{ "hooks": [{ "type": "command", "command": "clearhead ingest claude PermissionRequest" }] }]
  }
}
"#;

const GEMINI_SETUP: &str = r#"# Gemini CLI — add to .gemini/settings.json (or ~/.gemini/settings.json)
{
  "hooks": {
    "SessionStart": [{ "hooks": [{ "name": "clearhead", "type": "command", "command": "clearhead ingest gemini SessionStart" }] }],
    "BeforeAgent":  [{ "hooks": [{ "name": "clearhead", "type": "command", "command": "clearhead ingest gemini BeforeAgent" }] }],
    "AfterTool":    [{ "matcher": "run_shell_command|shell|bash", "hooks": [{ "name": "clearhead", "type": "command", "command": "clearhead ingest gemini AfterTool" }] }],
    "AfterAgent":   [{ "hooks": [{ "name": "clearhead", "type": "command", "command": "clearhead ingest gemini AfterAgent" }] }],
    "Notification": [{ "hooks": [{ "name": "clearhead", "type": "command", "command": "clearhead ingest gemini Notification" }] }]
  }
}
"#;

const GENERIC_SETUP: &str = r#"# Any other harness (Cursor, OpenCode, Codex, Aider, shell scripts)
clearhead emit session-start --harness <name> --session <id> [--slot 1..4]
clearhead emit prompt-start  --harness <name> --session <id> --prompt "<text>"
clearhead emit check         --harness <name> --session <id> --cmd "cargo test" --exit 0
clearhead emit prompt-end    --harness <name> --session <id>
clearhead emit attention     --harness <name> --session <id> --state waiting --reason "Approve"
"#;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn classifies_verification_commands_without_false_positives() {
        assert_eq!(
            classify_check_command("cargo test --all-targets"),
            Some("cargo test --all-targets".to_string())
        );
        assert_eq!(
            classify_check_command("cargo fmt --check && cargo clippy -- -D warnings"),
            Some("cargo clippy -- -D warnings".to_string())
        );
        assert_eq!(
            classify_check_command("pytest tests/test_auth.py"),
            Some("pytest tests/test_auth.py".to_string())
        );
        assert_eq!(classify_check_command("git status"), None);
        assert_eq!(classify_check_command("ls -la"), None);
        // Word-boundary check: "pytest_helper" must not match "pytest".
        assert_eq!(classify_check_command("pytest_helper run"), None);
    }
}
