//! Gemini CLI hook payload translator (pure JSON -> Promptseam Protocol v1).

use serde_json::Value;

use crate::{
    adapters::{TranslatedEvent, check_payload, parse_hook_envelope, response_indicates_failure},
    protocol::{AttentionState, EventPayload},
};

/// Translates one Gemini CLI hook stdin JSON object into a `TranslatedEvent`.
/// Returns `Ok(None)` for hook events that promptseam intentionally ignores.
pub fn translate(
    event_hint: Option<&str>,
    raw_json: &str,
) -> Result<Option<TranslatedEvent>, String> {
    let Some(env) = parse_hook_envelope(event_hint, raw_json, "gemini-default")? else {
        return Ok(None);
    };

    let payload = match env.hook.as_str() {
        "SessionStart" => EventPayload::SessionStart,
        "BeforeAgent" => {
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
        "AfterAgent" => EventPayload::PromptEnd { git: None },
        "Notification" => {
            let reason = env
                .raw
                .get("message")
                .or_else(|| env.raw.get("details"))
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
            let Some(check) = extract_shell_check(&env.raw) else {
                return Ok(None);
            };
            check
        }
        _ => return Ok(None),
    };

    Ok(Some(TranslatedEvent {
        harness: "gemini",
        session_id: env.session_id,
        cwd: env.cwd,
        time: env.time,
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
    let failed = response_indicates_failure(val);
    // The hook fires when a background command is launched, so there is no result yet.
    if !failed && val.pointer("/tool_input/is_background") == Some(&Value::Bool(true)) {
        return None;
    }
    check_payload(command, failed)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn translates_gemini_before_after_agent_and_after_tool() {
        let before = r#"{
            "hook_event_name": "BeforeAgent",
            "session_id": "gem-1",
            "cwd": "C:/dev/promptseam",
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
            "cwd": "C:/dev/promptseam",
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

        for unproven in [
            r#"{ "command": "pytest -q | tail" }"#,
            r#"{ "command": "pytest -q", "is_background": true }"#,
        ] {
            let raw = format!(
                r#"{{ "session_id": "gem-1", "cwd": "C:/dev/promptseam", "hook_event_name": "AfterTool",
                     "tool_name": "run_shell_command", "tool_input": {unproven} }}"#
            );
            assert_eq!(translate(None, &raw).unwrap(), None, "{unproven}");
        }

        let after = r#"{
            "hook_event_name": "AfterAgent",
            "session_id": "gem-1",
            "cwd": "C:/dev/promptseam"
        }"#;
        let ev = translate(None, after).unwrap().unwrap();
        assert_eq!(ev.payload, EventPayload::PromptEnd { git: None });

        let read_tool = r#"{
            "hook_event_name": "AfterTool",
            "session_id": "gem-1",
            "cwd": "C:/dev/promptseam",
            "tool_name": "read_file",
            "tool_input": { "path": "Cargo.toml" }
        }"#;
        assert_eq!(translate(None, read_tool).unwrap(), None);
    }
}
