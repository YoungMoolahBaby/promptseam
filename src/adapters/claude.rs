//! Claude Code hook payload translator (pure JSON -> Promptseam Protocol v1).

use serde_json::Value;

use crate::{
    adapters::{
        TranslatedEvent, classify_check_command, parse_hook_envelope, response_indicates_failure,
    },
    protocol::{AttentionState, EventPayload},
};

/// Translates one Claude Code hook stdin JSON object into a `TranslatedEvent`.
/// Returns `Ok(None)` for hook events that promptseam intentionally ignores (e.g. Read/Edit).
pub fn translate(
    event_hint: Option<&str>,
    raw_json: &str,
) -> Result<Option<TranslatedEvent>, String> {
    let Some(env) = parse_hook_envelope(event_hint, raw_json, "claude-default")? else {
        return Ok(None);
    };

    let payload = match env.hook.as_str() {
        "SessionStart" => EventPayload::SessionStart,
        "UserPromptSubmit" => {
            let Some(prompt) = env
                .raw
                .get("prompt")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
            else {
                return Ok(None);
            };
            EventPayload::PromptStart {
                prompt: prompt.to_string(),
                git: None,
            }
        }
        "Stop" => EventPayload::PromptEnd { git: None },
        "Notification" => {
            let reason = env
                .raw
                .get("message")
                .or_else(|| env.raw.get("title"))
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(ToString::to_string);
            EventPayload::Attention {
                state: AttentionState::Waiting,
                reason,
            }
        }
        "PermissionRequest" => {
            let reason = env
                .raw
                .get("tool_name")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(|t| format!("Approve {t}"))
                .or_else(|| {
                    env.raw
                        .get("message")
                        .and_then(Value::as_str)
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        .map(ToString::to_string)
                })
                .or_else(|| Some("Permission requested".to_string()));
            EventPayload::Attention {
                state: AttentionState::Waiting,
                reason,
            }
        }
        "PostToolUse" | "PostToolUseFailure" => {
            let Some(check) = extract_bash_check(&env.raw, env.hook == "PostToolUseFailure") else {
                return Ok(None);
            };
            check
        }
        _ => return Ok(None),
    };

    Ok(Some(TranslatedEvent {
        harness: "claude",
        session_id: env.session_id,
        cwd: env.cwd,
        time: env.time,
        payload,
    }))
}

fn extract_bash_check(val: &Value, is_failure_hook: bool) -> Option<EventPayload> {
    let tool_name = val.get("tool_name").and_then(Value::as_str)?;
    if !tool_name.eq_ignore_ascii_case("bash") {
        return None;
    }
    let command = val
        .get("tool_input")
        .and_then(|v| v.get("command"))
        .and_then(Value::as_str)?;
    let cmd = classify_check_command(command)?;
    let passed = !is_failure_hook && !response_indicates_failure(val);

    Some(EventPayload::Check {
        cmd,
        passed,
        git: None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn translates_claude_prompt_stop_check_and_permission_payloads() {
        let prompt_json = r#"{
            "session_id": "cc-1",
            "cwd": "C:/dev/promptseam",
            "hook_event_name": "UserPromptSubmit",
            "prompt": "Add adapter tests"
        }"#;
        let ev = translate(None, prompt_json).unwrap().unwrap();
        assert_eq!(ev.harness, "claude");
        assert_eq!(ev.session_id, "cc-1");
        assert_eq!(
            ev.payload,
            EventPayload::PromptStart {
                prompt: "Add adapter tests".to_string(),
                git: None,
            }
        );

        let check_ok = r#"{
            "session_id": "cc-1",
            "cwd": "C:/dev/promptseam",
            "hook_event_name": "PostToolUse",
            "tool_name": "Bash",
            "tool_input": { "command": "cargo test --offline" },
            "tool_response": { "exit_code": 0 }
        }"#;
        let ev = translate(None, check_ok).unwrap().unwrap();
        assert_eq!(
            ev.payload,
            EventPayload::Check {
                cmd: "cargo test --offline".to_string(),
                passed: true,
                git: None,
            }
        );

        let check_fail = r#"{
            "session_id": "cc-1",
            "cwd": "C:/dev/promptseam",
            "hook_event_name": "PostToolUseFailure",
            "tool_name": "Bash",
            "tool_input": { "command": "cargo clippy -- -D warnings" }
        }"#;
        let ev = translate(None, check_fail).unwrap().unwrap();
        assert_eq!(
            ev.payload,
            EventPayload::Check {
                cmd: "cargo clippy -- -D warnings".to_string(),
                passed: false,
                git: None,
            }
        );

        let perm = r#"{
            "session_id": "cc-1",
            "cwd": "C:/dev/promptseam",
            "hook_event_name": "PermissionRequest",
            "tool_name": "Bash"
        }"#;
        let ev = translate(None, perm).unwrap().unwrap();
        assert_eq!(
            ev.payload,
            EventPayload::Attention {
                state: AttentionState::Waiting,
                reason: Some("Approve Bash".to_string()),
            }
        );

        let edit = r#"{
            "session_id": "cc-1",
            "cwd": "C:/dev/promptseam",
            "hook_event_name": "PostToolUse",
            "tool_name": "Edit",
            "tool_input": { "file_path": "src/main.rs" }
        }"#;
        assert_eq!(translate(None, edit).unwrap(), None);
    }
}
