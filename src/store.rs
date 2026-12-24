//! Append-only per-worktree event log and global multi-session registry.

use std::{
    fs::{self, OpenOptions},
    io::{self, BufRead, BufReader, Write},
    path::{Path, PathBuf},
    sync::atomic::{AtomicU64, Ordering},
    thread,
    time::Duration,
};

use serde::{Deserialize, Serialize};

use crate::protocol::{self, Event, PROTOCOL_VERSION};

static TMP_SEQ: AtomicU64 = AtomicU64::new(0);

/// Normalizes a filesystem path string for stable cross-platform session keys.
/// Uses forward slashes, uppercases Windows drive letters, and strips trailing slashes
/// (preserving root like `/` or `C:/`).
pub fn normalize_path_str(raw: &str) -> String {
    let mut s = raw.replace('\\', "/");
    if s.len() >= 2 && s.as_bytes()[0].is_ascii_lowercase() && s.as_bytes()[1] == b':' {
        s.replace_range(0..1, &s[0..1].to_ascii_uppercase());
    }
    while s.len() > 1 && s.ends_with('/') {
        if s.len() == 3 && s.as_bytes()[1] == b':' {
            break;
        }
        s.pop();
    }
    s
}

/// Normalizes a `Path` for stable cross-platform session keys.
pub fn normalize_path(path: &Path) -> String {
    normalize_path_str(&path.to_string_lossy())
}

/// Location of a worktree's event log inside its Git directory.
pub fn events_path(git_dir: &Path) -> PathBuf {
    git_dir.join("promptseam").join("events.jsonl")
}

/// Location of the global session registry (`~/.promptseam/sessions.json` or `$PROMPTSEAM_HOME/sessions.json`).
pub fn registry_path() -> Option<PathBuf> {
    if let Ok(custom) = std::env::var("PROMPTSEAM_HOME")
        && !custom.trim().is_empty()
    {
        return Some(PathBuf::from(custom).join("sessions.json"));
    }
    let home = std::env::var_os("USERPROFILE").or_else(|| std::env::var_os("HOME"))?;
    Some(
        PathBuf::from(home)
            .join(".promptseam")
            .join("sessions.json"),
    )
}

/// Appends one validated v1 event as a single JSON line.
pub fn append_event(path: &Path, event: &Event) -> io::Result<()> {
    protocol::validate_event(event)
        .map_err(|e| io::Error::new(io::ErrorKind::InvalidInput, e.to_string()))?;
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    let line =
        protocol::to_json_line(event).map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
    let mut file = OpenOptions::new().create(true).append(true).open(path)?;
    writeln!(file, "{line}")?;
    file.flush()
}

/// Result of loading an event log. Unreadable lines are counted honestly instead of failing.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct LoadedEvents {
    pub events: Vec<Event>,
    pub skipped_lines: usize,
}

/// Loads all valid v1 events from `path`. Missing file yields an empty result.
pub fn load_events(path: &Path) -> io::Result<LoadedEvents> {
    let file = match fs::File::open(path) {
        Ok(f) => f,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(LoadedEvents::default()),
        Err(e) => return Err(e),
    };
    let reader = BufReader::new(file);
    let mut loaded = LoadedEvents::default();
    for line in reader.lines() {
        let line = line?;
        if line.trim().is_empty() {
            continue;
        }
        match protocol::parse_event_line(&line) {
            Ok(event) => loaded.events.push(event),
            Err(_) => loaded.skipped_lines += 1,
        }
    }
    Ok(loaded)
}

/// One registered session in `~/.promptseam/sessions.json`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionEntry {
    pub session_id: String,
    pub harness: String,
    pub repo: String,
    pub git_dir: String,
    pub last_seen: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub slot: Option<u8>,
}

/// Global index so one `promptseam` window discovers up to 4 active sessions across repos/worktrees.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionRegistry {
    pub v: u32,
    pub sessions: Vec<SessionEntry>,
}

impl Default for SessionRegistry {
    fn default() -> Self {
        Self {
            v: PROTOCOL_VERSION,
            sessions: Vec::new(),
        }
    }
}

impl SessionRegistry {
    /// Inserts or updates a session.
    /// - If `entry.slot` is `Some(s)`, moves pin `s` exclusively to this session.
    /// - If `entry.slot` is `None`, preserves any existing pin on this session.
    pub fn upsert(&mut self, mut entry: SessionEntry) {
        entry.repo = normalize_path_str(&entry.repo);
        entry.git_dir = normalize_path_str(&entry.git_dir);

        if let Some(slot) = entry.slot {
            if protocol::validate_slot(slot).is_ok() {
                self.clear_slot(slot);
            } else {
                entry.slot = None;
            }
        }

        if let Some(existing) = self.find_mut(&entry.repo, &entry.session_id) {
            let keep_slot = entry.slot.or(existing.slot);
            *existing = entry;
            existing.slot = keep_slot;
        } else {
            self.sessions.push(entry);
        }
    }

    /// Explicitly pins or unpins a session's quadrant slot (`1..=4`).
    pub fn set_slot(&mut self, repo: &str, session_id: &str, slot: Option<u8>) -> bool {
        if let Some(s) = slot
            && protocol::validate_slot(s).is_err()
        {
            return false;
        }
        let repo = normalize_path_str(repo);
        if self.find_mut(&repo, session_id).is_none() {
            return false;
        }
        if let Some(s) = slot {
            self.clear_slot(s);
        }
        if let Some(target) = self.find_mut(&repo, session_id) {
            target.slot = slot;
            return true;
        }
        false
    }

    fn clear_slot(&mut self, slot: u8) {
        for entry in &mut self.sessions {
            if entry.slot == Some(slot) {
                entry.slot = None;
            }
        }
    }

    fn find_mut(&mut self, repo: &str, session_id: &str) -> Option<&mut SessionEntry> {
        self.sessions
            .iter_mut()
            .find(|s| s.repo == repo && s.session_id == session_id)
    }
}

/// Loads the global registry. Missing file yields an empty registry; corrupt JSON returns `InvalidData`.
pub fn load_registry(path: &Path) -> io::Result<SessionRegistry> {
    let text = match fs::read_to_string(path) {
        Ok(t) => t,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(SessionRegistry::default()),
        Err(e) => return Err(e),
    };
    let parsed: SessionRegistry =
        serde_json::from_str(&text).map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
    Ok(parsed)
}

/// Atomically writes the global registry to disk using a unique sibling temp file.
pub fn save_registry(path: &Path, registry: &SessionRegistry) -> io::Result<()> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    let json = serde_json::to_string_pretty(registry)
        .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
    let seq = TMP_SEQ.fetch_add(1, Ordering::Relaxed);
    let tmp = path.with_extension(format!("json.{}.{}.tmp", std::process::id(), seq));
    fs::write(&tmp, json)?;
    let mut last_err = None;
    for attempt in 0..4 {
        match fs::rename(&tmp, path) {
            Ok(()) => return Ok(()),
            Err(err) if err.kind() == io::ErrorKind::PermissionDenied && attempt < 3 => {
                last_err = Some(err);
                thread::sleep(Duration::from_millis(10 * (attempt as u64 + 1)));
            }
            Err(err) => {
                let _ = fs::remove_file(&tmp);
                return Err(err);
            }
        }
    }
    let _ = fs::remove_file(&tmp);
    Err(last_err
        .unwrap_or_else(|| io::Error::new(io::ErrorKind::PermissionDenied, "rename failed")))
}

/// Loads registry (resetting only if missing or corrupt JSON), upserts `entry`, and saves.
pub fn record_session(path: &Path, entry: SessionEntry) -> io::Result<()> {
    let mut reg = match load_registry(path) {
        Ok(r) => r,
        Err(e) if e.kind() == io::ErrorKind::InvalidData => SessionRegistry::default(),
        Err(e) => return Err(e),
    };
    reg.upsert(entry);
    save_registry(path, &reg)
}

/// Persists an event to the worktree's event log and updates the global registry if available.
/// Shared by `promptseam emit` and all built-in harness ingest adapters.
pub fn persist_event(git_dir: &Path, event: &Event) -> io::Result<()> {
    append_event(&events_path(git_dir), event)?;
    if let Some(reg_path) = registry_path() {
        let entry = SessionEntry {
            session_id: event.session_id.clone(),
            harness: event.harness.clone(),
            repo: event.repo.clone(),
            git_dir: normalize_path(git_dir),
            last_seen: event.time.clone(),
            slot: event.slot,
        };
        record_session(&reg_path, entry)?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::protocol::{EventPayload, GitSnapshot};

    static NEXT_ID: AtomicU64 = AtomicU64::new(0);

    fn temp_dir(name: &str) -> PathBuf {
        let id = NEXT_ID.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!(
            "promptseam-store-test-{}-{}-{}",
            name,
            std::process::id(),
            id
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn normalizes_paths_consistently() {
        assert_eq!(normalize_path_str(r"C:\dev\app\"), "C:/dev/app");
        assert_eq!(normalize_path_str(r"c:\dev\app\"), "C:/dev/app");
        assert_eq!(normalize_path_str("C:/dev/app///"), "C:/dev/app");
        assert_eq!(normalize_path_str("c:\\"), "C:/");
        assert_eq!(normalize_path_str("/"), "/");
    }

    #[test]
    fn appends_and_loads_events_and_counts_corrupt_lines_honestly() {
        let dir = temp_dir("events");
        let path = events_path(&dir);

        let e1 = Event {
            v: PROTOCOL_VERSION,
            time: "2026-12-22T22:10:00-08:00".to_string(),
            harness: "claude".to_string(),
            session_id: "s1".to_string(),
            repo: "C:/dev/app".to_string(),
            slot: Some(1),
            payload: EventPayload::SessionStart,
        };
        let e2 = Event {
            v: PROTOCOL_VERSION,
            time: "2026-12-22T22:11:00-08:00".to_string(),
            harness: "claude".to_string(),
            session_id: "s1".to_string(),
            repo: "C:/dev/app".to_string(),
            slot: None,
            payload: EventPayload::PromptStart {
                prompt: "Build store".to_string(),
                git: Some(GitSnapshot {
                    head: Some("abc1234".to_string()),
                    tree: Some("def5678".to_string()),
                }),
            },
        };

        append_event(&path, &e1).unwrap();
        append_event(&path, &e2).unwrap();

        // Inject one malformed line and one unsupported future version line.
        let mut f = OpenOptions::new().append(true).open(&path).unwrap();
        writeln!(f, "{{not valid json").unwrap();
        writeln!(
            f,
            r#"{{"v":99,"time":"2026-12-22T22:12:00-08:00","kind":"session_start","harness":"x","session_id":"s1","repo":"r"}}"#
        )
        .unwrap();

        let loaded = load_events(&path).unwrap();
        assert_eq!(loaded.events, vec![e1, e2]);
        assert_eq!(loaded.skipped_lines, 2);

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn registry_upserts_preserves_pins_and_prevents_slot_collisions() {
        let dir = temp_dir("registry");
        let reg_path = dir.join("sessions.json");

        let make = |id: &str, repo: &str, slot: Option<u8>, time: &str| SessionEntry {
            session_id: id.to_string(),
            harness: "claude".to_string(),
            repo: repo.to_string(),
            git_dir: format!("{repo}/.git"),
            last_seen: time.to_string(),
            slot,
        };

        // Session 1 pins slot 1.
        record_session(
            &reg_path,
            make("s1", r"C:\dev\a\", Some(1), "2026-12-22T22:00:00-08:00"),
        )
        .unwrap();
        // Subsequent event for s1 with forward slashes matches same session & preserves pin 1.
        record_session(
            &reg_path,
            make("s1", "C:/dev/a", None, "2026-12-22T22:01:00-08:00"),
        )
        .unwrap();
        let reg = load_registry(&reg_path).unwrap();
        assert_eq!(reg.sessions.len(), 1);
        assert_eq!(reg.sessions[0].slot, Some(1));
        assert_eq!(reg.sessions[0].last_seen, "2026-12-22T22:01:00-08:00");

        // Session 2 claims slot 1 -> s1 loses slot 1 so slots never collide.
        record_session(
            &reg_path,
            make("s2", "C:/dev/b", Some(1), "2026-12-22T22:02:00-08:00"),
        )
        .unwrap();
        let mut reg = load_registry(&reg_path).unwrap();
        assert_eq!(reg.sessions.len(), 2);
        assert_eq!(reg.sessions[0].slot, None);
        assert_eq!(reg.sessions[1].slot, Some(1));

        // Explicit pin moves s1 to slot 2 and overwrites cleanly on Windows.
        assert!(reg.set_slot(r"C:\dev\a", "s1", Some(2)));
        assert!(!reg.set_slot("C:/dev/a", "s1", Some(9)));
        save_registry(&reg_path, &reg).unwrap();

        let reloaded = load_registry(&reg_path).unwrap();
        assert_eq!(reloaded.sessions[0].slot, Some(2));
        assert_eq!(reloaded.sessions[1].slot, Some(1));

        let _ = fs::remove_dir_all(&dir);
    }
}
