//! Pure session chain engine: commits + timestamped prompts + seams + trust ledger.
//!
//! Zero filesystem or subprocess I/O here — all Git diffs are injected via a closure so
//! every invariant (seam verification, check freshness, settled-file overlap, shared dirs)
//! is deterministically unit-tested.

use std::collections::{BTreeMap, HashMap};

use crate::{
    git::{CommitInfo, EMPTY_TREE_SHA, FileStat, LiveRepoState},
    protocol::{AttentionState, Event, EventPayload, GitSnapshot},
};

/// Verification state of one check command against a target tree SHA.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CheckStatus {
    Passed,
    Failed,
    Stale { passed: bool },
    NotChecked,
}

impl CheckStatus {
    /// Single-character calm symbol (`✓`, `✗`, `~`, `?`).
    pub fn symbol(&self) -> &'static str {
        match self {
            Self::Passed => "✓",
            Self::Failed => "✗",
            Self::Stale { .. } => "~",
            Self::NotChecked => "?",
        }
    }
}

/// One recorded check command and its freshness relative to the current tree.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CheckRecord {
    pub time: String,
    pub cmd: String,
    pub status: CheckStatus,
}

/// Verification result for the gap between two consecutive prompts (or after the last prompt).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SeamStatus {
    Clean,
    Changed {
        from_tree: String,
        to_tree: String,
        files: Vec<FileStat>,
        head_moved: bool,
    },
    SharedDirAmbiguous,
    NotChecked(&'static str),
}

impl SeamStatus {
    pub fn symbol(&self) -> &'static str {
        match self {
            Self::Clean => "✓",
            Self::Changed { .. } => "!",
            Self::SharedDirAmbiguous => "~",
            Self::NotChecked(_) => "?",
        }
    }

    pub fn is_clean(&self) -> bool {
        matches!(self, Self::Clean)
    }
}

/// A file modified in active work that was already settled in an earlier session commit.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SettledOverlap {
    pub path: String,
    pub settled_sha: String,
    pub settled_subject: String,
}

/// One user prompt turn (`prompt_start` → optional `prompt_end`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PromptTurn {
    pub time_start: String,
    pub time_end: Option<String>,
    pub harness: String,
    pub prompt: String,
    pub git_before: Option<GitSnapshot>,
    pub git_after: Option<GitSnapshot>,
    pub seam_before: SeamStatus,
    pub files: Vec<FileStat>,
    pub checks: Vec<CheckRecord>,
    pub in_progress: bool,
}

/// One settled Git commit in the chain, with any session prompts that produced it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CommitLink {
    pub sha: String,
    pub short_sha: String,
    /// Parent commit SHA for exact unified diffing (`None` only on a true root commit).
    pub parent_sha: Option<String>,
    pub time: String,
    pub tree: String,
    pub subject: String,
    pub files: Vec<String>,
    pub prompts: Vec<PromptTurn>,
    pub checks: Vec<CheckRecord>,
    pub check_summary: CheckStatus,
}

/// Uncommitted work accumulating toward the next commit.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ActiveWork {
    /// Auto-derived from the first active prompt (zero extra typing).
    pub heading: Option<String>,
    pub prompts: Vec<PromptTurn>,
    pub live_seam: SeamStatus,
    pub uncommitted_files: Vec<FileStat>,
    pub overlaps: Vec<SettledOverlap>,
    pub checks: Vec<CheckRecord>,
    pub check_summary: CheckStatus,
}

impl ActiveWork {
    pub fn is_empty(&self) -> bool {
        self.prompts.is_empty() && self.uncommitted_files.is_empty()
    }
}

/// Non-Git metadata about the session being viewed.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct SessionMeta {
    pub harness: Option<String>,
    pub session_id: Option<String>,
    pub shared_dir: bool,
    pub skipped_event_lines: usize,
}

/// Complete, render-ready state for one session.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SessionChain {
    pub branch: Option<String>,
    pub live_tree: Option<String>,
    pub harness: Option<String>,
    pub session_id: Option<String>,
    pub connected: bool,
    pub shared_dir: bool,
    pub skipped_event_lines: usize,
    pub attention: AttentionState,
    pub attention_reason: Option<String>,
    pub safe_commit: Option<CommitInfo>,
    /// Chronological (oldest → newest) settled commits.
    pub commits: Vec<CommitLink>,
    pub active: ActiveWork,
    pub seam_summary: SeamSummary,
}

/// Aggregate seam health for strip/header glance.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SeamSummary {
    Clean,
    Changed(usize),
    SharedDir,
    NotChecked,
}

impl SeamSummary {
    pub fn symbol(self) -> &'static str {
        match self {
            Self::Clean => "✓",
            Self::Changed(_) => "!",
            Self::SharedDir => "~",
            Self::NotChecked => "?",
        }
    }
}

#[derive(Debug, Clone)]
struct RawCheck {
    time: String,
    cmd: String,
    passed: bool,
    head: Option<String>,
    tree: Option<String>,
}

#[derive(Debug, Clone)]
struct RawTurn {
    time_start: String,
    time_end: Option<String>,
    harness: String,
    prompt: String,
    git_before: Option<GitSnapshot>,
    git_after: Option<GitSnapshot>,
    raw_checks: Vec<RawCheck>,
    in_progress: bool,
}

struct ReplayOutput {
    turns: Vec<RawTurn>,
    loose_checks: Vec<RawCheck>,
    attention: AttentionState,
    attention_reason: Option<String>,
    inferred_harness: Option<String>,
}

/// Builds a `SessionChain` from recent commits (newest-first), ordered events, live repo state,
/// and a diff provider `(from_tree, to_tree) -> Vec<FileStat>`.
pub fn build_chain<F>(
    commits_newest_first: &[CommitInfo],
    events: &[Event],
    live: &LiveRepoState,
    meta: &SessionMeta,
    diff_fn: F,
) -> SessionChain
where
    F: Fn(&str, &str) -> Vec<FileStat>,
{
    let scoped: Vec<&Event> = match meta.session_id.as_deref() {
        Some(sid) => events.iter().filter(|e| e.session_id == sid).collect(),
        None => events.iter().collect(),
    };
    let connected = !scoped.is_empty();
    let safe_commit = commits_newest_first.first().cloned();
    let chrono_commits: Vec<&CommitInfo> = commits_newest_first.iter().rev().collect();
    let commit_index: HashMap<&str, usize> = chrono_commits
        .iter()
        .enumerate()
        .map(|(i, c)| (c.sha.as_str(), i))
        .collect();

    let replay = replay_events(&scoped);
    let turns = build_turns(&replay.turns, live, meta.shared_dir, &diff_fn);
    let (commit_links, settled_files, active_prompts, mut active_raw_checks) =
        partition_into_commits(&chrono_commits, &commit_index, turns, live.head.as_deref());
    active_raw_checks.extend(
        replay
            .loose_checks
            .into_iter()
            .filter(|c| c.head.is_none() || c.head.as_deref() == live.head.as_deref()),
    );

    let uncommitted_files = match live.tree.as_deref() {
        Some(live_tree) => {
            let base = safe_commit
                .as_ref()
                .map(|c| c.tree.as_str())
                .unwrap_or(EMPTY_TREE_SHA);
            diff_fn(base, live_tree)
        }
        None => Vec::new(),
    };

    let live_seam = compute_live_seam(&replay.turns, live, connected, meta.shared_dir, &diff_fn);
    let overlaps = find_overlaps(&uncommitted_files, &settled_files);
    let active_checks = evaluate_checks(&active_raw_checks, live.tree.as_deref());
    let active_check_summary = summarize_checks(&active_checks);
    let heading = active_prompts
        .first()
        .map(|p| first_line(&p.prompt))
        .or_else(|| (!uncommitted_files.is_empty()).then(|| "Uncommitted changes".to_string()));

    let active = ActiveWork {
        heading,
        prompts: active_prompts,
        live_seam,
        uncommitted_files,
        overlaps,
        checks: active_checks,
        check_summary: active_check_summary,
    };
    let seam_summary = summarize_seams(&commit_links, &active, connected);

    SessionChain {
        branch: live.branch.clone(),
        live_tree: live.tree.clone(),
        harness: meta.harness.clone().or(replay.inferred_harness),
        session_id: meta.session_id.clone(),
        connected,
        shared_dir: meta.shared_dir,
        skipped_event_lines: meta.skipped_event_lines,
        attention: replay.attention,
        attention_reason: replay.attention_reason,
        safe_commit,
        commits: commit_links,
        active,
        seam_summary,
    }
}

fn replay_events(events: &[&Event]) -> ReplayOutput {
    let mut turns: Vec<RawTurn> = Vec::new();
    let mut loose_checks: Vec<RawCheck> = Vec::new();
    let mut attention = AttentionState::Idle;
    let mut attention_reason: Option<String> = None;
    let mut inferred_harness: Option<String> = None;

    for event in events {
        inferred_harness = Some(event.harness.clone());
        match &event.payload {
            EventPayload::SessionStart => {}
            EventPayload::PromptStart { prompt, git } => {
                if let Some(prev) = turns.last_mut()
                    && prev.in_progress
                {
                    prev.in_progress = false;
                }
                turns.push(RawTurn {
                    time_start: event.time.clone(),
                    time_end: None,
                    harness: event.harness.clone(),
                    prompt: prompt.clone(),
                    git_before: git.clone(),
                    git_after: None,
                    raw_checks: Vec::new(),
                    in_progress: true,
                });
                attention = AttentionState::Working;
                attention_reason = None;
            }
            EventPayload::PromptEnd { git } => {
                if let Some(cur) = turns.last_mut()
                    && cur.in_progress
                {
                    cur.time_end = Some(event.time.clone());
                    cur.git_after = git.clone();
                    cur.in_progress = false;
                }
                attention = AttentionState::Idle;
                attention_reason = None;
            }
            EventPayload::Check { cmd, passed, git } => {
                let raw = RawCheck {
                    time: event.time.clone(),
                    cmd: cmd.clone(),
                    passed: *passed,
                    head: git.as_ref().and_then(|g| g.head.clone()),
                    tree: git.as_ref().and_then(|g| g.tree.clone()),
                };
                if let Some(cur) = turns.last_mut()
                    && check_belongs_to_turn(cur, &raw)
                {
                    if cur.in_progress && attention == AttentionState::Waiting {
                        attention = AttentionState::Working;
                        attention_reason = None;
                    }
                    cur.raw_checks.push(raw);
                } else {
                    loose_checks.push(raw);
                }
            }
            EventPayload::Attention { state, reason } => {
                attention = *state;
                attention_reason = reason.clone();
            }
        }
    }

    ReplayOutput {
        turns,
        loose_checks,
        attention,
        attention_reason,
        inferred_harness,
    }
}

/// Attaches a check to the latest turn if that turn is still running or shares the same HEAD.
/// Post-commit manual checks on a newer HEAD stay in `loose_checks` (Active).
fn check_belongs_to_turn(turn: &RawTurn, check: &RawCheck) -> bool {
    if turn.in_progress {
        return true;
    }
    let turn_head = turn
        .git_after
        .as_ref()
        .or(turn.git_before.as_ref())
        .and_then(|g| g.head.as_deref());
    match (turn_head, check.head.as_deref()) {
        (Some(th), Some(ch)) => th == ch,
        _ => true,
    }
}

fn build_turns<F>(
    raw_turns: &[RawTurn],
    live: &LiveRepoState,
    shared_dir: bool,
    diff_fn: &F,
) -> Vec<(PromptTurn, Vec<RawCheck>)>
where
    F: Fn(&str, &str) -> Vec<FileStat>,
{
    let mut out = Vec::with_capacity(raw_turns.len());
    for (idx, raw) in raw_turns.iter().enumerate() {
        let seam_before = if idx == 0 {
            SeamStatus::Clean
        } else {
            compute_seam(
                raw_turns[idx - 1].git_after.as_ref(),
                raw.git_before.as_ref(),
                shared_dir,
                diff_fn,
            )
        };

        let end_tree =
            raw.git_after
                .as_ref()
                .and_then(|g| g.tree.as_deref())
                .or(if raw.in_progress {
                    live.tree.as_deref()
                } else {
                    None
                });
        let start_tree = raw.git_before.as_ref().and_then(|g| g.tree.as_deref());
        let files = match (start_tree, end_tree) {
            (Some(a), Some(b)) => diff_fn(a, b),
            _ => Vec::new(),
        };

        let checks = evaluate_checks(&raw.raw_checks, end_tree);
        out.push((
            PromptTurn {
                time_start: raw.time_start.clone(),
                time_end: raw.time_end.clone(),
                harness: raw.harness.clone(),
                prompt: raw.prompt.clone(),
                git_before: raw.git_before.clone(),
                git_after: raw.git_after.clone(),
                seam_before,
                files,
                checks,
                in_progress: raw.in_progress,
            },
            raw.raw_checks.clone(),
        ));
    }
    out
}

type PartitionResult = (
    Vec<CommitLink>,
    BTreeMap<String, (String, String)>,
    Vec<PromptTurn>,
    Vec<RawCheck>,
);

fn partition_into_commits(
    chrono_commits: &[&CommitInfo],
    commit_index: &HashMap<&str, usize>,
    turns: Vec<(PromptTurn, Vec<RawCheck>)>,
    live_head: Option<&str>,
) -> PartitionResult {
    let mut commit_prompts: Vec<Vec<PromptTurn>> = vec![Vec::new(); chrono_commits.len()];
    let mut commit_raw_checks: Vec<Vec<RawCheck>> = vec![Vec::new(); chrono_commits.len()];
    let mut active_prompts: Vec<PromptTurn> = Vec::new();
    let mut active_raw_checks: Vec<RawCheck> = Vec::new();

    for (turn, rchecks) in turns {
        match classify_turn(&turn, live_head, chrono_commits, commit_index) {
            TurnBucket::Commit(target_idx) => {
                commit_prompts[target_idx].push(turn);
                commit_raw_checks[target_idx].extend(rchecks);
            }
            TurnBucket::Active => {
                active_prompts.push(turn);
                active_raw_checks.extend(rchecks);
            }
            TurnBucket::OffWindow => {}
        }
    }

    // Track the most recent session commit that settled each file path.
    let mut settled_files: BTreeMap<String, (String, String)> = BTreeMap::new();
    let mut commit_links = Vec::with_capacity(chrono_commits.len());
    for (i, c) in chrono_commits.iter().enumerate() {
        let checks = evaluate_checks(&commit_raw_checks[i], Some(c.tree.as_str()));
        let check_summary = summarize_checks(&checks);
        let prompts = std::mem::take(&mut commit_prompts[i]);

        if !prompts.is_empty() {
            for f in &c.files {
                settled_files.insert(f.clone(), (c.short_sha.clone(), c.subject.clone()));
            }
        }

        commit_links.push(CommitLink {
            sha: c.sha.clone(),
            short_sha: c.short_sha.clone(),
            parent_sha: c.parent_sha.clone(),
            time: c.time.clone(),
            tree: c.tree.clone(),
            subject: c.subject.clone(),
            files: c.files.clone(),
            prompts,
            checks,
            check_summary,
        });
    }

    (
        commit_links,
        settled_files,
        active_prompts,
        active_raw_checks,
    )
}

fn find_overlaps(
    uncommitted: &[FileStat],
    settled_files: &BTreeMap<String, (String, String)>,
) -> Vec<SettledOverlap> {
    uncommitted
        .iter()
        .filter_map(|f| {
            let (sha, subject) = settled_files.get(&f.path)?;
            Some(SettledOverlap {
                path: f.path.clone(),
                settled_sha: sha.clone(),
                settled_subject: subject.clone(),
            })
        })
        .collect()
}

enum TurnBucket {
    Commit(usize),
    Active,
    OffWindow,
}

/// Decides whether a turn's work landed in a loaded commit, remains active on `live_head`,
/// or belongs to historical/amended/other-branch commits outside the visible window.
fn classify_turn(
    turn: &PromptTurn,
    live_head: Option<&str>,
    chrono_commits: &[&CommitInfo],
    commit_index: &HashMap<&str, usize>,
) -> TurnBucket {
    if turn.in_progress {
        return TurnBucket::Active;
    }
    let before = turn.git_before.as_ref().and_then(|g| g.head.as_deref());
    let after = turn.git_after.as_ref().and_then(|g| g.head.as_deref());

    // Case 1: Commit was created during the turn itself (HEAD advanced from before -> after).
    if let Some(a) = after
        && before != Some(a)
    {
        if let Some(&idx) = commit_index.get(a) {
            return TurnBucket::Commit(idx);
        }
        if Some(a) != live_head {
            return TurnBucket::OffWindow;
        }
    }

    // Case 2: Turn ran on an unborn branch (no HEAD yet), and the initial commit later landed.
    if before.is_none() && after.is_none() {
        if let Some(first) = chrono_commits.first()
            && turn.git_after.as_ref().and_then(|g| g.tree.as_deref()) == Some(first.tree.as_str())
        {
            return TurnBucket::Commit(0);
        }
        return TurnBucket::Active;
    }

    // Case 3: Turn finished on an older HEAD; either the next commit superseded it or it's off-window.
    let Some(anchor) = after.or(before) else {
        return TurnBucket::Active;
    };
    if Some(anchor) == live_head {
        return TurnBucket::Active;
    }
    let Some(&anchor_idx) = commit_index.get(anchor) else {
        return TurnBucket::OffWindow;
    };
    let next_idx = anchor_idx + 1;
    if next_idx < chrono_commits.len() {
        TurnBucket::Commit(next_idx)
    } else {
        TurnBucket::Active
    }
}

fn compute_seam<F>(
    prev_after: Option<&GitSnapshot>,
    next_before: Option<&GitSnapshot>,
    shared_dir: bool,
    diff_fn: &F,
) -> SeamStatus
where
    F: Fn(&str, &str) -> Vec<FileStat>,
{
    let Some(from_tree) = prev_after.and_then(|g| g.tree.as_deref()) else {
        return SeamStatus::NotChecked("missing snapshot");
    };
    let Some(to_tree) = next_before.and_then(|g| g.tree.as_deref()) else {
        return SeamStatus::NotChecked("missing snapshot");
    };
    if from_tree == to_tree {
        return SeamStatus::Clean;
    }
    if shared_dir {
        return SeamStatus::SharedDirAmbiguous;
    }
    let head_moved =
        prev_after.and_then(|g| g.head.as_deref()) != next_before.and_then(|g| g.head.as_deref());
    let files = diff_fn(from_tree, to_tree);
    SeamStatus::Changed {
        from_tree: from_tree.to_string(),
        to_tree: to_tree.to_string(),
        files,
        head_moved,
    }
}

fn compute_live_seam<F>(
    raw_turns: &[RawTurn],
    live: &LiveRepoState,
    connected: bool,
    shared_dir: bool,
    diff_fn: &F,
) -> SeamStatus
where
    F: Fn(&str, &str) -> Vec<FileStat>,
{
    if !connected {
        return SeamStatus::NotChecked("hooks not connected");
    }
    let Some(last) = raw_turns.last() else {
        return SeamStatus::Clean;
    };
    if last.in_progress {
        return SeamStatus::Clean;
    }
    let live_snap = GitSnapshot {
        head: live.head.clone(),
        tree: live.tree.clone(),
    };
    compute_seam(
        last.git_after.as_ref(),
        Some(&live_snap),
        shared_dir,
        diff_fn,
    )
}

/// Evaluates each check conservatively against `target_tree`:
/// - Exact tree match → `Passed` / `Failed`
/// - Different or missing tree → `Stale { passed }` (never falsely claims `Passed`)
fn evaluate_checks(raw: &[RawCheck], target_tree: Option<&str>) -> Vec<CheckRecord> {
    raw.iter()
        .map(|c| {
            let status = match (c.tree.as_deref(), target_tree) {
                (Some(ct), Some(tt)) if ct == tt => {
                    if c.passed {
                        CheckStatus::Passed
                    } else {
                        CheckStatus::Failed
                    }
                }
                _ => CheckStatus::Stale { passed: c.passed },
            };
            CheckRecord {
                time: c.time.clone(),
                cmd: c.cmd.clone(),
                status,
            }
        })
        .collect()
}

/// Rolls up checks by most-recent result per unique command name.
/// Worst status wins: Failed > Stale > Passed; empty = NotChecked.
pub fn summarize_checks(checks: &[CheckRecord]) -> CheckStatus {
    if checks.is_empty() {
        return CheckStatus::NotChecked;
    }
    let mut latest_by_cmd: BTreeMap<&str, &CheckStatus> = BTreeMap::new();
    for check in checks {
        latest_by_cmd.insert(check.cmd.as_str(), &check.status);
    }
    let mut saw_stale: Option<bool> = None;
    let mut saw_not_checked = false;
    for status in latest_by_cmd.values() {
        match status {
            CheckStatus::Failed => return CheckStatus::Failed,
            CheckStatus::Stale { passed } => {
                saw_stale = Some(saw_stale.unwrap_or(true) && *passed);
            }
            CheckStatus::NotChecked => saw_not_checked = true,
            CheckStatus::Passed => {}
        }
    }
    if let Some(passed) = saw_stale {
        CheckStatus::Stale { passed }
    } else if saw_not_checked {
        CheckStatus::NotChecked
    } else {
        CheckStatus::Passed
    }
}

fn summarize_seams(commits: &[CommitLink], active: &ActiveWork, connected: bool) -> SeamSummary {
    if !connected {
        return SeamSummary::NotChecked;
    }
    let mut changed = 0usize;
    let mut saw_shared = false;
    let mut saw_unchecked = false;

    let all_seams = commits
        .iter()
        .flat_map(|c| c.prompts.iter().map(|p| &p.seam_before))
        .chain(active.prompts.iter().map(|p| &p.seam_before))
        .chain(std::iter::once(&active.live_seam));

    for seam in all_seams {
        match seam {
            SeamStatus::Clean => {}
            SeamStatus::Changed { .. } => changed += 1,
            SeamStatus::SharedDirAmbiguous => saw_shared = true,
            SeamStatus::NotChecked(_) => saw_unchecked = true,
        }
    }

    if changed > 0 {
        SeamSummary::Changed(changed)
    } else if saw_shared {
        SeamSummary::SharedDir
    } else if saw_unchecked {
        SeamSummary::NotChecked
    } else {
        SeamSummary::Clean
    }
}

fn first_line(text: &str) -> String {
    text.lines()
        .map(str::trim)
        .find(|l| !l.is_empty())
        .unwrap_or("")
        .to_string()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::protocol::PROTOCOL_VERSION;

    fn commit(
        sha: &str,
        parent: Option<&str>,
        tree: &str,
        subject: &str,
        files: &[&str],
    ) -> CommitInfo {
        CommitInfo {
            sha: sha.to_string(),
            short_sha: sha.chars().take(7).collect(),
            parent_sha: parent.map(ToString::to_string),
            time: "2026-12-22T21:35:00-08:00".to_string(),
            tree: tree.to_string(),
            subject: subject.to_string(),
            files: files.iter().map(|s| (*s).to_string()).collect(),
        }
    }

    fn ev(time: &str, payload: EventPayload) -> Event {
        Event {
            v: PROTOCOL_VERSION,
            time: time.to_string(),
            harness: "claude".to_string(),
            session_id: "s1".to_string(),
            repo: "C:/dev/promptseam".to_string(),
            slot: None,
            payload,
        }
    }

    fn snap(head: &str, tree: &str) -> Option<GitSnapshot> {
        Some(GitSnapshot {
            head: Some(head.to_string()),
            tree: Some(tree.to_string()),
        })
    }

    fn stat(path: &str) -> FileStat {
        FileStat {
            path: path.to_string(),
            added: 10,
            removed: 2,
            binary: false,
        }
    }

    #[test]
    fn zero_harness_mode_shows_commits_and_marks_seams_and_checks_unchecked() {
        let commits = vec![commit("c100000", None, "t1", "Start app", &["src/main.rs"])];
        let live = LiveRepoState {
            branch: Some("main".to_string()),
            head: Some("c100000".to_string()),
            tree: Some("t1".to_string()),
        };
        let chain = build_chain(&commits, &[], &live, &SessionMeta::default(), |_, _| {
            Vec::new()
        });

        assert!(!chain.connected);
        assert_eq!(chain.commits.len(), 1);
        assert_eq!(chain.seam_summary, SeamSummary::NotChecked);
        assert_eq!(chain.active.check_summary, CheckStatus::NotChecked);
        assert_eq!(
            chain.active.live_seam,
            SeamStatus::NotChecked("hooks not connected")
        );
    }

    #[test]
    fn seals_prompts_into_commit_detects_clean_and_changed_seams_and_overlap() {
        let commits_newest_first = vec![
            commit(
                "c200000",
                Some("c100000"),
                "t2",
                "Add parser",
                &["src/protocol.rs"],
            ),
            commit("c100000", None, "t1", "Initial", &["src/main.rs"]),
        ];

        let events = vec![
            ev("2026-12-22T21:30:00-08:00", EventPayload::SessionStart),
            ev(
                "2026-12-22T21:31:00-08:00",
                EventPayload::PromptStart {
                    prompt: "Build protocol parser".to_string(),
                    git: snap("c100000", "t1"),
                },
            ),
            ev(
                "2026-12-22T21:32:00-08:00",
                EventPayload::Check {
                    cmd: "cargo test".to_string(),
                    passed: true,
                    git: snap("c100000", "t2"),
                },
            ),
            ev(
                "2026-12-22T21:32:30-08:00",
                EventPayload::PromptEnd {
                    git: snap("c100000", "t2"),
                },
            ),
            ev(
                "2026-12-22T21:38:00-08:00",
                EventPayload::PromptStart {
                    prompt: "Tweak UI and parser".to_string(),
                    git: snap("c200000", "t2_gap"),
                },
            ),
            ev(
                "2026-12-22T21:39:00-08:00",
                EventPayload::Check {
                    cmd: "cargo test".to_string(),
                    passed: true,
                    git: snap("c200000", "t2_mid"),
                },
            ),
            ev(
                "2026-12-22T21:39:30-08:00",
                EventPayload::PromptEnd {
                    git: snap("c200000", "t3"),
                },
            ),
        ];

        let live = LiveRepoState {
            branch: Some("main".to_string()),
            head: Some("c200000".to_string()),
            tree: Some("t3".to_string()),
        };

        let chain = build_chain(
            &commits_newest_first,
            &events,
            &live,
            &SessionMeta::default(),
            |from, to| match (from, to) {
                ("t2", "t2_gap") => vec![stat("src/ui.rs")],
                ("t2", "t3") => vec![stat("src/protocol.rs"), stat("src/ui.rs")],
                ("t2_gap", "t3") => vec![stat("src/protocol.rs")],
                _ => Vec::new(),
            },
        );

        assert!(chain.connected);
        assert_eq!(chain.commits.len(), 2);

        let c2 = &chain.commits[1];
        assert_eq!(c2.sha, "c200000");
        assert_eq!(c2.parent_sha.as_deref(), Some("c100000"));
        assert_eq!(c2.prompts.len(), 1);
        assert_eq!(c2.check_summary, CheckStatus::Passed);

        assert_eq!(chain.active.prompts.len(), 1);
        assert_eq!(chain.active.heading.as_deref(), Some("Tweak UI and parser"));
        assert!(matches!(
            &chain.active.prompts[0].seam_before,
            SeamStatus::Changed { files, head_moved: true, .. }
            if files.len() == 1 && files[0].path == "src/ui.rs"
        ));
        assert_eq!(
            chain.active.check_summary,
            CheckStatus::Stale { passed: true }
        );
        assert_eq!(chain.active.live_seam, SeamStatus::Clean);
        assert_eq!(chain.seam_summary, SeamSummary::Changed(1));

        assert_eq!(chain.active.overlaps.len(), 1);
        assert_eq!(chain.active.overlaps[0].path, "src/protocol.rs");
        assert_eq!(chain.active.overlaps[0].settled_sha, "c200000");
    }

    #[test]
    fn shared_dir_marks_differing_seam_ambiguous_instead_of_false_alarm() {
        let commits = vec![commit("c100000", None, "t1", "Initial", &["a.rs"])];
        let events = vec![
            ev(
                "2026-12-22T21:30:00-08:00",
                EventPayload::PromptStart {
                    prompt: "First".to_string(),
                    git: snap("c100000", "t1"),
                },
            ),
            ev(
                "2026-12-22T21:31:00-08:00",
                EventPayload::PromptEnd {
                    git: snap("c100000", "t2"),
                },
            ),
            ev(
                "2026-12-22T21:32:00-08:00",
                EventPayload::PromptStart {
                    prompt: "Second".to_string(),
                    git: snap("c100000", "t_other_agent"),
                },
            ),
            ev(
                "2026-12-22T21:33:00-08:00",
                EventPayload::PromptEnd {
                    git: snap("c100000", "t3"),
                },
            ),
        ];
        let live = LiveRepoState {
            branch: Some("main".to_string()),
            head: Some("c100000".to_string()),
            tree: Some("t3".to_string()),
        };
        let meta = SessionMeta {
            shared_dir: true,
            ..SessionMeta::default()
        };

        let chain = build_chain(&commits, &events, &live, &meta, |_, _| vec![stat("x.rs")]);
        assert_eq!(
            chain.active.prompts[1].seam_before,
            SeamStatus::SharedDirAmbiguous
        );
        assert_eq!(chain.seam_summary, SeamSummary::SharedDir);
    }

    #[test]
    fn commit_created_cleanly_between_turns_is_a_clean_seam() {
        let commits_newest_first = vec![
            commit("c200000", Some("c100000"), "t2", "Commit 1", &["a.rs"]),
            commit("c100000", None, "t1", "Initial", &["init.rs"]),
        ];
        let events = vec![
            ev(
                "2026-12-22T21:30:00-08:00",
                EventPayload::PromptStart {
                    prompt: "Work 1".to_string(),
                    git: snap("c100000", "t1"),
                },
            ),
            ev(
                "2026-12-22T21:31:00-08:00",
                EventPayload::PromptEnd {
                    git: snap("c100000", "t2"),
                },
            ),
            ev(
                "2026-12-22T21:32:00-08:00",
                EventPayload::PromptStart {
                    prompt: "Work 2".to_string(),
                    git: snap("c200000", "t2"),
                },
            ),
            ev(
                "2026-12-22T21:33:00-08:00",
                EventPayload::PromptEnd {
                    git: snap("c200000", "t3"),
                },
            ),
        ];
        let live = LiveRepoState {
            branch: Some("main".to_string()),
            head: Some("c200000".to_string()),
            tree: Some("t3".to_string()),
        };
        let chain = build_chain(
            &commits_newest_first,
            &events,
            &live,
            &SessionMeta::default(),
            |_, _| Vec::new(),
        );
        assert_eq!(chain.active.prompts[0].seam_before, SeamStatus::Clean);
        assert_eq!(chain.seam_summary, SeamSummary::Clean);
    }

    #[test]
    fn detects_live_drift_after_last_prompt_and_dangling_crashed_turn() {
        let commits = vec![commit("c100000", None, "t1", "Initial", &["a.rs"])];
        let events = vec![
            ev(
                "2026-12-22T21:30:00-08:00",
                EventPayload::PromptStart {
                    prompt: "Interrupted turn".to_string(),
                    git: snap("c100000", "t1"),
                },
            ),
            ev(
                "2026-12-22T21:35:00-08:00",
                EventPayload::PromptStart {
                    prompt: "Resume work".to_string(),
                    git: snap("c100000", "t1"),
                },
            ),
            ev(
                "2026-12-22T21:36:00-08:00",
                EventPayload::PromptEnd {
                    git: snap("c100000", "t2"),
                },
            ),
        ];
        let live = LiveRepoState {
            branch: Some("main".to_string()),
            head: Some("c100000".to_string()),
            tree: Some("t2_live".to_string()),
        };

        let chain = build_chain(
            &commits,
            &events,
            &live,
            &SessionMeta::default(),
            |from, to| match (from, to) {
                ("t2", "t2_live") => vec![stat("src/drift.rs")],
                _ => Vec::new(),
            },
        );

        assert_eq!(chain.active.prompts.len(), 2);
        assert!(!chain.active.prompts[0].in_progress);
        assert_eq!(
            chain.active.prompts[1].seam_before,
            SeamStatus::NotChecked("missing snapshot")
        );
        assert!(matches!(
            &chain.active.live_seam,
            SeamStatus::Changed { files, .. } if files.len() == 1 && files[0].path == "src/drift.rs"
        ));
        assert_eq!(chain.seam_summary, SeamSummary::Changed(1));
    }

    #[test]
    fn filters_events_by_session_id_and_keeps_uncommitted_remainder_visible() {
        let commits_newest_first = vec![
            commit(
                "c200000",
                Some("c100000"),
                "t2",
                "Partial commit",
                &["a.rs"],
            ),
            commit("c100000", None, "t1", "Initial", &["init.rs"]),
        ];
        let mut other_session_ev = ev(
            "2026-12-22T21:32:00-08:00",
            EventPayload::PromptStart {
                prompt: "Other session prompt".to_string(),
                git: snap("c200000", "t2"),
            },
        );
        other_session_ev.session_id = "s2".to_string();

        let events = vec![
            ev(
                "2026-12-22T21:30:00-08:00",
                EventPayload::PromptStart {
                    prompt: "My prompt".to_string(),
                    git: snap("c100000", "t1"),
                },
            ),
            ev(
                "2026-12-22T21:31:00-08:00",
                EventPayload::PromptEnd {
                    git: snap("c100000", "t2_dirty"),
                },
            ),
            other_session_ev,
        ];
        let live = LiveRepoState {
            branch: Some("main".to_string()),
            head: Some("c200000".to_string()),
            tree: Some("t2_dirty".to_string()),
        };
        let meta = SessionMeta {
            session_id: Some("s1".to_string()),
            ..SessionMeta::default()
        };

        let chain = build_chain(&commits_newest_first, &events, &live, &meta, |from, to| {
            if from == "t2" && to == "t2_dirty" {
                vec![stat("leftover.rs")]
            } else {
                Vec::new()
            }
        });

        assert_eq!(chain.commits[1].prompts.len(), 1);
        assert!(chain.active.prompts.is_empty());
        assert_eq!(chain.active.uncommitted_files.len(), 1);
        assert_eq!(chain.active.uncommitted_files[0].path, "leftover.rs");
        assert_eq!(chain.active.heading.as_deref(), Some("Uncommitted changes"));
        assert!(!chain.active.is_empty());
    }

    #[test]
    fn unborn_branch_shows_uncommitted_files_against_empty_tree() {
        let live = LiveRepoState {
            branch: Some("main".to_string()),
            head: None,
            tree: Some("t_draft".to_string()),
        };
        let chain = build_chain(&[], &[], &live, &SessionMeta::default(), |from, to| {
            if from == EMPTY_TREE_SHA && to == "t_draft" {
                vec![stat("draft.rs")]
            } else {
                Vec::new()
            }
        });
        assert_eq!(chain.active.uncommitted_files.len(), 1);
        assert_eq!(chain.active.uncommitted_files[0].path, "draft.rs");
        assert_eq!(chain.active.heading.as_deref(), Some("Uncommitted changes"));
    }

    #[test]
    fn post_commit_check_on_new_head_attaches_to_active_not_sealed_commit() {
        let commits_newest_first = vec![
            commit("c200000", Some("c100000"), "t2", "Settled", &["a.rs"]),
            commit("c100000", None, "t1", "Initial", &["init.rs"]),
        ];
        let events = vec![
            ev(
                "2026-12-22T21:30:00-08:00",
                EventPayload::PromptStart {
                    prompt: "First".to_string(),
                    git: snap("c100000", "t1"),
                },
            ),
            ev(
                "2026-12-22T21:31:00-08:00",
                EventPayload::PromptEnd {
                    git: snap("c100000", "t2"),
                },
            ),
            // User committed c2, edited a file to t3, and ran cargo test manually on c2!
            ev(
                "2026-12-22T21:35:00-08:00",
                EventPayload::Check {
                    cmd: "cargo test".to_string(),
                    passed: true,
                    git: snap("c200000", "t3"),
                },
            ),
        ];
        let live = LiveRepoState {
            branch: Some("main".to_string()),
            head: Some("c200000".to_string()),
            tree: Some("t3".to_string()),
        };

        let chain = build_chain(
            &commits_newest_first,
            &events,
            &live,
            &SessionMeta::default(),
            |_, _| Vec::new(),
        );
        // Sealed commit c2 stays NotChecked (no test ran before commit); Active gets Passed!
        assert_eq!(chain.commits[1].check_summary, CheckStatus::NotChecked);
        assert_eq!(chain.active.check_summary, CheckStatus::Passed);
    }

    #[test]
    fn off_window_and_other_branch_turns_do_not_leak_into_active() {
        // Only c20 is in the loaded window; c01 (older) and c_other (amended/other branch) are not.
        let commits_newest_first = vec![commit(
            "c200000",
            Some("c190000"),
            "t20",
            "Latest",
            &["a.rs"],
        )];
        let events = vec![
            // Historical turn from 20 commits ago (HEAD advanced c00 -> c01, outside window).
            ev(
                "2026-12-22T10:00:00-08:00",
                EventPayload::PromptStart {
                    prompt: "Old off-window prompt".to_string(),
                    git: snap("c000000", "t00"),
                },
            ),
            ev(
                "2026-12-22T10:01:00-08:00",
                EventPayload::Check {
                    cmd: "cargo test".to_string(),
                    passed: true,
                    git: snap("c010000", "t01"),
                },
            ),
            ev(
                "2026-12-22T10:02:00-08:00",
                EventPayload::PromptEnd {
                    git: snap("c010000", "t01"),
                },
            ),
            // Turn on an amended/other-branch HEAD that is not live_head and not in commit_index.
            ev(
                "2026-12-22T11:00:00-08:00",
                EventPayload::PromptStart {
                    prompt: "Other branch prompt".to_string(),
                    git: snap("c_other", "t_other1"),
                },
            ),
            ev(
                "2026-12-22T11:01:00-08:00",
                EventPayload::PromptEnd {
                    git: snap("c_other", "t_other2"),
                },
            ),
            // Loose check on an old HEAD must also not poison active checks.
            ev(
                "2026-12-22T11:05:00-08:00",
                EventPayload::Check {
                    cmd: "cargo clippy".to_string(),
                    passed: false,
                    git: snap("c_old", "t_old"),
                },
            ),
        ];
        let live = LiveRepoState {
            branch: Some("main".to_string()),
            head: Some("c200000".to_string()),
            tree: Some("t20".to_string()),
        };

        let chain = build_chain(
            &commits_newest_first,
            &events,
            &live,
            &SessionMeta::default(),
            |_, _| Vec::new(),
        );
        assert!(chain.active.prompts.is_empty());
        assert!(chain.active.checks.is_empty());
        assert_eq!(chain.active.check_summary, CheckStatus::NotChecked);
    }

    #[test]
    fn summarize_checks_preserves_worst_status_independent_of_command_order() {
        let stale_fail_then_pass = vec![
            CheckRecord {
                time: "2026-12-22T21:00:00-08:00".to_string(),
                cmd: "a_lint".to_string(),
                status: CheckStatus::Stale { passed: false },
            },
            CheckRecord {
                time: "2026-12-22T21:01:00-08:00".to_string(),
                cmd: "z_test".to_string(),
                status: CheckStatus::Stale { passed: true },
            },
        ];
        assert_eq!(
            summarize_checks(&stale_fail_then_pass),
            CheckStatus::Stale { passed: false }
        );

        let unchecked_and_failed = vec![
            CheckRecord {
                time: "2026-12-22T21:00:00-08:00".to_string(),
                cmd: "a_check".to_string(),
                status: CheckStatus::NotChecked,
            },
            CheckRecord {
                time: "2026-12-22T21:01:00-08:00".to_string(),
                cmd: "z_test".to_string(),
                status: CheckStatus::Failed,
            },
        ];
        assert_eq!(summarize_checks(&unchecked_and_failed), CheckStatus::Failed);
    }
}
