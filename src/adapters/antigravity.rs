//! Antigravity CLI (`agy`) hook payload translator (pure JSON -> Promptseam Protocol v1).

use std::path::PathBuf;

use serde_json::Value;

use crate::{
    adapters::{TranslatedEvent, check_payload, resolve_cwd},
    protocol::EventPayload,
};

/// Translates one Antigravity CLI hook stdin JSON object into a `TranslatedEvent`.
/// Returns `Ok(None)` for hook events that promptseam intentionally ignores.
pub fn translate(
    event_hint: Option<&str>,
    raw_json: &str,
) -> Result<Option<TranslatedEvent>, String> {
    let trimmed = raw_json.trim();
    if trimmed.is_empty() {
        return Ok(None);
    }
    let raw: Value = serde_json::from_str(trimmed).map_err(|e| format!("invalid json: {e}"))?;
    let text = |key: &str| {
        raw.get(key)
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
    };

    let session_id = text("conversationId").unwrap_or("antigravity-default");
    // A subagent has its own conversation. Skip it, so it is not shown as another session.
    if text("rootConversationId").is_some_and(|root| root != session_id) {
        return Ok(None);
    }

    let hook = text("hookEventName")
        .or(event_hint)
        .ok_or_else(|| "missing hookEventName".to_string())?;
    let payload = match hook {
        "SessionStart" => EventPayload::SessionStart,
        // Fires before every model call. Only the first one in a turn is a new prompt.
        "PreInvocation" => {
            let first = raw.get("invocationNum").and_then(Value::as_u64) == Some(0);
            let Some(prompt) = text("lastUserInput").filter(|_| first) else {
                return Ok(None);
            };
            EventPayload::PromptStart {
                prompt: prompt.to_string(),
                git: None,
            }
        }
        "PostToolUse" => {
            let Some(check) = extract_command_check(&raw) else {
                return Ok(None);
            };
            check
        }
        "Stop" => EventPayload::PromptEnd { git: None },
        _ => return Ok(None),
    };

    Ok(Some(TranslatedEvent {
        harness: "antigravity",
        session_id: session_id.to_string(),
        cwd: resolve_antigravity_cwd(&raw)?,
        time: None,
        payload,
    }))
}

/// Resolves the repo directory from `cwd`, falling back to `workspacePaths[0]` before the hook
/// process's own working directory (which `agy` sets to the folder containing `hooks.json`).
fn resolve_antigravity_cwd(raw: &Value) -> Result<PathBuf, String> {
    let non_empty = |v: Option<&Value>| {
        v.and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(PathBuf::from)
    };
    if let Some(cwd) =
        non_empty(raw.get("cwd")).or_else(|| non_empty(raw.pointer("/workspacePaths/0")))
    {
        return Ok(cwd);
    }
    resolve_cwd(raw)
}

fn extract_command_check(raw: &Value) -> Option<EventPayload> {
    let call = raw.get("toolCall")?;
    if call.get("name").and_then(Value::as_str) != Some("run_command") {
        return None;
    }
    let command = call.pointer("/args/CommandLine").and_then(Value::as_str)?;
    let failed = parse_exit_code(raw.get("result").and_then(Value::as_str)?)? != 0;
    let error = raw.get("error").and_then(Value::as_str).unwrap_or("");
    if !failed && !error.trim().is_empty() {
        return None;
    }
    check_payload(command, failed)
}

/// Reads N from the `Command exited with code N.` line of a `run_command` result.
///
/// The payload's `error` field is empty even when the command exits non-zero, so this line is the
/// only sign of failure. Only Antigravity's truncation preamble and `Duration:` lines may come
/// before it: anything further down can be the command's own output.
fn parse_exit_code(result: &str) -> Option<i64> {
    let mut lines = result
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty())
        .peekable();
    if lines
        .peek()
        .is_some_and(|line| line.starts_with("The tool's output was truncated "))
    {
        lines.next();
        if lines
            .peek()
            .is_some_and(|line| line.starts_with("Here is a preview "))
        {
            lines.next();
        }
    }
    lines
        .find(|line| !line.starts_with("Duration:"))?
        .strip_prefix("Command exited with code ")?
        .strip_suffix('.')?
        .parse()
        .ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Payload shapes recorded from `agy` 1.6.1, with ids, paths and unused fields cut down.
    fn hook(event: &str, extra: &str) -> Option<EventPayload> {
        let raw = format!(
            r#"{{ "hookEventName": "{event}", "conversationId": "ag-1", "rootConversationId": "ag-1",
                 "cwd": "C:/dev/promptseam", "lastUserInput": "Run the tests"{extra} }}"#
        );
        let ev = translate(None, &raw).unwrap()?;
        assert_eq!(ev.harness, "antigravity");
        assert_eq!(ev.session_id, "ag-1");
        assert_eq!(ev.cwd, std::path::PathBuf::from("C:/dev/promptseam"));
        Some(ev.payload)
    }

    fn run_command(command: &str, result: &str) -> Option<EventPayload> {
        let call = serde_json::json!({ "name": "run_command", "args": { "CommandLine": command } });
        let result = serde_json::json!(result);
        hook(
            "PostToolUse",
            &format!(r#", "error": "", "toolCall": {call}, "result": {result}"#),
        )
    }

    fn check(cmd: &str, passed: bool) -> Option<EventPayload> {
        Some(EventPayload::Check {
            cmd: cmd.to_string(),
            passed,
            git: None,
        })
    }

    #[test]
    fn translates_session_prompt_and_stop() {
        assert_eq!(hook("SessionStart", ""), Some(EventPayload::SessionStart));
        assert_eq!(
            hook("PreInvocation", r#", "invocationNum": 0"#),
            Some(EventPayload::PromptStart {
                prompt: "Run the tests".to_string(),
                git: None,
            })
        );
        assert_eq!(hook("PreInvocation", r#", "invocationNum": 1"#), None);
        assert_eq!(
            hook("Stop", ""),
            Some(EventPayload::PromptEnd { git: None })
        );
        assert_eq!(hook("PostInvocation", ""), None);
    }

    #[test]
    fn reads_the_exit_code_from_the_result_text() {
        let passed = "Command exited with code 0.\n\nCommand output:\ntest result: ok.\r\n";
        assert_eq!(run_command("make test", passed), check("make test", true));

        // `error` is empty here too.
        let failed = "Duration: 10s\nCommand exited with code 2.\n\nCommand output:\nboom\n";
        assert_eq!(run_command("make test", failed), check("make test", false));
        assert_eq!(run_command("make test | tail", passed), None);

        let truncated_pass = "The tool's output was truncated due to being too long. You can find the full output in a file at file:///tmp/out.txt.\n\nHere is a preview with the middle of the output truncated:\nCommand exited with code 0.\n\nCommand output:\nok\n";
        assert_eq!(
            run_command("make test", truncated_pass),
            check("make test", true)
        );
        let truncated_fail = "The tool's output was truncated due to being too long.\n\nHere is a preview with the middle of the output truncated:\nDuration: 4s\nCommand exited with code 1.\n\nCommand output:\nfail\n";
        assert_eq!(
            run_command("make test", truncated_fail),
            check("make test", false)
        );

        // Without the line there is no result, whatever the command itself printed.
        for unknown in [
            "Command output:\nCommand exited with code 0.\n",
            "still running\nCommand exited with code 0.\n",
        ] {
            assert_eq!(run_command("make test", unknown), None);
        }
        let errored = r#", "error": "timed out", "result": "Command exited with code 0.\n",
            "toolCall": { "name": "run_command", "args": { "CommandLine": "make test" } }"#;
        assert_eq!(hook("PostToolUse", errored), None);
        assert_eq!(run_command("git status", passed), None);
    }

    #[test]
    fn skips_subagents_and_other_tools() {
        let sub = r#"{ "hookEventName": "Stop", "conversationId": "ag-2",
                       "rootConversationId": "ag-1", "cwd": "C:/dev/promptseam" }"#;
        assert_eq!(translate(None, sub).unwrap(), None);
        let view = r#", "toolCall": { "name": "view_file", "args": {} }, "result": "x""#;
        assert_eq!(hook("PostToolUse", view), None);
    }

    #[test]
    fn falls_back_to_workspace_paths_when_cwd_is_missing_or_blank() {
        for cwd_field in ["", r#""cwd": "  ","#] {
            let raw = format!(
                r#"{{ "hookEventName": "SessionStart", "conversationId": "ag-1",
                     {cwd_field} "workspacePaths": ["C:/dev/workspace-a", "C:/dev/workspace-b"] }}"#
            );
            let ev = translate(None, &raw).unwrap().unwrap();
            assert_eq!(ev.cwd, PathBuf::from("C:/dev/workspace-a"));
        }
    }
}
