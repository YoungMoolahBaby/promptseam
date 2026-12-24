//! Git plumbing: repo discovery, commit history, zero-impact shadow snapshots, and diffs.
//!
//! Snapshots use a temporary `GIT_INDEX_FILE` + `git write-tree` so `.git/index`,
//! `git status`, `git stash`, and `HEAD` are never modified.

use std::{
    fs,
    path::{Path, PathBuf},
    process::Command,
    sync::atomic::{AtomicU64, Ordering},
};

use crate::protocol::GitSnapshot;

/// Standard Git SHA-1 of the empty tree (used for root-commit diffs).
pub const EMPTY_TREE_SHA: &str = "4b825dc642cb6eb9a060e54bf8d69288fbee4904";

static SNAPSHOT_SEQ: AtomicU64 = AtomicU64::new(0);

/// Resolved working-tree root and per-worktree Git metadata directory.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RepoPaths {
    pub root: PathBuf,
    pub git_dir: PathBuf,
}

/// One commit from `git log`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CommitInfo {
    pub sha: String,
    pub short_sha: String,
    pub parent_sha: Option<String>,
    pub time: String,
    pub tree: String,
    pub subject: String,
    pub files: Vec<String>,
}

/// Per-file diff line counts between two Git trees or commits.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FileStat {
    pub path: String,
    pub added: usize,
    pub removed: usize,
    pub binary: bool,
}

/// Live Git state of a repository/worktree at inspection time.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct LiveRepoState {
    pub branch: Option<String>,
    pub head: Option<String>,
    pub tree: Option<String>,
}

/// Discovers the working-tree root and per-worktree `--git-dir` for `dir`.
pub fn discover_repo(dir: &Path) -> Option<RepoPaths> {
    let root = PathBuf::from(rev_parse(dir, "--show-toplevel")?);
    let git_dir = resolve_git_dir(dir)?;
    Some(RepoPaths { root, git_dir })
}

/// Resolves `--git-dir` for `dir` (absolute path; works in worktrees).
pub fn resolve_git_dir(dir: &Path) -> Option<PathBuf> {
    let raw = PathBuf::from(rev_parse(dir, "--git-dir")?);
    Some(if raw.is_absolute() {
        raw
    } else {
        dir.join(raw)
    })
}

/// Current branch name, or `detached@<short>` if HEAD is detached.
pub fn current_branch(repo: &Path) -> Option<String> {
    if let Some(branch) = git_stdout(repo, &["symbolic-ref", "--short", "HEAD"]) {
        return Some(branch);
    }
    let short = git_stdout(repo, &["rev-parse", "--short", "HEAD"])?;
    Some(format!("detached@{short}"))
}

/// Full `HEAD` commit SHA, or `None` on an unborn branch.
pub fn head_sha(repo: &Path) -> Option<String> {
    git_stdout(repo, &["rev-parse", "--verify", "--quiet", "HEAD"])
}

/// Captures `HEAD` and the full working-tree SHA without modifying `.git/index` or `git status`.
/// Returns `tree: None` honestly if any Git step fails.
pub fn snapshot_working_tree(repo: &Path, git_dir: &Path) -> GitSnapshot {
    let head = head_sha(repo);
    let tree = write_shadow_tree(repo, git_dir, head.is_some());
    GitSnapshot { head, tree }
}

/// Captures current branch, `HEAD`, and live working-tree snapshot.
pub fn live_state(repo: &Path, git_dir: &Path) -> LiveRepoState {
    let snap = snapshot_working_tree(repo, git_dir);
    LiveRepoState {
        branch: current_branch(repo),
        head: snap.head,
        tree: snap.tree,
    }
}

/// Reads up to `limit` recent commits from `HEAD` (newest first) in a single `git log` call.
/// Returns an empty vector on unborn branches or non-Git dirs.
pub fn recent_commits(repo: &Path, limit: usize) -> Vec<CommitInfo> {
    if limit == 0 {
        return Vec::new();
    }
    let limit_s = limit.to_string();
    let Some(out) = git_stdout(
        repo,
        &[
            "-c",
            "core.quotepath=false",
            "log",
            "-n",
            &limit_s,
            "--name-only",
            "--format=\x1e%H\x1f%h\x1f%P\x1f%cI\x1f%T\x1f%s",
        ],
    ) else {
        return Vec::new();
    };
    parse_log_with_files(&out)
}

/// Parses `git log --name-only --format=\x1e%H\x1f%h\x1f%P\x1f%cI\x1f%T\x1f%s` output.
pub fn parse_log_with_files(output: &str) -> Vec<CommitInfo> {
    output
        .split('\x1e')
        .filter(|rec| !rec.trim().is_empty())
        .filter_map(|rec| {
            let mut lines = rec.lines();
            let header = lines.next()?;
            let mut parts = header.splitn(6, '\x1f');
            let sha = parts.next()?.to_string();
            let short_sha = parts.next()?.to_string();
            let parent_sha = parts
                .next()?
                .split_whitespace()
                .next()
                .map(ToString::to_string);
            let time = parts.next()?.to_string();
            let tree = parts.next()?.to_string();
            let subject = parts.next()?.to_string();
            let files = lines
                .map(str::trim)
                .filter(|l| !l.is_empty())
                .map(ToString::to_string)
                .collect();
            Some(CommitInfo {
                sha,
                short_sha,
                parent_sha,
                time,
                tree,
                subject,
                files,
            })
        })
        .collect()
}

/// Computes per-file added/removed line counts between two tree or commit SHAs.
pub fn diff_numstat(repo: &Path, from_tree: &str, to_tree: &str) -> Vec<FileStat> {
    if from_tree == to_tree {
        return Vec::new();
    }
    let Some(out) = git_stdout(
        repo,
        &[
            "-c",
            "core.quotepath=false",
            "diff-tree",
            "-r",
            "--numstat",
            from_tree,
            to_tree,
        ],
    ) else {
        return Vec::new();
    };
    parse_numstat(&out)
}

/// Computes unified diff text between two tree or commit SHAs (optionally filtered to one file).
pub fn diff_unified(
    repo: &Path,
    from_tree: &str,
    to_tree: &str,
    file_path: Option<&str>,
) -> Option<String> {
    if from_tree == to_tree {
        return Some(String::new());
    }
    let mut args = vec![
        "-c",
        "core.quotepath=false",
        "diff-tree",
        "-p",
        "--unified=3",
        from_tree,
        to_tree,
    ];
    if let Some(path) = file_path {
        args.push("--");
        args.push(path);
    }
    let out = Command::new("git")
        .env("GIT_OPTIONAL_LOCKS", "0")
        .arg("-C")
        .arg(repo)
        .args(&args)
        .output()
        .ok()?;
    if !out.status.success() {
        return None;
    }
    Some(String::from_utf8_lossy(&out.stdout).into_owned())
}

/// Parses `git diff-tree --numstat` output lines.
pub fn parse_numstat(output: &str) -> Vec<FileStat> {
    output
        .lines()
        .filter_map(|line| {
            let mut parts = line.splitn(3, '\t');
            let added_s = parts.next()?;
            let removed_s = parts.next()?;
            let path = parts.next()?.trim();
            if path.is_empty() {
                return None;
            }
            if added_s == "-" || removed_s == "-" {
                Some(FileStat {
                    path: path.to_string(),
                    added: 0,
                    removed: 0,
                    binary: true,
                })
            } else {
                Some(FileStat {
                    path: path.to_string(),
                    added: added_s.parse().ok()?,
                    removed: removed_s.parse().ok()?,
                    binary: false,
                })
            }
        })
        .collect()
}

struct TempFileGuard(PathBuf);

impl Drop for TempFileGuard {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.0);
    }
}

fn write_shadow_tree(repo: &Path, git_dir: &Path, has_head: bool) -> Option<String> {
    let scratch_dir = git_dir.join("promptseam");
    fs::create_dir_all(&scratch_dir).ok()?;
    let seq = SNAPSHOT_SEQ.fetch_add(1, Ordering::Relaxed);
    let tmp_path = scratch_dir.join(format!("tmp-index-{}-{seq}", std::process::id()));
    let _guard = TempFileGuard(tmp_path.clone());

    if has_head && !run_git_with_index(repo, &tmp_path, &["read-tree", "HEAD"]) {
        return None;
    }
    if !run_git_with_index(repo, &tmp_path, &["add", "-A"]) {
        return None;
    }
    let out = Command::new("git")
        .env("GIT_OPTIONAL_LOCKS", "0")
        .arg("-C")
        .arg(repo)
        .env("GIT_INDEX_FILE", &tmp_path)
        .arg("write-tree")
        .output()
        .ok()?;
    if !out.status.success() {
        return None;
    }
    let sha = String::from_utf8(out.stdout).ok()?;
    let trimmed = sha.trim();
    (!trimmed.is_empty()).then(|| trimmed.to_string())
}

fn run_git_with_index(repo: &Path, index_path: &Path, args: &[&str]) -> bool {
    Command::new("git")
        .env("GIT_OPTIONAL_LOCKS", "0")
        .arg("-C")
        .arg(repo)
        .env("GIT_INDEX_FILE", index_path)
        .args(args)
        .output()
        .is_ok_and(|o| o.status.success())
}

fn rev_parse(dir: &Path, flag: &str) -> Option<String> {
    git_stdout(dir, &["rev-parse", flag])
}

fn git_stdout(dir: &Path, args: &[&str]) -> Option<String> {
    let out = Command::new("git")
        .env("GIT_OPTIONAL_LOCKS", "0")
        .arg("-C")
        .arg(dir)
        .args(args)
        .output()
        .ok()?;
    if !out.status.success() {
        return None;
    }
    let text = String::from_utf8(out.stdout).ok()?;
    let trimmed = text.trim();
    (!trimmed.is_empty()).then(|| trimmed.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    static TEST_SEQ: AtomicU64 = AtomicU64::new(0);

    fn temp_repo(name: &str) -> PathBuf {
        let id = TEST_SEQ.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!(
            "promptseam-git-test-{}-{}-{}",
            name,
            std::process::id(),
            id
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let run = |args: &[&str]| {
            let out = Command::new("git")
                .arg("-C")
                .arg(&dir)
                .args(args)
                .output()
                .unwrap();
            assert!(
                out.status.success(),
                "git {:?} failed: {}",
                args,
                String::from_utf8_lossy(&out.stderr)
            );
        };
        run(&["init", "-b", "main"]);
        run(&["config", "user.name", "Test User"]);
        run(&["config", "user.email", "test@example.com"]);
        dir
    }

    #[test]
    fn parses_numstat_including_binary_files() {
        let raw = "12\t3\tsrc/ui.rs\n-\t-\tassets/logo.png\n5\t0\tsrc/git.rs\n";
        let stats = parse_numstat(raw);
        assert_eq!(
            stats,
            vec![
                FileStat {
                    path: "src/ui.rs".to_string(),
                    added: 12,
                    removed: 3,
                    binary: false,
                },
                FileStat {
                    path: "assets/logo.png".to_string(),
                    added: 0,
                    removed: 0,
                    binary: true,
                },
                FileStat {
                    path: "src/git.rs".to_string(),
                    added: 5,
                    removed: 0,
                    binary: false,
                },
            ]
        );
    }

    #[test]
    fn shadow_snapshot_tracks_edits_without_touching_real_index() {
        let repo = temp_repo("shadow");
        fs::write(repo.join("a.txt"), "hello\n").unwrap();
        assert!(
            Command::new("git")
                .arg("-C")
                .arg(&repo)
                .args(["add", "a.txt"])
                .output()
                .unwrap()
                .status
                .success()
        );
        assert!(
            Command::new("git")
                .arg("-C")
                .arg(&repo)
                .args(["commit", "-m", "Initial commit"])
                .output()
                .unwrap()
                .status
                .success()
        );

        let paths = discover_repo(&repo).unwrap();
        assert_eq!(current_branch(&repo).as_deref(), Some("main"));

        let s1 = snapshot_working_tree(&repo, &paths.git_dir);
        assert!(s1.head.is_some());
        let t1 = s1.tree.clone().unwrap();

        // Modify tracked file + add untracked file without staging either.
        fs::write(repo.join("a.txt"), "hello\nworld\n").unwrap();
        fs::write(repo.join("b.txt"), "new file\n").unwrap();

        let s2 = snapshot_working_tree(&repo, &paths.git_dir);
        let t2 = s2.tree.clone().unwrap();
        assert_ne!(t1, t2);

        // Real git index must remain untouched (nothing staged!).
        let staged = git_stdout(&repo, &["diff", "--cached", "--name-only"]);
        assert_eq!(staged, None);

        // Exact numstat and unified diff work between shadow trees.
        let stats = diff_numstat(&repo, &t1, &t2);
        assert_eq!(stats.len(), 2);
        assert!(stats.iter().any(|f| f.path == "a.txt" && f.added == 1));
        assert!(stats.iter().any(|f| f.path == "b.txt" && f.added == 1));

        let diff = diff_unified(&repo, &t1, &t2, Some("a.txt")).unwrap();
        assert!(diff.contains("+world"));

        // Recent commits include files and RFC 3339 timestamps.
        let commits = recent_commits(&repo, 5);
        assert_eq!(commits.len(), 1);
        assert_eq!(commits[0].subject, "Initial commit");
        assert_eq!(commits[0].files, vec!["a.txt".to_string()]);
        assert!(crate::protocol::short_clock(&commits[0].time).is_some());

        // No temporary index files left behind.
        let leftover: Vec<_> = fs::read_dir(paths.git_dir.join("promptseam"))
            .unwrap()
            .filter_map(Result::ok)
            .filter(|e| e.file_name().to_string_lossy().starts_with("tmp-index-"))
            .collect();
        assert!(leftover.is_empty());

        let _ = fs::remove_dir_all(&repo);
    }

    #[test]
    fn handles_unborn_branch_honestly() {
        let repo = temp_repo("unborn");
        let paths = discover_repo(&repo).unwrap();
        fs::write(repo.join("draft.txt"), "wip\n").unwrap();

        let snap = snapshot_working_tree(&repo, &paths.git_dir);
        assert_eq!(snap.head, None);
        assert!(snap.tree.is_some());
        assert!(recent_commits(&repo, 5).is_empty());

        let _ = fs::remove_dir_all(&repo);
    }
}
