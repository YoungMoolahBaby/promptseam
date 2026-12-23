//! Universal, harness-agnostic `clearhead emit` CLI command.
//!
//! Any coding agent, plugin, shell alias, or script can record Clearhead v1 events
//! without needing a built-in adapter.

use std::{
    io::{self, Read},
    path::PathBuf,
};

use crate::{
    git,
    protocol::{
        self, AttentionState, Event, EventPayload, GitSnapshot, PROTOCOL_VERSION, validate_slot,
    },
    store,
};

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum EmitMode {
    JsonStdin { git_dir: Option<PathBuf> },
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
  clearhead setup [claude|gemini|generic]  Print hook setup snippets
  clearhead ingest <claude|gemini> [event] Ingest native hook JSON from stdin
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

/// Reads optional `CLEARHEAD_SLOT` env var (`1..=4`).
pub fn env_slot() -> Option<u8> {
    std::env::var("CLEARHEAD_SLOT")
        .ok()
        .and_then(|v| v.parse::<u8>().ok())
        .and_then(|n| validate_slot(n).ok())
}

/// Pure argument parser for `clearhead emit ...`.
pub fn parse_emit_args(args: &[String], default_slot: Option<u8>) -> Result<EmitMode, String> {
    let Some(first) = args.first() else {
        return Err("missing event kind (or --json)".to_string());
    };
    if first == "--json" {
        return parse_json_mode(&args[1..]);
    }
    parse_structured_mode(first, &args[1..], default_slot)
}

fn parse_json_mode(rest: &[String]) -> Result<EmitMode, String> {
    let mut git_dir = None;
    let mut i = 0;
    while i < rest.len() {
        match rest[i].as_str() {
            "--git-dir" => {
                git_dir = Some(PathBuf::from(take_value(rest, &mut i, "--git-dir")?));
            }
            other => return Err(format!("unknown flag for --json: {other}")),
        }
        i += 1;
    }
    Ok(EmitMode::JsonStdin { git_dir })
}

#[derive(Default)]
struct RawFlags {
    harness: Option<String>,
    session_id: Option<String>,
    repo: Option<PathBuf>,
    git_dir: Option<PathBuf>,
    time: Option<String>,
    slot: Option<u8>,
    prompt: Option<String>,
    head: Option<String>,
    tree: Option<String>,
    cmd: Option<String>,
    passed: Option<bool>,
    state: Option<AttentionState>,
    reason: Option<String>,
}

fn parse_structured_mode(
    kind: &str,
    rest: &[String],
    default_slot: Option<u8>,
) -> Result<EmitMode, String> {
    let mut f = RawFlags {
        slot: default_slot,
        ..RawFlags::default()
    };

    let mut i = 0;
    while i < rest.len() {
        let flag = rest[i].as_str();
        match flag {
            "--harness" => f.harness = Some(take_value(rest, &mut i, flag)?),
            "--session" => f.session_id = Some(take_value(rest, &mut i, flag)?),
            "--repo" => f.repo = Some(PathBuf::from(take_value(rest, &mut i, flag)?)),
            "--git-dir" => f.git_dir = Some(PathBuf::from(take_value(rest, &mut i, flag)?)),
            "--time" => f.time = Some(take_value(rest, &mut i, flag)?),
            "--slot" => f.slot = Some(parse_slot_arg(&take_value(rest, &mut i, flag)?)?),
            "--prompt" => f.prompt = Some(take_value(rest, &mut i, flag)?),
            "--head" => f.head = Some(take_value(rest, &mut i, flag)?),
            "--tree" => f.tree = Some(take_value(rest, &mut i, flag)?),
            "--cmd" => f.cmd = Some(take_value(rest, &mut i, flag)?),
            "--passed" => f.passed = Some(true),
            "--failed" => f.passed = Some(false),
            "--exit" => f.passed = Some(parse_exit_code(&take_value(rest, &mut i, flag)?)? == 0),
            "--state" => f.state = Some(parse_state_arg(&take_value(rest, &mut i, flag)?)?),
            "--reason" => f.reason = Some(take_value(rest, &mut i, flag)?),
            other => return Err(format!("unknown flag: {other}")),
        }
        i += 1;
    }

    let harness = f
        .harness
        .take()
        .ok_or_else(|| "missing --harness".to_string())?;
    let session_id = f
        .session_id
        .take()
        .ok_or_else(|| "missing --session".to_string())?;
    let repo = f.repo.take();
    let git_dir = f.git_dir.take();
    let time = f.time.take();
    let slot = f.slot;
    let payload = f.into_payload(kind)?;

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

impl RawFlags {
    fn into_payload(self, kind: &str) -> Result<EventPayload, String> {
        let snap = GitSnapshot {
            head: self.head,
            tree: self.tree,
        };
        let git = (!snap.is_empty()).then_some(snap);
        match kind {
            "session-start" => Ok(EventPayload::SessionStart),
            "prompt-start" => Ok(EventPayload::PromptStart {
                prompt: self
                    .prompt
                    .ok_or_else(|| "prompt-start requires --prompt".to_string())?,
                git,
            }),
            "prompt-end" => Ok(EventPayload::PromptEnd { git }),
            "check" => Ok(EventPayload::Check {
                cmd: self.cmd.ok_or_else(|| "check requires --cmd".to_string())?,
                passed: self.passed.ok_or_else(|| {
                    "check requires --passed, --failed, or --exit <code>".to_string()
                })?,
                git,
            }),
            "attention" => Ok(EventPayload::Attention {
                state: self
                    .state
                    .ok_or_else(|| "attention requires --state".to_string())?,
                reason: self.reason,
            }),
            other => Err(format!("unknown emit kind: {other}")),
        }
    }
}

fn take_value(args: &[String], idx: &mut usize, name: &str) -> Result<String, String> {
    *idx += 1;
    args.get(*idx)
        .cloned()
        .ok_or_else(|| format!("missing value for {name}"))
}

fn parse_slot_arg(raw: &str) -> Result<u8, String> {
    let n: u8 = raw
        .parse()
        .map_err(|_| format!("invalid --slot '{raw}' (expected 1..=4)"))?;
    validate_slot(n).map_err(|e| e.to_string())
}

fn parse_exit_code(raw: &str) -> Result<i32, String> {
    raw.parse()
        .map_err(|_| format!("invalid --exit code '{raw}'"))
}

fn parse_state_arg(raw: &str) -> Result<AttentionState, String> {
    AttentionState::parse(raw)
        .ok_or_else(|| format!("invalid --state '{raw}' (working|waiting|idle)"))
}

/// Runs `clearhead emit ...` against the local Git dir and global registry.
pub fn run_emit(args: &[String]) -> Result<(), String> {
    let mode = parse_emit_args(args, env_slot())?;
    let (mut event, explicit_git_dir) = match mode {
        EmitMode::JsonStdin { git_dir } => {
            let mut buf = String::new();
            io::stdin()
                .read_to_string(&mut buf)
                .map_err(|e| format!("failed reading stdin: {e}"))?;
            let line = buf
                .lines()
                .find(|l| !l.trim().is_empty())
                .ok_or_else(|| "stdin contained no JSON event".to_string())?;
            let event = protocol::parse_event_line(line).map_err(|e| e.to_string())?;
            (event, git_dir)
        }
        EmitMode::Structured(req) => {
            let req = *req;
            let base = match req.repo {
                Some(p) => p,
                None => std::env::current_dir().map_err(|e| e.to_string())?,
            };
            let discovered = git::discover_repo(&base);
            let repo_root = discovered.as_ref().map(|d| d.root.clone()).unwrap_or(base);
            let git_dir_hint = req
                .git_dir
                .clone()
                .or_else(|| discovered.map(|d| d.git_dir));
            let payload = attach_auto_snapshot(req.payload, &repo_root, git_dir_hint.as_deref());
            let event = Event {
                v: PROTOCOL_VERSION,
                time: req.time.unwrap_or_else(protocol::now_rfc3339),
                harness: req.harness,
                session_id: req.session_id,
                repo: store::normalize_path(&repo_root),
                slot: req.slot,
                payload,
            };
            (event, git_dir_hint)
        }
    };

    event.repo = store::normalize_path_str(&event.repo);
    let repo_path = PathBuf::from(&event.repo);
    let git_dir = match explicit_git_dir {
        Some(dir) => dir,
        None => git::resolve_git_dir(&repo_path).ok_or_else(|| {
            format!(
                "could not locate Git directory for '{}' (pass --git-dir explicitly)",
                event.repo
            )
        })?,
    };

    store::persist_event(&git_dir, &event).map_err(|e| format!("failed storing event: {e}"))
}

/// Fills in an automatic shadow Git snapshot on state-bearing events when caller omitted `--head`/`--tree`.
fn attach_auto_snapshot(
    payload: EventPayload,
    repo_root: &std::path::Path,
    git_dir: Option<&std::path::Path>,
) -> EventPayload {
    let Some(gd) = git_dir else {
        return payload;
    };
    let take_snap = || {
        let snap = git::snapshot_working_tree(repo_root, gd);
        (!snap.is_empty()).then_some(snap)
    };
    match payload {
        EventPayload::PromptStart { prompt, git: None } => EventPayload::PromptStart {
            prompt,
            git: take_snap(),
        },
        EventPayload::PromptEnd { git: None } => EventPayload::PromptEnd { git: take_snap() },
        EventPayload::Check {
            cmd,
            passed,
            git: None,
        } => EventPayload::Check {
            cmd,
            passed,
            git: take_snap(),
        },
        other => other,
    }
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
        let EmitMode::Structured(req) = parse_emit_args(&args, Some(4)).unwrap() else {
            panic!("expected structured emit");
        };
        assert_eq!(req.harness, "claude");
        assert_eq!(req.session_id, "s1");
        assert_eq!(req.slot, Some(2)); // explicit --slot overrides default_slot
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
        let EmitMode::Structured(check) = parse_emit_args(&check_args, Some(3)).unwrap() else {
            panic!("expected structured emit");
        };
        assert_eq!(check.slot, Some(3)); // inherits default_slot when --slot omitted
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
        let EmitMode::Structured(att) = parse_emit_args(&ok, None).unwrap() else {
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
        assert!(parse_emit_args(&bad_slot, None).is_err());

        let missing_prompt = vec_s(&["prompt-start", "--harness", "claude", "--session", "s1"]);
        assert!(parse_emit_args(&missing_prompt, None).is_err());
    }

    #[test]
    fn parses_json_stdin_mode_and_rejects_unknown_flags() {
        assert_eq!(
            parse_emit_args(&vec_s(&["--json"]), None).unwrap(),
            EmitMode::JsonStdin { git_dir: None }
        );
        assert_eq!(
            parse_emit_args(&vec_s(&["--json", "--git-dir", "C:/tmp/.git"]), None).unwrap(),
            EmitMode::JsonStdin {
                git_dir: Some(PathBuf::from("C:/tmp/.git"))
            }
        );
        assert!(parse_emit_args(&vec_s(&["--json", "--bogus"]), None).is_err());
    }
}
