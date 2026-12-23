//! Open Clearhead Event Protocol (v1).
//!
//! Harness-agnostic JSONL events shared by all adapters and the calm TUI.

use serde::{Deserialize, Serialize};
use time::{OffsetDateTime, format_description::well_known::Rfc3339};

pub const PROTOCOL_VERSION: u32 = 1;

/// Working-tree and HEAD fingerprint captured without touching the real Git index.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct GitSnapshot {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub head: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tree: Option<String>,
}

impl GitSnapshot {
    pub fn is_empty(&self) -> bool {
        self.head.is_none() && self.tree.is_none()
    }
}

/// Whether the agent is running, waiting on the human, or idle.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AttentionState {
    Working,
    Waiting,
    Idle,
}

impl AttentionState {
    pub fn parse(s: &str) -> Option<Self> {
        match s {
            "working" => Some(Self::Working),
            "waiting" => Some(Self::Waiting),
            "idle" => Some(Self::Idle),
            _ => None,
        }
    }
}

/// The 5 open v1 event payloads.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum EventPayload {
    SessionStart,
    PromptStart {
        prompt: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        git: Option<GitSnapshot>,
    },
    PromptEnd {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        git: Option<GitSnapshot>,
    },
    Check {
        cmd: String,
        passed: bool,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        git: Option<GitSnapshot>,
    },
    Attention {
        state: AttentionState,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        reason: Option<String>,
    },
}

/// One JSONL record in `<git-dir>/clearhead/events.jsonl`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Event {
    pub v: u32,
    pub time: String,
    pub harness: String,
    pub session_id: String,
    pub repo: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub slot: Option<u8>,
    #[serde(flatten)]
    pub payload: EventPayload,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ParseError {
    InvalidJson(String),
    UnsupportedVersion(u32),
    MissingField(&'static str),
    InvalidSlot(u8),
}

impl std::fmt::Display for ParseError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::InvalidJson(msg) => write!(f, "invalid json: {msg}"),
            Self::UnsupportedVersion(v) => write!(f, "unsupported protocol version: {v}"),
            Self::MissingField(field) => write!(f, "missing required field: {field}"),
            Self::InvalidSlot(slot) => write!(f, "invalid slot {slot} (expected 1..=4)"),
        }
    }
}

impl std::error::Error for ParseError {}

/// Validates a quadrant slot pin (`1..=4`).
pub fn validate_slot(slot: u8) -> Result<u8, ParseError> {
    if (1..=4).contains(&slot) {
        Ok(slot)
    } else {
        Err(ParseError::InvalidSlot(slot))
    }
}

/// Parses and validates a single JSONL event line.
/// Unknown JSON fields are ignored for forward compatibility.
pub fn parse_event_line(line: &str) -> Result<Event, ParseError> {
    let event: Event =
        serde_json::from_str(line).map_err(|e| ParseError::InvalidJson(e.to_string()))?;
    validate_event(&event)?;
    Ok(event)
}

/// Validates envelope invariants on an `Event`.
pub fn validate_event(event: &Event) -> Result<(), ParseError> {
    if event.v != PROTOCOL_VERSION {
        return Err(ParseError::UnsupportedVersion(event.v));
    }
    if event.time.trim().is_empty() {
        return Err(ParseError::MissingField("time"));
    }
    if event.harness.trim().is_empty() {
        return Err(ParseError::MissingField("harness"));
    }
    if event.session_id.trim().is_empty() {
        return Err(ParseError::MissingField("session_id"));
    }
    if event.repo.trim().is_empty() {
        return Err(ParseError::MissingField("repo"));
    }
    if let Some(slot) = event.slot {
        validate_slot(slot)?;
    }
    Ok(())
}

/// Serializes an event to a single JSON line (no trailing newline).
pub fn to_json_line(event: &Event) -> Result<String, serde_json::Error> {
    serde_json::to_string(event)
}

/// Current local wall-clock timestamp formatted as RFC 3339 (whole seconds).
/// Falls back to UTC if local offset lookup is unavailable.
pub fn now_rfc3339() -> String {
    let now = OffsetDateTime::now_local().unwrap_or_else(|_| OffsetDateTime::now_utc());
    let truncated = now.replace_nanosecond(0).unwrap_or(now);
    truncated
        .format(&Rfc3339)
        .unwrap_or_else(|_| "1970-01-01T00:00:00Z".to_string())
}

/// Extracts a calm, static `HH:MM` wall-clock string from an RFC 3339 timestamp.
pub fn short_clock(rfc3339: &str) -> Option<String> {
    let dt = OffsetDateTime::parse(rfc3339, &Rfc3339).ok()?;
    Some(format!("{:02}:{:02}", dt.hour(), dt.minute()))
}

/// Extracts `YYYY-MM-DD` from an RFC 3339 timestamp (preserving its recorded offset).
pub fn short_date(rfc3339: &str) -> Option<String> {
    let dt = OffsetDateTime::parse(rfc3339, &Rfc3339).ok()?;
    Some(format!(
        "{:04}-{:02}-{:02}",
        dt.year(),
        u8::from(dt.month()),
        dt.day()
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_event(payload: EventPayload) -> Event {
        Event {
            v: PROTOCOL_VERSION,
            time: "2026-12-22T22:10:05-08:00".to_string(),
            harness: "claude".to_string(),
            session_id: "s1".to_string(),
            repo: "C:/dev/clearhead".to_string(),
            slot: Some(1),
            payload,
        }
    }

    #[test]
    fn round_trips_all_five_event_kinds() {
        let snap = Some(GitSnapshot {
            head: Some("0f142ae".to_string()),
            tree: Some("4b825dc".to_string()),
        });
        let events = [
            sample_event(EventPayload::SessionStart),
            sample_event(EventPayload::PromptStart {
                prompt: "Add protocol parser".to_string(),
                git: snap.clone(),
            }),
            sample_event(EventPayload::PromptEnd { git: snap.clone() }),
            sample_event(EventPayload::Check {
                cmd: "cargo test".to_string(),
                passed: true,
                git: snap,
            }),
            sample_event(EventPayload::Attention {
                state: AttentionState::Waiting,
                reason: Some("Approve bash".to_string()),
            }),
        ];

        for event in events {
            let line = to_json_line(&event).unwrap();
            assert!(!line.contains('\n'));
            let parsed = parse_event_line(&line).unwrap();
            assert_eq!(parsed, event);
        }
    }

    #[test]
    fn ignores_unknown_fields_for_forward_compatibility() {
        let line = r#"{"v":1,"time":"2026-12-22T22:10:05-08:00","kind":"session_start","harness":"gemini","session_id":"s2","repo":"C:/dev/app","future_field":123}"#;
        let parsed = parse_event_line(line).unwrap();
        assert_eq!(parsed.harness, "gemini");
        assert_eq!(parsed.payload, EventPayload::SessionStart);
    }

    #[test]
    fn rejects_wrong_version_empty_fields_and_bad_slots() {
        let bad_v = r#"{"v":2,"time":"2026-12-22T22:10:05-08:00","kind":"session_start","harness":"claude","session_id":"s1","repo":"C:/dev/app"}"#;
        assert_eq!(
            parse_event_line(bad_v),
            Err(ParseError::UnsupportedVersion(2))
        );

        let bad_slot = r#"{"v":1,"time":"2026-12-22T22:10:05-08:00","kind":"session_start","harness":"claude","session_id":"s1","repo":"C:/dev/app","slot":5}"#;
        assert_eq!(parse_event_line(bad_slot), Err(ParseError::InvalidSlot(5)));

        let missing_harness = r#"{"v":1,"time":"2026-12-22T22:10:05-08:00","kind":"session_start","harness":"  ","session_id":"s1","repo":"C:/dev/app"}"#;
        assert_eq!(
            parse_event_line(missing_harness),
            Err(ParseError::MissingField("harness"))
        );
    }

    #[test]
    fn formats_static_wall_clock_and_date() {
        let ts = "2026-12-22T09:05:44-08:00";
        assert_eq!(short_clock(ts).as_deref(), Some("09:05"));
        assert_eq!(short_date(ts).as_deref(), Some("2026-12-22"));
        assert_eq!(short_clock("not-a-date"), None);
    }

    #[test]
    fn now_rfc3339_is_valid_and_parseable() {
        let ts = now_rfc3339();
        assert!(short_clock(&ts).is_some());
        assert!(short_date(&ts).is_some());
    }
}
