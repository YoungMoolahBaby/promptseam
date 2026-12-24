//! TUI application state: multi-session loading, uniform `▸`/`▾` tree navigation,
//! slot pinning, and lazy inline diff loading.

use std::{
    collections::{HashMap, HashSet},
    fs,
    path::{Path, PathBuf},
    time::SystemTime,
};

use crate::{
    chain::{self, CheckStatus, PromptTurn, SeamStatus, SessionChain, SessionMeta},
    git::{self, EMPTY_TREE_SHA, FileStat},
    protocol::{Event, EventPayload},
    store::{self, SessionEntry},
};
use time::{Duration, OffsetDateTime, format_description::well_known::Rfc3339};

/// Maximum number of concurrent sessions displayed in the 2×2 strip / session bar.
pub const MAX_SESSIONS: usize = 4;

/// Number of recent commits loaded per repo.
const COMMIT_LIMIT: usize = 12;

/// Window within which two unpinned sessions in the same repo are treated as concurrent.
const CONCURRENCY_WINDOW: Duration = Duration::minutes(30);

/// Stable identifier for every row in the uniform `▸`/`▾` abstraction tree.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum NodeId {
    Commit(usize),
    CommitSeam(usize, usize),
    CommitPrompt(usize, usize),
    CommitFile(usize, usize),
    CommitPromptFile(usize, usize, usize),
    ActiveHeader,
    ActiveSeam(usize),
    ActivePrompt(usize),
    ActivePromptFile(usize, usize),
    LiveSeam,
    ActiveFile(usize),
}

/// Visual kind of a flattened tree row.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RowKind {
    Commit(usize),
    Seam {
        status: SeamStatus,
        time: Option<String>,
        label: String,
    },
    Prompt {
        commit_idx: Option<usize>,
        prompt_idx: usize,
    },
    ActiveHeader,
    File {
        stat: FileStat,
        has_counts: bool,
        from_tree: Option<String>,
        to_tree: Option<String>,
    },
}

/// One flattened row in the Chain panel's visible tree.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TreeRow {
    pub id: NodeId,
    pub parent: Option<NodeId>,
    pub depth: u8,
    pub expandable: bool,
    pub expanded: bool,
    pub kind: RowKind,
}

/// One tracked session (or Git-only fallback repo).
#[derive(Debug, Clone)]
pub struct SessionView {
    pub label: String,
    pub repo: String,
    pub git_dir: String,
    pub session_id: Option<String>,
    pub slot: Option<u8>,
    pub chain: SessionChain,
}

/// Scrollable inline diff viewer (Layer 3 / `d` key).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DiffView {
    pub title: String,
    pub lines: Vec<String>,
    pub scroll: usize,
}

/// Full interactive state of the calm TUI.
pub struct App {
    pub cwd: PathBuf,
    pub registry_path: Option<PathBuf>,
    pub sessions: Vec<SessionView>,
    pub active_session: usize,
    pub selected: Option<NodeId>,
    pub expanded: HashSet<NodeId>,
    pub diff: Option<DiffView>,
    pub status_note: Option<String>,
    pub strip_mode: bool,
    watched_mtimes: HashMap<PathBuf, Option<SystemTime>>,
}

impl App {
    /// Loads live state from disk (global registry + current repo fallback).
    pub fn load(cwd: PathBuf, registry_path: Option<PathBuf>) -> Self {
        let mut expanded = HashSet::new();
        expanded.insert(NodeId::ActiveHeader);
        let mut app = Self {
            cwd,
            registry_path,
            sessions: Vec::new(),
            active_session: 0,
            selected: None,
            expanded,
            diff: None,
            status_note: None,
            strip_mode: false,
            watched_mtimes: HashMap::new(),
        };
        app.refresh();
        app
    }

    /// Constructs an in-memory `App` directly for deterministic `TestBackend` tests.
    pub fn from_sessions(sessions: Vec<SessionView>) -> Self {
        let mut expanded = HashSet::new();
        expanded.insert(NodeId::ActiveHeader);
        let mut app = Self {
            cwd: PathBuf::new(),
            registry_path: None,
            sessions,
            active_session: 0,
            selected: None,
            expanded,
            diff: None,
            status_note: None,
            strip_mode: false,
            watched_mtimes: HashMap::new(),
        };
        app.ensure_valid_selection();
        app
    }

    /// Reloads all sessions from disk while preserving active session, expansions, and selection.
    pub fn refresh(&mut self) {
        let prev_key = self
            .current_session()
            .map(|s| (s.repo.clone(), s.session_id.clone()));

        let reg = self
            .registry_path
            .as_deref()
            .and_then(|p| store::load_registry(p).ok())
            .unwrap_or_default();

        let ordered: Vec<SessionEntry> = order_registry_entries(&reg.sessions)
            .into_iter()
            .filter(|e| Path::new(&e.git_dir).exists())
            .collect();
        let display_entries = select_display_sessions(&ordered);

        let mut loaded: Vec<SessionView> = Vec::new();
        let mut watched: HashMap<PathBuf, Option<SystemTime>> = HashMap::new();
        if let Some(rp) = &self.registry_path {
            watched.insert(rp.clone(), file_mtime(rp));
        }

        for entry in display_entries.into_iter().take(MAX_SESSIONS) {
            let repo_path = PathBuf::from(&entry.repo);
            let git_dir = PathBuf::from(&entry.git_dir);
            let view = load_session_view(&repo_path, &git_dir, Some(&entry), &mut watched);
            loaded.push(view);
        }

        // Always include the current repo in Git-only mode if not already represented.
        let cwd_repo = git::discover_repo(&self.cwd);
        if let Some(here) = &cwd_repo {
            let here_repo = store::normalize_path(&here.root);
            let already = loaded.iter().any(|s| s.repo == here_repo);
            if !already && loaded.len() < MAX_SESSIONS {
                let view = load_session_view(&here.root, &here.git_dir, None, &mut watched);
                loaded.push(view);
            }
        }

        self.sessions = loaded;
        self.watched_mtimes = watched;

        if let Some((prev_repo, prev_sid)) = prev_key {
            if let Some(idx) = self
                .sessions
                .iter()
                .position(|s| s.repo == prev_repo && s.session_id == prev_sid)
            {
                self.active_session = idx;
            } else if self.active_session >= self.sessions.len() {
                self.active_session = 0;
            }
        } else if let Some(here) = &cwd_repo {
            let here_repo = store::normalize_path(&here.root);
            if let Some(idx) = self.sessions.iter().position(|s| s.repo == here_repo) {
                self.active_session = idx;
            } else {
                self.active_session = 0;
            }
        } else if self.active_session >= self.sessions.len() {
            self.active_session = 0;
        }
        self.ensure_valid_selection();
    }

    /// Cheap, zero-motion disk check: true only if any watched file's mtime changed.
    pub fn has_disk_changes(&self) -> bool {
        self.watched_mtimes
            .iter()
            .any(|(path, old)| file_mtime(path) != *old)
    }

    pub fn current_session(&self) -> Option<&SessionView> {
        self.sessions.get(self.active_session)
    }

    /// Selects session by 0-based index (`1`–`4` keys map to `0..4`).
    pub fn select_session(&mut self, index: usize) {
        if index < self.sessions.len() {
            self.active_session = index;
            self.diff = None;
            self.status_note = None;
            self.ensure_valid_selection();
        }
    }

    /// Moves the active session left (`-1`) or right (`+1`) and persists its slot pin (`1..=4`).
    pub fn shift_slot(&mut self, delta: isize) {
        if self.sessions.is_empty() {
            return;
        }
        let target = (self.active_session as isize + delta)
            .clamp(0, (self.sessions.len() - 1).min(MAX_SESSIONS - 1) as isize)
            as usize;
        if target == self.active_session {
            return;
        }
        self.sessions.swap(self.active_session, target);
        self.active_session = target;

        // Assign explicit 1..=4 pins matching the new order.
        for (i, s) in self.sessions.iter_mut().enumerate() {
            s.slot = Some((i + 1) as u8);
        }
        self.persist_slot_pins();
        self.status_note = Some(format!("Pinned to slot [{}]", target + 1));
    }

    fn persist_slot_pins(&self) {
        let Some(reg_path) = self.registry_path.as_deref() else {
            return;
        };
        let Ok(mut reg) = store::load_registry(reg_path) else {
            return;
        };
        let mut changed = false;
        for s in &self.sessions {
            if let (Some(sid), Some(slot)) = (s.session_id.as_deref(), s.slot)
                && reg.set_slot(&s.repo, sid, Some(slot))
            {
                changed = true;
            }
        }
        if changed {
            let _ = store::save_registry(reg_path, &reg);
        }
    }

    /// Flattens the current session's commits, active work, seams, prompts, and files
    /// into a uniform `▸`/`▾` abstraction tree.
    pub fn visible_rows(&self) -> Vec<TreeRow> {
        let Some(session) = self.current_session() else {
            return Vec::new();
        };
        build_tree_rows(&session.chain, &self.expanded)
    }

    pub fn move_selection(&mut self, delta: isize) {
        if let Some(diff) = &mut self.diff {
            let max_scroll = diff.lines.len().saturating_sub(1);
            let next = (diff.scroll as isize + delta).clamp(0, max_scroll as isize) as usize;
            diff.scroll = next;
            return;
        }
        if self.strip_mode {
            if !self.sessions.is_empty() {
                let next = (self.active_session as isize + delta)
                    .clamp(0, self.sessions.len().saturating_sub(1) as isize)
                    as usize;
                self.select_session(next);
            }
            return;
        }
        let rows = self.visible_rows();
        if rows.is_empty() {
            self.selected = None;
            return;
        }
        let cur = self
            .selected
            .as_ref()
            .and_then(|id| rows.iter().position(|r| &r.id == id))
            .unwrap_or(0);
        let next = (cur as isize + delta).clamp(0, rows.len().saturating_sub(1) as isize) as usize;
        self.selected = Some(rows[next].id.clone());
        self.status_note = None;
    }

    pub fn jump_top(&mut self) {
        if let Some(diff) = &mut self.diff {
            diff.scroll = 0;
            return;
        }
        if self.strip_mode {
            self.select_session(0);
            return;
        }
        let rows = self.visible_rows();
        self.selected = rows.first().map(|r| r.id.clone());
        self.status_note = None;
    }

    pub fn jump_bottom(&mut self) {
        if let Some(diff) = &mut self.diff {
            diff.scroll = diff.lines.len().saturating_sub(1);
            return;
        }
        if self.strip_mode {
            if !self.sessions.is_empty() {
                self.select_session(self.sessions.len() - 1);
            }
            return;
        }
        let rows = self.visible_rows();
        self.selected = rows.last().map(|r| r.id.clone());
        self.status_note = None;
    }

    /// `Enter` or `→`: expand collapsible node, or open inline diff on a leaf file / seam.
    pub fn expand_or_open(&mut self) {
        if self.diff.is_some() {
            return;
        }
        let rows = self.visible_rows();
        let Some(row) = self.selected_row(&rows) else {
            return;
        };
        if row.expandable {
            if self.expanded.contains(&row.id) {
                self.expanded.remove(&row.id);
            } else {
                self.expanded.insert(row.id);
            }
            self.ensure_valid_selection();
        } else {
            self.open_diff_for_selected();
        }
    }

    /// `→`: strictly expand (never collapses); opens diff if already a leaf file/seam.
    pub fn expand_right(&mut self) {
        if self.diff.is_some() {
            return;
        }
        let rows = self.visible_rows();
        let Some(row) = self.selected_row(&rows) else {
            return;
        };
        if row.expandable {
            self.expanded.insert(row.id);
        } else {
            self.open_diff_for_selected();
        }
    }

    /// `←`: closes inline diff, collapses an expanded node, or jumps focus to its parent.
    pub fn collapse_or_parent(&mut self) {
        if self.diff.is_some() {
            self.diff = None;
            return;
        }
        let rows = self.visible_rows();
        let Some(row) = self.selected_row(&rows) else {
            return;
        };
        if row.expandable && row.expanded {
            self.expanded.remove(&row.id);
            self.ensure_valid_selection();
        } else if let Some(parent) = row.parent {
            self.selected = Some(parent);
        }
    }

    /// `d`: toggles inline diff for the currently selected commit, prompt, seam, or file.
    pub fn toggle_diff(&mut self) {
        if self.diff.is_some() {
            self.diff = None;
        } else {
            self.open_diff_for_selected();
        }
    }

    /// Opens the inline unified diff for whatever node is currently selected.
    pub fn open_diff_for_selected(&mut self) {
        let rows = self.visible_rows();
        let Some(row) = self.selected_row(&rows) else {
            return;
        };
        let Some(session) = self.current_session() else {
            return;
        };
        let repo = PathBuf::from(&session.repo);
        let (title, from, to, path) = diff_spec_for_row(&session.chain, &row);

        let lines = match (from, to) {
            (Some(a), Some(b)) => match git::diff_unified(&repo, &a, &b, path.as_deref()) {
                Some(text) if text.trim().is_empty() => {
                    vec!["No file differences between these snapshots.".to_string()]
                }
                Some(text) => text.lines().map(ToString::to_string).collect(),
                None => vec!["Diff unavailable (could not read Git objects).".to_string()],
            },
            _ => vec!["Diff not checked (missing before/after snapshot).".to_string()],
        };

        self.diff = Some(DiffView {
            title,
            lines,
            scroll: 0,
        });
    }

    pub fn close_diff(&mut self) -> bool {
        self.diff.take().is_some()
    }

    fn selected_row(&self, rows: &[TreeRow]) -> Option<TreeRow> {
        let id = self.selected.as_ref()?;
        rows.iter().find(|r| &r.id == id).cloned()
    }

    fn ensure_valid_selection(&mut self) {
        let rows = self.visible_rows();
        if rows.is_empty() {
            self.selected = None;
            return;
        }
        if let Some(id) = &self.selected
            && rows.iter().any(|r| &r.id == id)
        {
            return;
        }
        // Prefer selecting the Active group (or latest prompt) over old commits at startup.
        if let Some(last_active) = rows
            .iter()
            .rev()
            .find(|r| matches!(r.id, NodeId::ActivePrompt(_) | NodeId::ActiveHeader))
        {
            self.selected = Some(last_active.id.clone());
        } else {
            self.selected = rows.last().map(|r| r.id.clone());
        }
    }
}

/// Orders registry entries: explicit pins `1..=4` first in slot order, then newest `last_seen`.
pub fn order_registry_entries(entries: &[SessionEntry]) -> Vec<SessionEntry> {
    let mut pinned: Vec<SessionEntry> = entries
        .iter()
        .filter(|e| e.slot.is_some())
        .cloned()
        .collect();
    pinned.sort_by_key(|e| e.slot.unwrap_or(99));

    let mut unpinned: Vec<SessionEntry> = entries
        .iter()
        .filter(|e| e.slot.is_none())
        .cloned()
        .collect();
    unpinned.sort_by(|a, b| {
        let ta = OffsetDateTime::parse(&a.last_seen, &Rfc3339).ok();
        let tb = OffsetDateTime::parse(&b.last_seen, &Rfc3339).ok();
        tb.cmp(&ta).then_with(|| b.last_seen.cmp(&a.last_seen))
    });

    pinned.extend(unpinned);
    pinned
}

/// Filters ordered registry entries so old sequential sessions in the same repo don't crowd
/// the 4 TUI slots, while keeping all pinned sessions and genuinely concurrent peers.
pub fn select_display_sessions(ordered: &[SessionEntry]) -> Vec<SessionEntry> {
    let mut newest_by_repo: HashMap<&str, OffsetDateTime> = HashMap::new();
    for entry in ordered {
        if let Ok(dt) = OffsetDateTime::parse(&entry.last_seen, &Rfc3339) {
            newest_by_repo
                .entry(entry.repo.as_str())
                .and_modify(|cur| {
                    if dt > *cur {
                        *cur = dt;
                    }
                })
                .or_insert(dt);
        }
    }

    let mut seen_unpinned_repo: HashSet<&str> = HashSet::new();
    let mut selected = Vec::with_capacity(ordered.len());
    for entry in ordered {
        if entry.slot.is_some() {
            selected.push(entry.clone());
            continue;
        }
        if seen_unpinned_repo.insert(entry.repo.as_str()) {
            selected.push(entry.clone());
            continue;
        }
        if let (Some(&newest), Ok(dt)) = (
            newest_by_repo.get(entry.repo.as_str()),
            OffsetDateTime::parse(&entry.last_seen, &Rfc3339),
        ) && (newest - dt) <= CONCURRENCY_WINDOW
        {
            selected.push(entry.clone());
        }
    }
    selected
}

/// Detects whether another session in the same worktree's event log actually overlapped with
/// or followed `session_id` (or was actively mid-prompt nearby), avoiding false alarms on
/// sequential sessions from earlier days.
pub fn detect_shared_dir(events: &[Event], session_id: Option<&str>) -> bool {
    let Some(sid) = session_id else {
        return false;
    };
    let first_time = events
        .iter()
        .filter(|e| e.session_id == sid)
        .filter_map(|e| OffsetDateTime::parse(&e.time, &Rfc3339).ok())
        .min();
    let Some(first_time) = first_time else {
        return false;
    };

    let mut peer_in_progress: HashMap<&str, Option<OffsetDateTime>> = HashMap::new();
    for event in events {
        if event.session_id == sid {
            continue;
        }
        let Ok(dt) = OffsetDateTime::parse(&event.time, &Rfc3339) else {
            continue;
        };
        if dt >= first_time {
            return true;
        }
        match &event.payload {
            EventPayload::PromptStart { .. } => {
                peer_in_progress.insert(event.session_id.as_str(), Some(dt));
            }
            EventPayload::PromptEnd { .. } => {
                peer_in_progress.insert(event.session_id.as_str(), None);
            }
            _ => {}
        }
    }

    peer_in_progress
        .values()
        .flatten()
        .any(|&start_dt| (first_time - start_dt) <= CONCURRENCY_WINDOW)
}

/// Builds the uniform `▸`/`▾` abstraction tree for a single `SessionChain`.
pub fn build_tree_rows(chain: &SessionChain, expanded: &HashSet<NodeId>) -> Vec<TreeRow> {
    let mut rows = Vec::new();

    for (ci, commit) in chain.commits.iter().enumerate() {
        let cid = NodeId::Commit(ci);
        let expandable = !commit.prompts.is_empty() || !commit.files.is_empty();
        let is_open = expandable && expanded.contains(&cid);
        rows.push(TreeRow {
            id: cid.clone(),
            parent: None,
            depth: 0,
            expandable,
            expanded: is_open,
            kind: RowKind::Commit(ci),
        });

        if is_open {
            if !commit.prompts.is_empty() {
                for (pi, prompt) in commit.prompts.iter().enumerate() {
                    push_seam_if_notable(
                        &mut rows,
                        NodeId::CommitSeam(ci, pi),
                        cid.clone(),
                        1,
                        &prompt.seam_before,
                        Some(prompt.time_start.clone()),
                        "gap before prompt",
                    );
                    push_prompt_rows(
                        &mut rows,
                        PromptSlot {
                            id: NodeId::CommitPrompt(ci, pi),
                            parent: cid.clone(),
                            depth: 1,
                            commit_idx: Some(ci),
                            prompt_idx: pi,
                        },
                        prompt,
                        chain.live_tree.as_deref(),
                        expanded,
                    );
                }
            } else {
                let parent_ref = commit
                    .parent_sha
                    .clone()
                    .unwrap_or_else(|| EMPTY_TREE_SHA.to_string());
                for (fi, path) in commit.files.iter().enumerate() {
                    rows.push(TreeRow {
                        id: NodeId::CommitFile(ci, fi),
                        parent: Some(cid.clone()),
                        depth: 1,
                        expandable: false,
                        expanded: false,
                        kind: RowKind::File {
                            stat: FileStat {
                                path: path.clone(),
                                added: 0,
                                removed: 0,
                                binary: false,
                            },
                            has_counts: false,
                            from_tree: Some(parent_ref.clone()),
                            to_tree: Some(commit.sha.clone()),
                        },
                    });
                }
            }
        }
    }

    // Active uncommitted group (shown whenever there are prompts, dirty files, or a live gap).
    let show_active = !chain.active.is_empty() || !chain.active.live_seam.is_clean();
    if show_active {
        let aid = NodeId::ActiveHeader;
        let has_children = !chain.active.prompts.is_empty()
            || !chain.active.uncommitted_files.is_empty()
            || !chain.active.live_seam.is_clean();
        let is_open = has_children && expanded.contains(&aid);
        rows.push(TreeRow {
            id: aid.clone(),
            parent: None,
            depth: 0,
            expandable: has_children,
            expanded: is_open,
            kind: RowKind::ActiveHeader,
        });

        if is_open {
            for (pi, prompt) in chain.active.prompts.iter().enumerate() {
                push_seam_if_notable(
                    &mut rows,
                    NodeId::ActiveSeam(pi),
                    aid.clone(),
                    1,
                    &prompt.seam_before,
                    Some(prompt.time_start.clone()),
                    "gap before prompt",
                );
                push_prompt_rows(
                    &mut rows,
                    PromptSlot {
                        id: NodeId::ActivePrompt(pi),
                        parent: aid.clone(),
                        depth: 1,
                        commit_idx: None,
                        prompt_idx: pi,
                    },
                    prompt,
                    chain.live_tree.as_deref(),
                    expanded,
                );
            }

            push_seam_if_notable(
                &mut rows,
                NodeId::LiveSeam,
                aid.clone(),
                1,
                &chain.active.live_seam,
                None,
                "after last prompt",
            );

            if chain.active.prompts.is_empty() {
                let base_tree = chain
                    .safe_commit
                    .as_ref()
                    .map(|c| c.tree.clone())
                    .unwrap_or_else(|| EMPTY_TREE_SHA.to_string());
                for (fi, stat) in chain.active.uncommitted_files.iter().enumerate() {
                    rows.push(TreeRow {
                        id: NodeId::ActiveFile(fi),
                        parent: Some(aid.clone()),
                        depth: 1,
                        expandable: false,
                        expanded: false,
                        kind: RowKind::File {
                            stat: stat.clone(),
                            has_counts: true,
                            from_tree: Some(base_tree.clone()),
                            to_tree: chain.live_tree.clone(),
                        },
                    });
                }
            }
        }
    }

    rows
}

fn push_seam_if_notable(
    rows: &mut Vec<TreeRow>,
    id: NodeId,
    parent: NodeId,
    depth: u8,
    seam: &SeamStatus,
    time: Option<String>,
    label: &str,
) {
    // Information efficiency: clean seams stay silent in the chain; anomalies stand out.
    // Don't spam "hooks not connected" as a seam row when unconnected (Needs You already states it).
    if matches!(
        seam,
        SeamStatus::Clean | SeamStatus::NotChecked("hooks not connected")
    ) {
        return;
    }
    rows.push(TreeRow {
        id,
        parent: Some(parent),
        depth,
        expandable: false,
        expanded: false,
        kind: RowKind::Seam {
            status: seam.clone(),
            time,
            label: label.to_string(),
        },
    });
}

struct PromptSlot {
    id: NodeId,
    parent: NodeId,
    depth: u8,
    commit_idx: Option<usize>,
    prompt_idx: usize,
}

fn push_prompt_rows(
    rows: &mut Vec<TreeRow>,
    slot: PromptSlot,
    prompt: &PromptTurn,
    live_tree: Option<&str>,
    expanded: &HashSet<NodeId>,
) {
    let expandable = !prompt.files.is_empty();
    let is_open = expandable && expanded.contains(&slot.id);
    rows.push(TreeRow {
        id: slot.id.clone(),
        parent: Some(slot.parent),
        depth: slot.depth,
        expandable,
        expanded: is_open,
        kind: RowKind::Prompt {
            commit_idx: slot.commit_idx,
            prompt_idx: slot.prompt_idx,
        },
    });

    if is_open {
        let from_tree = prompt.git_before.as_ref().and_then(|g| g.tree.clone());
        let to_tree = prompt
            .git_after
            .as_ref()
            .and_then(|g| g.tree.clone())
            .or_else(|| {
                prompt
                    .in_progress
                    .then(|| live_tree.map(ToString::to_string))
                    .flatten()
            });
        for (fi, stat) in prompt.files.iter().enumerate() {
            let file_id = match slot.commit_idx {
                Some(ci) => NodeId::CommitPromptFile(ci, slot.prompt_idx, fi),
                None => NodeId::ActivePromptFile(slot.prompt_idx, fi),
            };
            rows.push(TreeRow {
                id: file_id,
                parent: Some(slot.id.clone()),
                depth: slot.depth + 1,
                expandable: false,
                expanded: false,
                kind: RowKind::File {
                    stat: stat.clone(),
                    has_counts: true,
                    from_tree: from_tree.clone(),
                    to_tree: to_tree.clone(),
                },
            });
        }
    }
}

fn diff_spec_for_row(
    chain: &SessionChain,
    row: &TreeRow,
) -> (String, Option<String>, Option<String>, Option<String>) {
    match &row.kind {
        RowKind::Commit(ci) => {
            let c = &chain.commits[*ci];
            let from = c
                .parent_sha
                .clone()
                .unwrap_or_else(|| EMPTY_TREE_SHA.to_string());
            (
                format!("Commit {} — {}", c.short_sha, c.subject),
                Some(from),
                Some(c.sha.clone()),
                None,
            )
        }
        RowKind::Seam { status, label, .. } => match status {
            SeamStatus::Changed {
                from_tree, to_tree, ..
            } => (
                format!("Gap diff ({label})"),
                Some(from_tree.clone()),
                Some(to_tree.clone()),
                None,
            ),
            _ => (format!("Gap ({label})"), None, None, None),
        },
        RowKind::Prompt {
            commit_idx,
            prompt_idx,
        } => {
            let turn = match commit_idx {
                Some(ci) => &chain.commits[*ci].prompts[*prompt_idx],
                None => &chain.active.prompts[*prompt_idx],
            };
            let from = turn.git_before.as_ref().and_then(|g| g.tree.clone());
            let to = turn
                .git_after
                .as_ref()
                .and_then(|g| g.tree.clone())
                .or_else(|| turn.in_progress.then(|| chain.live_tree.clone()).flatten());
            (format!("Prompt diff — {}", turn.prompt), from, to, None)
        }
        RowKind::ActiveHeader => {
            let from = chain
                .safe_commit
                .as_ref()
                .map(|c| c.tree.clone())
                .unwrap_or_else(|| EMPTY_TREE_SHA.to_string());
            (
                "Active uncommitted diff".to_string(),
                Some(from),
                chain.live_tree.clone(),
                None,
            )
        }
        RowKind::File {
            stat,
            from_tree,
            to_tree,
            ..
        } => (
            format!("File diff — {}", stat.path),
            from_tree.clone(),
            to_tree.clone(),
            Some(stat.path.clone()),
        ),
    }
}

fn load_session_view(
    repo_path: &Path,
    git_dir: &Path,
    entry: Option<&SessionEntry>,
    watched: &mut HashMap<PathBuf, Option<SystemTime>>,
) -> SessionView {
    let events_file = store::events_path(git_dir);
    let head_file = git_dir.join("HEAD");
    watched.insert(events_file.clone(), file_mtime(&events_file));
    watched.insert(head_file.clone(), file_mtime(&head_file));
    if let Some(ref_file) = resolve_head_ref_file(git_dir) {
        watched.insert(ref_file.clone(), file_mtime(&ref_file));
    }
    let packed_refs = git_common_dir(git_dir).join("packed-refs");
    watched.insert(packed_refs.clone(), file_mtime(&packed_refs));

    let loaded = store::load_events(&events_file).unwrap_or_default();
    let shared_dir = detect_shared_dir(&loaded.events, entry.map(|e| e.session_id.as_str()));
    let commits = git::recent_commits(repo_path, COMMIT_LIMIT);
    let live = git::live_state(repo_path, git_dir);
    let meta = SessionMeta {
        harness: entry.map(|e| e.harness.clone()),
        session_id: entry.map(|e| e.session_id.clone()),
        shared_dir,
        skipped_event_lines: loaded.skipped_lines,
    };

    let chain = chain::build_chain(&commits, &loaded.events, &live, &meta, |from, to| {
        git::diff_numstat(repo_path, from, to)
    });

    let repo_norm = store::normalize_path(repo_path);
    let label = repo_path
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| repo_norm.clone());

    SessionView {
        label,
        repo: repo_norm,
        git_dir: store::normalize_path(git_dir),
        session_id: entry.map(|e| e.session_id.clone()),
        slot: entry.and_then(|e| e.slot),
        chain,
    }
}

fn file_mtime(path: &Path) -> Option<SystemTime> {
    fs::metadata(path).ok()?.modified().ok()
}

/// Resolves the common `.git` directory for worktrees (which contain a `commondir` file).
fn git_common_dir(git_dir: &Path) -> PathBuf {
    if let Ok(rel) = fs::read_to_string(git_dir.join("commondir")) {
        let trimmed = rel.trim();
        if !trimmed.is_empty() {
            let p = PathBuf::from(trimmed);
            return if p.is_absolute() { p } else { git_dir.join(p) };
        }
    }
    git_dir.to_path_buf()
}

/// Resolves the branch ref file referenced by `HEAD` (e.g. `.git/refs/heads/main`) so
/// `git commit` triggers a quiet UI refresh without polling Git subprocesses.
fn resolve_head_ref_file(git_dir: &Path) -> Option<PathBuf> {
    let head_text = fs::read_to_string(git_dir.join("HEAD")).ok()?;
    let target = head_text.trim().strip_prefix("ref:")?.trim();
    if target.is_empty() {
        return None;
    }
    Some(git_common_dir(git_dir).join(target))
}

/// Concise human check label paired with its calm symbol.
pub fn check_label(status: &CheckStatus) -> &'static str {
    match status {
        CheckStatus::Passed => "✓ passed",
        CheckStatus::Failed => "✗ failed",
        CheckStatus::Stale { passed: true } => "~ stale (edited after pass)",
        CheckStatus::Stale { passed: false } => "~ stale (edited after fail)",
        CheckStatus::NotChecked => "? not checked",
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        git::{CommitInfo, LiveRepoState},
        protocol::{Event, EventPayload, GitSnapshot, PROTOCOL_VERSION},
    };

    fn sample_session() -> SessionView {
        let commits = vec![CommitInfo {
            sha: "c100000".to_string(),
            short_sha: "c100000".to_string(),
            parent_sha: None,
            time: "2026-12-22T21:35:00-08:00".to_string(),
            tree: "t1".to_string(),
            subject: "Start promptseam".to_string(),
            files: vec!["src/main.rs".to_string()],
        }];
        let events = vec![
            Event {
                v: PROTOCOL_VERSION,
                time: "2026-12-22T21:40:00-08:00".to_string(),
                harness: "claude".to_string(),
                session_id: "s1".to_string(),
                repo: "C:/dev/promptseam".to_string(),
                slot: Some(1),
                payload: EventPayload::PromptStart {
                    prompt: "Add dropdown tree".to_string(),
                    git: Some(GitSnapshot {
                        head: Some("c100000".to_string()),
                        tree: Some("t1".to_string()),
                    }),
                },
            },
            Event {
                v: PROTOCOL_VERSION,
                time: "2026-12-22T21:41:00-08:00".to_string(),
                harness: "claude".to_string(),
                session_id: "s1".to_string(),
                repo: "C:/dev/promptseam".to_string(),
                slot: Some(1),
                payload: EventPayload::PromptEnd {
                    git: Some(GitSnapshot {
                        head: Some("c100000".to_string()),
                        tree: Some("t2".to_string()),
                    }),
                },
            },
        ];
        let live = LiveRepoState {
            branch: Some("main".to_string()),
            head: Some("c100000".to_string()),
            tree: Some("t2".to_string()),
        };
        let chain = chain::build_chain(
            &commits,
            &events,
            &live,
            &SessionMeta {
                harness: Some("claude".to_string()),
                session_id: Some("s1".to_string()),
                ..SessionMeta::default()
            },
            |from, to| {
                if from == "t1" && to == "t2" {
                    vec![FileStat {
                        path: "src/ui.rs".to_string(),
                        added: 20,
                        removed: 4,
                        binary: false,
                    }]
                } else {
                    Vec::new()
                }
            },
        );
        SessionView {
            label: "promptseam".to_string(),
            repo: "C:/dev/promptseam".to_string(),
            git_dir: "C:/dev/promptseam/.git".to_string(),
            session_id: Some("s1".to_string()),
            slot: Some(1),
            chain,
        }
    }

    #[test]
    fn dropdown_tree_expands_and_collapses_uniformly() {
        let mut app = App::from_sessions(vec![sample_session()]);
        // Initial: Commit(0) collapsed, ActiveHeader expanded -> ActivePrompt(0) visible.
        let rows = app.visible_rows();
        assert_eq!(rows.len(), 3);
        assert_eq!(rows[0].id, NodeId::Commit(0));
        assert_eq!(rows[1].id, NodeId::ActiveHeader);
        assert_eq!(rows[2].id, NodeId::ActivePrompt(0));
        assert_eq!(app.selected, Some(NodeId::ActivePrompt(0)));

        // Expand ActivePrompt(0) -> reveals its file child.
        app.expand_or_open();
        let rows = app.visible_rows();
        assert_eq!(rows.len(), 4);
        assert_eq!(rows[3].id, NodeId::ActivePromptFile(0, 0));

        // Collapse via left arrow -> back to 3 rows.
        app.collapse_or_parent();
        assert_eq!(app.visible_rows().len(), 3);

        // Left arrow on collapsed child jumps to parent (ActiveHeader).
        app.collapse_or_parent();
        assert_eq!(app.selected, Some(NodeId::ActiveHeader));
    }

    #[test]
    fn shift_slot_reorders_sessions_and_updates_pins() {
        let s1 = sample_session();
        let mut s2 = sample_session();
        s2.label = "api".to_string();
        s2.repo = "C:/dev/api".to_string();
        s2.slot = Some(2);

        let mut app = App::from_sessions(vec![s1, s2]);
        assert_eq!(app.sessions[0].label, "promptseam");
        app.shift_slot(1);
        assert_eq!(app.active_session, 1);
        assert_eq!(app.sessions[0].label, "api");
        assert_eq!(app.sessions[1].label, "promptseam");
        assert_eq!(app.sessions[1].slot, Some(2));
    }

    #[test]
    fn strip_mode_up_down_switches_between_sessions() {
        let s1 = sample_session();
        let mut s2 = sample_session();
        s2.label = "api".to_string();
        s2.repo = "C:/dev/api".to_string();

        let mut app = App::from_sessions(vec![s1, s2]);
        app.strip_mode = true;
        assert_eq!(app.active_session, 0);
        app.move_selection(1);
        assert_eq!(app.active_session, 1);
        app.move_selection(-1);
        assert_eq!(app.active_session, 0);
    }

    #[test]
    fn resolves_head_ref_file_for_normal_repo_and_worktree() {
        let id = std::process::id();
        let root = std::env::temp_dir().join(format!("promptseam-refwatch-{id}"));
        let _ = fs::remove_dir_all(&root);
        let common = root.join("main.git");
        let wt = common.join("worktrees").join("feat");
        fs::create_dir_all(&wt).unwrap();
        fs::write(common.join("HEAD"), "ref: refs/heads/main\n").unwrap();
        fs::write(wt.join("HEAD"), "ref: refs/heads/feat\n").unwrap();
        fs::write(wt.join("commondir"), "../..\n").unwrap();

        assert_eq!(
            resolve_head_ref_file(&common),
            Some(common.join("refs/heads/main"))
        );
        assert_eq!(
            resolve_head_ref_file(&wt),
            Some(wt.join("../..").join("refs/heads/feat"))
        );
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn detect_shared_dir_ignores_sequential_sessions_and_flags_concurrent_peers() {
        let mk = |sid: &str, time: &str, payload: EventPayload| Event {
            v: PROTOCOL_VERSION,
            time: time.to_string(),
            harness: "claude".to_string(),
            session_id: sid.to_string(),
            repo: "C:/dev/app".to_string(),
            slot: None,
            payload,
        };

        // Sequential sessions (even if an older session from yesterday never closed its turn).
        let sequential = vec![
            mk(
                "s_old",
                "2026-12-21T10:00:00-08:00",
                EventPayload::PromptStart {
                    prompt: "Yesterday".to_string(),
                    git: None,
                },
            ),
            mk(
                "s_today",
                "2026-12-22T10:00:00-08:00",
                EventPayload::PromptStart {
                    prompt: "Today".to_string(),
                    git: None,
                },
            ),
        ];
        assert!(!detect_shared_dir(&sequential, Some("s_today")));
        assert!(detect_shared_dir(&sequential, Some("s_old")));

        // Truly concurrent sessions: s1 is mid-prompt when s2 starts 2 minutes later.
        let concurrent = vec![
            mk(
                "s1",
                "2026-12-22T10:00:00-08:00",
                EventPayload::PromptStart {
                    prompt: "Agent 1".to_string(),
                    git: None,
                },
            ),
            mk(
                "s2",
                "2026-12-22T10:02:00-08:00",
                EventPayload::PromptStart {
                    prompt: "Agent 2".to_string(),
                    git: None,
                },
            ),
        ];
        assert!(detect_shared_dir(&concurrent, Some("s1")));
        assert!(detect_shared_dir(&concurrent, Some("s2")));
    }

    #[test]
    fn select_display_sessions_deduplicates_old_same_repo_sessions_but_keeps_concurrent_and_pinned()
    {
        let entry = |sid: &str, repo: &str, last_seen: &str, slot: Option<u8>| SessionEntry {
            session_id: sid.to_string(),
            harness: "claude".to_string(),
            repo: repo.to_string(),
            git_dir: format!("{repo}/.git"),
            last_seen: last_seen.to_string(),
            slot,
        };

        let ordered = order_registry_entries(&[
            entry("a_pinned", "C:/dev/a", "2026-12-20T10:00:00-08:00", Some(1)),
            entry("a_old", "C:/dev/a", "2026-12-21T10:00:00-08:00", None),
            entry("a_now", "C:/dev/a", "2026-12-22T10:10:00-08:00", None),
            entry("a_peer", "C:/dev/a", "2026-12-22T10:05:00-08:00", None),
            entry("b_now", "C:/dev/b", "2026-12-22T09:00:00-08:00", None),
        ]);

        let selected = select_display_sessions(&ordered);
        let ids: Vec<&str> = selected.iter().map(|e| e.session_id.as_str()).collect();
        assert_eq!(ids, vec!["a_pinned", "a_now", "a_peer", "b_now"]);
    }

    #[test]
    fn order_registry_entries_sorts_mixed_timezone_offsets_chronologically() {
        let mk = |sid: &str, time: &str| SessionEntry {
            session_id: sid.to_string(),
            harness: "claude".to_string(),
            repo: format!("C:/dev/{sid}"),
            git_dir: format!("C:/dev/{sid}/.git"),
            last_seen: time.to_string(),
            slot: None,
        };
        // 22:00-08:00 == 06:00Z, which is 1 hour NEWER than 05:00Z despite sorting lower as a string.
        let ordered = order_registry_entries(&[
            mk("utc_older", "2026-12-23T05:00:00Z"),
            mk("pst_newer", "2026-12-22T22:00:00-08:00"),
        ]);
        assert_eq!(ordered[0].session_id, "pst_newer");
        assert_eq!(ordered[1].session_id, "utc_older");
    }
}
