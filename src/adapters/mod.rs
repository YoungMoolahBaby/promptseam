//! Thin, pluggable harness adapters translating native agent hook JSON into Protocol v1.
//!
//! Adding a new coding harness requires only one small parser module returning `TranslatedEvent`.

pub mod antigravity;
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
    let cwd = resolve_cwd(&raw)?;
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

/// Reads `cwd` from a hook payload, falling back to the process's own working directory.
pub(crate) fn resolve_cwd(raw: &Value) -> Result<PathBuf, String> {
    raw.get("cwd")
        .and_then(Value::as_str)
        .filter(|s| !s.trim().is_empty())
        .map(PathBuf::from)
        .or_else(|| std::env::current_dir().ok())
        .ok_or_else(|| "missing cwd".to_string())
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
        return Err(
            "usage: promptseam ingest <claude|gemini|antigravity> [event_name]".to_string(),
        );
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
        "antigravity" => antigravity::translate(event_hint, &raw),
        other => {
            return Err(format!(
                "unknown harness '{other}' (supported: claude, gemini, antigravity; or use `promptseam emit`)"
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

/// Builds the `check` payload for a finished shell command, or `None` if there is none to report.
///
/// Harnesses report one exit code for the whole command line. A failure is recorded as before,
/// but a pass is only recorded when exit 0 proves the check itself succeeded.
pub(crate) fn check_payload(command: &str, failed: bool) -> Option<EventPayload> {
    let cmd = if failed {
        classify_check_command(command)
    } else {
        classify_proven_check(command)
    }?;
    Some(EventPayload::Check {
        cmd,
        passed: !failed,
        git: None,
    })
}

/// Classifies a shell command as a verification check (tests, linters, typechecks, builds).
/// Handles quote-aware chaining (`&&`, `||`, `;`) and leading `KEY=VAL` env prefixes.
pub fn classify_check_command(command: &str) -> Option<String> {
    split_shell_chain(command)
        .segments
        .iter()
        .rev()
        .find_map(|seg| match_check(seg.text))
}

/// Like [`classify_check_command`], but only returns a check that must have succeeded if the
/// whole command line exited 0.
///
/// `cargo test | tail`, `cargo test; echo done`, `cargo test || true` and `cargo test &` all exit 0
/// when the tests fail, and in `make test || cargo test` the second check may never have run.
/// `set -o pipefail` and `set -e` are not interpreted, so those commands count as unproven too, and
/// so does any command with syntax that [`split_shell_chain`] does not follow.
///
/// This is for commands written to be run, not for ones written to fool it: a function named `make`,
/// or a sourced file that calls `exit 0`, still does.
fn classify_proven_check(command: &str) -> Option<String> {
    let chain = split_shell_chain(command);
    if chain.opaque {
        return None;
    }
    let segments = chain.segments;
    for (i, seg) in segments.iter().enumerate().rev() {
        let is_last = i + 1 == segments.len();
        if seg.next == Connector::Background || (!is_last && seg.next != Connector::And) {
            return None;
        }
        let may_be_skipped = (i > 0 && segments[i - 1].next == Connector::Or)
            || segments[..i].iter().any(|s| may_end_with_zero(s.text));
        if !seg.piped
            && !may_be_skipped
            && let Some(cmd) = match_check(seg.text)
            && !checks_nothing(&cmd, seg.text)
        {
            return Some(cmd);
        }
    }
    None
}

/// Whether a segment might end the whole command line with exit 0, so that nothing after it runs:
/// the word `exit`, `return` or `exec` is anywhere in it. A plain `exit 1` cannot, so
/// `cd app || exit 1; cargo test` still proves the check.
fn may_end_with_zero(segment: &str) -> bool {
    let code = segment.trim().strip_prefix("exit ").map(str::parse::<u8>);
    !matches!(code, Some(Ok(1..)))
        && segment
            .split(|c: char| !c.is_alphanumeric() && c != '_' && c != '-')
            .any(|word| matches!(word, "exit" | "return" | "exec"))
}

/// Whether a flag makes a check command print something and exit 0 without checking anything, as in
/// `cargo test --no-run`, `tsc --version` or `make test -n`.
fn checks_nothing(cmd: &str, segment: &str) -> bool {
    let lower = cmd.to_ascii_lowercase();
    let tool = lower.trim_start_matches("npx ");
    segment.split_whitespace().any(|flag| match flag {
        "--help"
        | "-h"
        | "--version"
        | "-V"
        | "--no-run"
        | "--collect-only"
        | "--co"
        | "--list"
        | "--dry-run"
        | "--just-print"
        | "--if-present"
        | "-DskipTests"
        | "-DskipTests=true"
        | "-Dmaven.test.skip=true" => true,
        "-n" | "-q" | "-t" => tool.starts_with("make "),
        "-v" => ["make ", "tsc ", "eslint "]
            .iter()
            .any(|t| tool.starts_with(t)),
        "-N" => tool.starts_with("ctest "),
        _ => false,
    })
}

/// Matches one shell segment against the known verification commands.
fn match_check(segment: &str) -> Option<String> {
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

    let seg = strip_env_assignments(segment.trim());
    let lower = seg.to_ascii_lowercase();
    PREFIXES
        .iter()
        .any(|prefix| matches_prefix(&lower, prefix))
        .then(|| truncate_cmd(&seg.replace("\\\n", " "), 60))
}

/// What joins a shell segment to the one after it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Connector {
    /// `&&`
    And,
    /// `||`
    Or,
    /// `&`, which puts everything since the last `;` in the background.
    Background,
    /// `;`, a newline, or the end of the command.
    Seq,
}

/// One non-blank part of a shell command chain.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Segment<'a> {
    text: &'a str,
    next: Connector,
    /// Contains an unquoted `|`, so its exit code may not be its first command's.
    piped: bool,
}

#[derive(Debug)]
struct Chain<'a> {
    segments: Vec<Segment<'a>>,
    /// Has syntax this splitter does not follow, so the segments may not be what the shell runs:
    /// parentheses, command substitution, a heredoc, `$'...'`, an unclosed quote or `[[`, `function`,
    /// a carriage return, or a pipe that goes on after a newline.
    opaque: bool,
}

/// Splits a shell command chain on `;`, newlines, `&&`, `||` and `&`, dropping comments and
/// ignoring delimiters that are quoted or backslash-escaped.
fn split_shell_chain(cmd: &str) -> Chain<'_> {
    let mut segments = Vec::new();
    // A blank part is dropped, so `a &&` + newline + `b` keeps its `&&`.
    let mut push = |text, next, piped| {
        let seg = Segment { text, next, piped };
        if !seg.text.trim().is_empty() {
            segments.push(seg);
        }
    };
    let bytes = cmd.as_bytes();
    let mut quote: Option<u8> = None;
    let mut opaque = false;
    let mut piped = false;
    let mut start = 0;
    let mut i = 0;

    while i < bytes.len() {
        let b = bytes[i];
        let prev = i.checked_sub(1).map(|p| bytes[p]);
        let next = bytes.get(i + 1).copied();
        if b == b'\\' && quote != Some(b'\'') {
            i += 2;
            // `\ #` is no comment, but backslash-newline-`#` may be one.
            opaque |= quote.is_none() && bytes.get(i) == Some(&b'#');
            continue;
        }
        if quote != Some(b'\'') && (b == b'`' || (b == b'$' && next == Some(b'('))) {
            opaque = true;
        }
        if let Some(q) = quote {
            if b == q {
                quote = None;
            }
            i += 1;
            continue;
        }

        let connector = match b {
            b'\'' | b'"' => {
                opaque |= b == b'\'' && prev == Some(b'$');
                quote = Some(b);
                None
            }
            b'(' | b')' => {
                opaque = true;
                Some(Connector::Seq)
            }
            b'<' if next == Some(b'<') => {
                opaque = true;
                None
            }
            b'#' if prev.is_none_or(|p| p.is_ascii_whitespace() || b";&|".contains(&p)) => {
                push(&cmd[start..i], Connector::Seq, piped);
                piped = false;
                while i < bytes.len() && bytes[i] != b'\n' {
                    i += 1;
                }
                start = i;
                continue;
            }
            b'\r' => {
                opaque |= next != Some(b'\n');
                None
            }
            b';' | b'\n' => Some(Connector::Seq),
            b'&' if next == Some(b'&') => Some(Connector::And),
            b'|' if next == Some(b'|') => Some(Connector::Or),
            // `>|file` is a redirection. `|&` is a pipe, and its `&` is skipped below.
            b'|' if prev != Some(b'>') => {
                piped = true;
                None
            }
            // `2>&1`, `<&3` and `&>file` are redirections.
            b'&' if next != Some(b'>') && !matches!(prev, Some(b'>' | b'<' | b'|')) => {
                Some(Connector::Background)
            }
            _ => None,
        };
        if let Some(connector) = connector {
            push(&cmd[start..i], connector, piped);
            piped = false;
            if matches!(connector, Connector::And | Connector::Or) {
                i += 1;
            }
            start = i + 1;
        }
        i += 1;
    }
    push(cmd.get(start..).unwrap_or(""), Connector::Seq, piped);
    let unfollowed = |seg: &Segment| {
        let text = seg.text.trim();
        text.ends_with(['|', '&'])
            || text.starts_with("function ")
            || text.contains("[[") != text.contains("]]")
    };
    Chain {
        opaque: opaque || quote.is_some() || segments.iter().any(unfollowed),
        segments,
    }
}

/// Strips leading POSIX env assignments like `RUST_BACKTRACE=1 ` before matching command prefixes.
fn strip_env_assignments(mut seg: &str) -> &str {
    loop {
        let (first, rest) = seg.split_at(first_word_len(seg));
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

/// Length of the first shell word, so that `A="b c" make` is split after the closing quote.
fn first_word_len(seg: &str) -> usize {
    let mut quote = None;
    let mut chars = seg.char_indices();
    while let Some((i, c)) = chars.next() {
        match c {
            '\\' if quote != Some('\'') => {
                chars.next();
            }
            _ if quote == Some(c) => quote = None,
            '\'' | '"' if quote.is_none() => quote = Some(c),
            _ if quote.is_none() && c.is_whitespace() => return i,
            _ => {}
        }
    }
    seg.len()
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
        "antigravity" => {
            print!("{SETUP_NOTE}{ANTIGRAVITY_SETUP}");
            Ok(())
        }
        "generic" => {
            print!("{SETUP_NOTE}{GENERIC_SETUP}");
            Ok(())
        }
        "all" => {
            print!(
                "{SETUP_NOTE}{CLAUDE_SETUP}\n{GEMINI_SETUP}\n{ANTIGRAVITY_SETUP}\n{GENERIC_SETUP}"
            );
            Ok(())
        }
        other => Err(format!(
            "unknown setup target '{other}' (expected: claude, gemini, antigravity, generic, or all)"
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

const ANTIGRAVITY_SETUP: &str = r#"# Antigravity CLI (agy) — add to ~/.gemini/config/hooks.json (or .agents/hooks.json)
{
  "promptseam": {
    "SessionStart":  [{ "type": "command", "command": "promptseam ingest antigravity SessionStart" }],
    "PreInvocation": [{ "type": "command", "command": "promptseam ingest antigravity PreInvocation" }],
    "PostToolUse":   [{ "matcher": "run_command", "hooks": [{ "type": "command", "command": "promptseam ingest antigravity PostToolUse" }] }],
    "Stop":          [{ "type": "command", "command": "promptseam ingest antigravity Stop" }]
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
    fn a_pass_is_recorded_only_when_exit_zero_proves_it() {
        let label = |command: &str, failed: bool| match check_payload(command, failed) {
            Some(EventPayload::Check { cmd, passed, .. }) => {
                assert_eq!(passed, !failed);
                Some(cmd)
            }
            _ => None,
        };

        for (command, expected) in [
            ("make test", "make test"),
            ("make test\n", "make test"),
            ("make test;", "make test"),
            ("cd app && make test", "make test"),
            ("cd app; make test", "make test"),
            ("make test && echo done", "make test"),
            ("make test &&\n  echo done", "make test"),
            ("make test > out.log 2>&1", "make test > out.log 2>&1"),
            ("make test &> out.log", "make test &> out.log"),
            ("make test <&0", "make test <&0"),
            ("make test >|out.log", "make test >|out.log"),
            ("make test\r\n", "make test"),
            ("make test -C a#b", "make test -C a#b"),
            ("RUSTFLAGS=\"-D warnings\" make test", "make test"),
            ("[[ -f Makefile ]] && make test", "make test"),
            ("pytest -n 4 -v", "pytest -n 4 -v"),
            ("pytest -k 'a|b;c'", "pytest -k 'a|b;c'"),
            ("pytest \\\n  -q", "pytest -q"),
            ("make test # all | tests", "make test"),
            ("make test\n# done", "make test"),
            ("sleep 1 & make test", "make test"),
            ("cd app || exit 1; make test", "make test"),
            // The piped check is unproven, but the one before it had to pass to get there.
            ("cargo clippy && cargo test | tail", "cargo clippy"),
            ("true || false && make test", "make test"),
        ] {
            assert_eq!(
                label(command, false).as_deref(),
                Some(expected),
                "{command}"
            );
        }

        for command in [
            "make test | tail -3",
            "make test 2>&1 | tail -3",
            "make test |& tail",
            "make test; echo done",
            "make test\necho done",
            "make test || true",
            "make test && echo ok || echo bad",
            "make test &",
            "make test & wait",
            "make lint || make test",
            "make lint || make test && echo done",
            "set -o pipefail; make test | tail",
            "make test |>/dev/null cat",
            "make test && cargo run &",
            "[ -f Makefile ] || exit 0; make test",
            "if [ ! -f Makefile ]; then exit; fi; make test",
            "exec true && make test",
            "! exit 0; make test",
            "echo a|exit && make test",
            "return && make test",
            "make test -n",
            "MAKE test -n",
            "make test --help",
            "cargo test --no-run",
            "mvn test -DskipTests=true",
            "mvn test -Dmaven.test.skip=true",
            "npx tsc --version",
            "NPX tsc -v",
            "tsc -v",
            // Syntax that is not followed. These run nothing, or not in the order it seems.
            "echo $(cd app && make test -q)",
            "export OUT=$(cargo build && make test --quiet)",
            "echo \"$(echo \" && make test -q \")\"",
            "echo `cd app && make test -q`",
            "[ -d app ] || (mkdir app && make test -q)",
            "cat <<EOF\nx\nEOF\nmake test",
            "echo $'a\\' && make test -q #'",
            "make test && echo 'unclosed",
            "! true |\nmake test",
            "! true | # c\nmake test",
            "true\rmake test\n make test",
            "make test \\ # || true",
            "[[ -n x && tsc ]]",
            "function f { true; }; make test",
        ] {
            assert_eq!(label(command, false), None, "{command}");
            // A failure of the same command is still reported.
            assert!(label(command, true).is_some(), "{command}");
        }
        assert_eq!(
            label("(cd app && make test)", true).as_deref(),
            Some("make test")
        );
        for command in [
            "cd app # && make test",
            "git status # then: x && make test",
            "X='a cargo test b' true",
            "X=a\\ make\\ test true",
        ] {
            assert_eq!(label(command, false), None, "{command}");
            assert_eq!(label(command, true), None, "{command}");
        }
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
