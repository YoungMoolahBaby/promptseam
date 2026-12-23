//! Gemini CLI hook payload translator (pure JSON -> Clearhead Protocol v1).

use std::path::PathBuf;

use serde_json::Value;

use crate::{
    adapters::{TranslatedEvent, classify_check_command},
    protocol::{AttentionState, EventPayload},
};

/// Translates one Gemini CLI hook stdin JSON object into a `TranslatedEvent`.
/// Returns `Ok(None)` for hook events that clearhead intentionally ignores.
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
        .unwrap_or("gemini-default")
        .to_string();
    let cwd = val
        .get("cwd")
        .and_then(Value::as_str)
        .filter(|s| !s.trim().is_empty())
        .map(PathBuf::from)
        .or_else(|| std::env::current_dir().ok())
        .ok_or_else(|| "missing cwd".to_string())?;
    let time = val
        .get("timestamp")
        .and_then(Value::as_str)
        .map(ToString::to_string);

    let payload = match hook {
        "SessionStart" => EventPayload::SessionStart,
        "BeforeAgent" => {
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
        "AfterAgent" => EventPayload::PromptEnd { git: None },
        "Notification" => {
            let reason = val
                .get("message")
                .or_else(|| val.get("details"))
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(ToString::to_string);
            EventPayload::Attention {
                state: AttentionState::Waiting,
                reason,
            }
        }
        "AfterTool" => {
            let Some(check) = extract_shell_check(&val) else {
                return Ok(None);
            };
            check
        }
        _ => return Ok(None),
    };

    Ok(Some(TranslatedEvent {
        harness: "gemini",
        session_id,
        cwd,
        time,
        payload,
    }))
}

fn extract_shell_check(val: &Value) -> Option<EventPayload> {
    let tool_name = val.get("tool_name").and_then(Value::as_str)?;
    let is_shell = matches!(
        tool_name.to_ascii_lowercase().as_str(),
        "run_shell_command" | "shell" | "bash" | "execute_command"
    );
    if !is_shell {
        return None;
    }

    let command = val
        .get("tool_input")
        .and_then(|v| v.get("command").or_else(|| v.get("cmd")))
        .and_then(Value::as_str)?;
    let cmd = classify_check_command(command)?;
    let passed = !response_indicates_failure(val);

    Some(EventPayload::Check {
        cmd,
        passed,
        git: None,
    })
}

fn response_indicates_failure(val: &Value) -> bool {
    if let Some(resp) = val.get("tool_response") {
        if resp.get("is_error").and_then(Value::as_bool) == Some(true)
            || resp.get("error").is_some_and(|e| !e.is_null())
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
    fn translates_gemini_before_after_agent_and_after_tool() {
        let before = r#"{
            "hook_event_name": "BeforeAgent",
            "session_id": "gem-1",
            "cwd": "C:/dev/clearhead",
            "timestamp": "2026-12-22T22:40:00-08:00",
            "prompt": "Verify seam diff"
        }"#;
        let ev = translate(None, before).unwrap().unwrap();
        assert_eq!(ev.harness, "gemini");
        assert_eq!(ev.session_id, "gem-1");
        assert_eq!(ev.time.as_deref(), Some("2026-12-22T22:40:00-08:00"));
        assert_eq!(
            ev.payload,
            EventPayload::PromptStart {
                prompt: "Verify seam diff".to_string(),
                git: None,
            }
        );

        let tool_fail = r#"{
            "hook_event_name": "AfterTool",
            "session_id": "gem-1",
            "cwd": "C:/dev/clearhead",
            "tool_name": "run_shell_command",
            "tool_input": { "command": "pytest -q" },
            "tool_response": { "exitCode": 1 }
        }"#;
        let ev = translate(None, tool_fail).unwrap().unwrap();
        assert_eq!(
            ev.payload,
            EventPayload::Check {
                cmd: "pytest -q".to_string(),
                passed: false,
                git: None,
            }
        );

        let after = r#"{
            "hook_event_name": "AfterAgent",
            "session_id": "gem-1",
            "cwd": "C:/dev/clearhead"
        }"#;
        let ev = translate(None, after).unwrap().unwrap();
        assert_eq!(ev.payload, EventPayload::PromptEnd { git: None });

        // Non-shell tools ignored cleanly.
        let read_tool = r#"{
            "hook_event_name": "AfterTool",
            "session_id": "gem-1",
            "cwd": "C:/dev/clearhead",
            "tool_name": "read_file",
            "tool_input": { "path": "Cargo.toml" }
        }"#;
        assert_eq!(translate(None, read_tool).unwrap(), None);
    }
}
