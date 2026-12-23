//! Claude Code hook payload translator (pure JSON -> Clearhead Protocol v1).

use std::path::PathBuf;

use serde_json::Value;

use crate::{
    adapters::{TranslatedEvent, classify_check_command},
    protocol::{AttentionState, EventPayload},
};

/// Translates one Claude Code hook stdin JSON object into a `TranslatedEvent`.
/// Returns `Ok(None)` for hook events that clearhead intentionally ignores (e.g. Read/Edit).
pub fn translate(
    event_hint: Option<&str>,
    raw_json: &str,
) -> Result<Option<TranslatedEvent>, String> {
    let trimmed = raw_json.trim();
    if trimmed.is_empty() {
        return Ok(None);
    }
    let val: Value = serde_json::from_str(trimmed).map_err(|e| format!("invalid json: {e}"))?;

    let hook = val
        .get("hook_event_name")
        .and_then(Value::as_str)
        .or(event_hint)
        .ok_or_else(|| "missing hook_event_name".to_string())?;
    let session_id = val
        .get("session_id")
        .and_then(Value::as_str)
        .filter(|s| !s.trim().is_empty())
        .unwrap_or("claude-default")
        .to_string();
    let cwd = val
        .get("cwd")
        .and_then(Value::as_str)
        .filter(|s| !s.trim().is_empty())
        .map(PathBuf::from)
        .or_else(|| std::env::current_dir().ok())
        .ok_or_else(|| "missing cwd".to_string())?;

    let payload = match hook {
        "SessionStart" => EventPayload::SessionStart,
        "UserPromptSubmit" => {
            let prompt = val
                .get("prompt")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty());
            let Some(prompt) = prompt else {
                return Ok(None);
            };
            EventPayload::PromptStart {
                prompt: prompt.to_string(),
                git: None,
            }
        }
        "Stop" => EventPayload::PromptEnd { git: None },
        "Notification" => {
            let reason = val
                .get("message")
                .or_else(|| val.get("title"))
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
            let tool = val.get("tool_name").and_then(Value::as_str);
            let reason = match tool {
                Some(t) if !t.trim().is_empty() => Some(format!("Approve {t}")),
                _ => val
                    .get("message")
                    .and_then(Value::as_str)
                    .map(ToString::to_string)
                    .or_else(|| Some("Permission requested".to_string())),
            };
            EventPayload::Attention {
                state: AttentionState::Waiting,
                reason,
            }
        }
        "PostToolUse" | "PostToolUseFailure" => {
            let Some(check) = extract_bash_check(&val, hook == "PostToolUseFailure") else {
                return Ok(None);
            };
            check
        }
        _ => return Ok(None),
    };

    Ok(Some(TranslatedEvent {
        harness: "claude",
        session_id,
        cwd,
        time: None,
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

    let passed = if is_failure_hook {
        false
    } else {
        !response_indicates_failure(val)
    };

    Some(EventPayload::Check {
        cmd,
        passed,
        git: None,
    })
}

fn response_indicates_failure(val: &Value) -> bool {
    if let Some(resp) = val.get("tool_response") {
        if resp.get("is_error").and_then(Value::as_bool) == Some(true)
            || resp.get("interrupted").and_then(Value::as_bool) == Some(true)
        {
            return true;
        }
        if let Some(code) = resp
            .get("exit_code")
            .or_else(|| resp.get("exitCode"))
            .and_then(Value::as_i64)
            && code != 0
        {
            return true;
        }
    }
    if val.get("is_error").and_then(Value::as_bool) == Some(true) {
        return true;
    }
    false
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn translates_claude_prompt_stop_check_and_permission_payloads() {
        let prompt_json = r#"{
            "session_id": "cc-1",
            "cwd": "C:/dev/clearhead",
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
            "cwd": "C:/dev/clearhead",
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
            "cwd": "C:/dev/clearhead",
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
            "cwd": "C:/dev/clearhead",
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

        // Non-check tool call is quietly ignored.
        let edit = r#"{
            "session_id": "cc-1",
            "cwd": "C:/dev/clearhead",
            "hook_event_name": "PostToolUse",
            "tool_name": "Edit",
            "tool_input": { "file_path": "src/main.rs" }
        }"#;
        assert_eq!(translate(None, edit).unwrap(), None);
    }
}
