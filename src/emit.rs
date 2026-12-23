//! Universal, harness-agnostic `clearhead emit` CLI command.
//!
//! Any coding agent, plugin, shell alias, or script can record Clearhead v1 events
//! without needing a built-in adapter.

use std::{
    io::{self, Read},
    path::{Path, PathBuf},
    process::Command,
};

use crate::{
    protocol::{
        self, AttentionState, Event, EventPayload, GitSnapshot, PROTOCOL_VERSION, validate_slot,
    },
    store::{self, SessionEntry},
};

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum EmitMode {
    JsonStdin,
    Structured(Box<StructuredEmit>),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StructuredEmit {
    pub harness: String,
    pub session_id: String,
    pub repo: Option<PathBuf>,
    pub git_dir: Option<PathBuf>,
    pub time: Option<String>,
    pub slot: Option<u8>,
    pub payload: EventPayload,
}

pub const USAGE: &str = "\
clearhead — calm, honest companion for coding agents

Usage:
  clearhead                                Launch the TUI
  clearhead emit --json [--git-dir <dir>]  Read one v1 JSON event from stdin
  clearhead emit <kind> [options]          Emit one structured v1 event

Kinds:
  session-start   --harness <h> --session <id> [--slot 1..4]
  prompt-start    --harness <h> --session <id> --prompt <text> [--head <sha>] [--tree <sha>]
  prompt-end      --harness <h> --session <id> [--head <sha>] [--tree <sha>]
  check           --harness <h> --session <id> --cmd <cmd> (--passed | --failed | --exit <code>)
  attention       --harness <h> --session <id> --state <working|waiting|idle> [--reason <text>]

Common options:
  --repo <path>     Working-tree root (default: git toplevel or cwd)
  --git-dir <path>  Git metadata dir (default: git rev-parse --git-dir)
  --time <rfc3339>  Override timestamp (default: current local time)
  --slot <1..4>     Pin session to quadrant 1..4 (also reads CLEARHEAD_SLOT)
";

/// Parses arguments after `clearhead emit`.
pub fn parse_emit_args(args: &[String]) -> Result<EmitMode, String> {
    let Some(first) = args.first() else {
        return Err("missing event kind (or --json)".to_string());
    };
    if first == "--json" {
        return Ok(EmitMode::JsonStdin);
    }

    let kind = first.as_str();
    let mut harness: Option<String> = None;
    let mut session_id: Option<String> = None;
    let mut repo: Option<PathBuf> = None;
    let mut git_dir: Option<PathBuf> = None;
    let mut time: Option<String> = None;
    let mut slot: Option<u8> = std::env::var("CLEARHEAD_SLOT")
        .ok()
        .and_then(|v| v.parse::<u8>().ok())
        .and_then(|n| validate_slot(n).ok());

    let mut prompt: Option<String> = None;
    let mut head: Option<String> = None;
    let mut tree: Option<String> = None;
    let mut cmd: Option<String> = None;
    let mut passed: Option<bool> = None;
    let mut state: Option<AttentionState> = None;
    let mut reason: Option<String> = None;

    let mut i = 1;
    while i < args.len() {
        let flag = args[i].as_str();
        let next = |idx: &mut usize, name: &str| -> Result<String, String> {
            *idx += 1;
            args.get(*idx)
                .cloned()
                .ok_or_else(|| format!("missing value for {name}"))
        };
        match flag {
            "--harness" => harness = Some(next(&mut i, "--harness")?),
            "--session" => session_id = Some(next(&mut i, "--session")?),
            "--repo" => repo = Some(PathBuf::from(next(&mut i, "--repo")?)),
            "--git-dir" => git_dir = Some(PathBuf::from(next(&mut i, "--git-dir")?)),
            "--time" => time = Some(next(&mut i, "--time")?),
            "--slot" => {
                let raw = next(&mut i, "--slot")?;
                let n: u8 = raw
                    .parse()
                    .map_err(|_| format!("invalid --slot '{raw}' (expected 1..=4)"))?;
                slot = Some(validate_slot(n).map_err(|e| e.to_string())?);
            }
            "--prompt" => prompt = Some(next(&mut i, "--prompt")?),
            "--head" => head = Some(next(&mut i, "--head")?),
            "--tree" => tree = Some(next(&mut i, "--tree")?),
            "--cmd" => cmd = Some(next(&mut i, "--cmd")?),
            "--passed" => passed = Some(true),
            "--failed" => passed = Some(false),
            "--exit" => {
                let raw = next(&mut i, "--exit")?;
                let code: i32 = raw
                    .parse()
                    .map_err(|_| format!("invalid --exit code '{raw}'"))?;
                passed = Some(code == 0);
            }
            "--state" => {
                let raw = next(&mut i, "--state")?;
                state =
                    Some(AttentionState::parse(&raw).ok_or_else(|| {
                        format!("invalid --state '{raw}' (working|waiting|idle)")
                    })?);
            }
            "--reason" => reason = Some(next(&mut i, "--reason")?),
            other => return Err(format!("unknown flag: {other}")),
        }
        i += 1;
    }

    let harness = harness.ok_or_else(|| "missing --harness".to_string())?;
    let session_id = session_id.ok_or_else(|| "missing --session".to_string())?;
    let git = {
        let snap = GitSnapshot { head, tree };
        (!snap.is_empty()).then_some(snap)
    };

    let payload = match kind {
        "session-start" => EventPayload::SessionStart,
        "prompt-start" => EventPayload::PromptStart {
            prompt: prompt.ok_or_else(|| "prompt-start requires --prompt".to_string())?,
            git,
        },
        "prompt-end" => EventPayload::PromptEnd { git },
        "check" => EventPayload::Check {
            cmd: cmd.ok_or_else(|| "check requires --cmd".to_string())?,
            passed: passed
                .ok_or_else(|| "check requires --passed, --failed, or --exit <code>".to_string())?,
            git,
        },
        "attention" => EventPayload::Attention {
            state: state.ok_or_else(|| "attention requires --state".to_string())?,
            reason,
        },
        other => return Err(format!("unknown emit kind: {other}")),
    };

    Ok(EmitMode::Structured(Box::new(StructuredEmit {
        harness,
        session_id,
        repo,
        git_dir,
        time,
        slot,
        payload,
    })))
}

/// Runs `clearhead emit ...` against the local Git dir and global registry.
pub fn run_emit(args: &[String]) -> Result<(), String> {
    let mode = parse_emit_args(args)?;
    let (event, explicit_git_dir) = match mode {
        EmitMode::JsonStdin => {
            let mut buf = String::new();
            io::stdin()
                .read_to_string(&mut buf)
                .map_err(|e| format!("failed reading stdin: {e}"))?;
            let line = buf
                .lines()
                .find(|l| !l.trim().is_empty())
                .ok_or_else(|| "stdin contained no JSON event".to_string())?;
            let event = protocol::parse_event_line(line).map_err(|e| e.to_string())?;
            let git_dir = extract_optional_git_dir(args)?;
            (event, git_dir)
        }
        EmitMode::Structured(req) => {
            let req = *req;
            let base = match req.repo {
                Some(p) => p,
                None => std::env::current_dir().map_err(|e| e.to_string())?,
            };
            let repo_root = resolve_repo_root(&base).unwrap_or(base);
            let event = Event {
                v: PROTOCOL_VERSION,
                time: req.time.unwrap_or_else(protocol::now_rfc3339),
                harness: req.harness,
                session_id: req.session_id,
                repo: normalize_path(&repo_root),
                slot: req.slot,
                payload: req.payload,
            };
            (event, req.git_dir)
        }
    };

    let repo_path = PathBuf::from(&event.repo);
    let git_dir = match explicit_git_dir {
        Some(dir) => dir,
        None => resolve_git_dir(&repo_path).ok_or_else(|| {
            format!(
                "could not locate Git directory for '{}' (pass --git-dir explicitly)",
                event.repo
            )
        })?,
    };

    let log_path = store::events_path(&git_dir);
    store::append_event(&log_path, &event).map_err(|e| format!("failed writing event: {e}"))?;

    if let Some(reg_path) = store::registry_path() {
        let entry = SessionEntry {
            session_id: event.session_id.clone(),
            harness: event.harness.clone(),
            repo: event.repo.clone(),
            git_dir: normalize_path(&git_dir),
            last_seen: event.time.clone(),
            slot: event.slot,
        };
        store::record_session(&reg_path, entry)
            .map_err(|e| format!("failed updating session registry: {e}"))?;
    }

    Ok(())
}

fn extract_optional_git_dir(args: &[String]) -> Result<Option<PathBuf>, String> {
    let mut i = 0;
    while i < args.len() {
        if args[i] == "--git-dir" {
            let val = args
                .get(i + 1)
                .ok_or_else(|| "missing value for --git-dir".to_string())?;
            return Ok(Some(PathBuf::from(val)));
        }
        i += 1;
    }
    Ok(None)
}

fn resolve_repo_root(dir: &Path) -> Option<PathBuf> {
    git_rev_parse(dir, "--show-toplevel").map(PathBuf::from)
}

fn resolve_git_dir(dir: &Path) -> Option<PathBuf> {
    let raw = git_rev_parse(dir, "--git-dir")?;
    let p = PathBuf::from(raw);
    if p.is_absolute() {
        Some(p)
    } else {
        Some(dir.join(p))
    }
}

fn git_rev_parse(dir: &Path, flag: &str) -> Option<String> {
    let out = Command::new("git")
        .arg("-C")
        .arg(dir)
        .args(["rev-parse", flag])
        .output()
        .ok()?;
    if !out.status.success() {
        return None;
    }
    let text = String::from_utf8(out.stdout).ok()?;
    let trimmed = text.trim();
    (!trimmed.is_empty()).then(|| trimmed.to_string())
}

fn normalize_path(path: &Path) -> String {
    path.to_string_lossy().replace('\\', "/")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn vec_s(items: &[&str]) -> Vec<String> {
        items.iter().map(|s| (*s).to_string()).collect()
    }

    #[test]
    fn parses_prompt_start_and_check_commands() {
        let args = vec_s(&[
            "prompt-start",
            "--harness",
            "claude",
            "--session",
            "s1",
            "--prompt",
            "Add tests",
            "--head",
            "0f142ae",
            "--tree",
            "4b825dc",
            "--slot",
            "2",
        ]);
        let EmitMode::Structured(req) = parse_emit_args(&args).unwrap() else {
            panic!("expected structured emit");
        };
        assert_eq!(req.harness, "claude");
        assert_eq!(req.session_id, "s1");
        assert_eq!(req.slot, Some(2));
        assert_eq!(
            req.payload,
            EventPayload::PromptStart {
                prompt: "Add tests".to_string(),
                git: Some(GitSnapshot {
                    head: Some("0f142ae".to_string()),
                    tree: Some("4b825dc".to_string()),
                }),
            }
        );

        let check_args = vec_s(&[
            "check",
            "--harness",
            "gemini",
            "--session",
            "s2",
            "--cmd",
            "cargo test",
            "--exit",
            "1",
        ]);
        let EmitMode::Structured(check) = parse_emit_args(&check_args).unwrap() else {
            panic!("expected structured emit");
        };
        assert_eq!(
            check.payload,
            EventPayload::Check {
                cmd: "cargo test".to_string(),
                passed: false,
                git: None,
            }
        );
    }

    #[test]
    fn parses_attention_and_rejects_invalid_inputs() {
        let ok = vec_s(&[
            "attention",
            "--harness",
            "cursor",
            "--session",
            "s3",
            "--state",
            "waiting",
            "--reason",
            "Approve edit",
        ]);
        let EmitMode::Structured(att) = parse_emit_args(&ok).unwrap() else {
            panic!("expected structured emit");
        };
        assert_eq!(
            att.payload,
            EventPayload::Attention {
                state: AttentionState::Waiting,
                reason: Some("Approve edit".to_string()),
            }
        );

        let bad_slot = vec_s(&[
            "session-start",
            "--harness",
            "claude",
            "--session",
            "s1",
            "--slot",
            "0",
        ]);
        assert!(parse_emit_args(&bad_slot).is_err());

        let missing_prompt = vec_s(&["prompt-start", "--harness", "claude", "--session", "s1"]);
        assert!(parse_emit_args(&missing_prompt).is_err());
    }

    #[test]
    fn parses_json_stdin_mode() {
        let mode = parse_emit_args(&vec_s(&["--json"])).unwrap();
        assert_eq!(mode, EmitMode::JsonStdin);
    }
}
