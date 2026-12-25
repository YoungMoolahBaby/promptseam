# promptseam

A calm, harness-agnostic terminal companion for coding agents. Built to keep cognitive load low, eliminate scrollback re-checking, and make trust explicit across up to 4 concurrent sessions.

## Ground Rules

- **Information-efficient:** Maximum signal per cell; verified invariants stay quiet, anomalies stand out.
- **Calm:** Zero spinners, zero ticking timers, zero focus hijacking. Static local wall-clock timestamps (`21:38`).
- **Honest:** `"not checked"` is always shown as `"not checked"`, never as `"fine"`.

## What It Tracks

- **Commits + Timestamped Prompts:** Settled commits fold to 1 line; active prompts stay visible with verbatim text and wall-clock timestamps. Uniform `▸`/`▾` dropdowns expand Commits → Prompts/Gaps → Files → Inline Diff.
- **Between-Prompt Seam Verification:** Zero-impact Git shadow snapshots (`GIT_INDEX_FILE` + `git write-tree`) before and after every prompt prove whether anything changed outside a prompt — without touching `.git/index`, `git status`, or `git stash`.
- **Fresh vs. Stale Checks:** Observed verification commands (`cargo test`, `pytest`, `npm test`, `go test`, …) are bound to the working-tree SHA: `✓ passed` · `✗ failed` · `~ stale` (edited after run) · `? not checked`. A pass is recorded only when the command line's exit code proves it: `cargo test | tail` exits 0 even when tests fail, so it is not logged as passed. Neither is a run with a flag that checks nothing, such as `--help` or `--no-run`.
- **Multi-Session (up to 4):** One `promptseam` window tracks up to 4 sessions across repos/worktrees via `~/.promptseam/sessions.json` (`%USERPROFILE%\.promptseam\sessions.json` on Windows; override with `PROMPTSEAM_HOME`), with `[`/`]` quadrant slot pinning (or `PROMPTSEAM_SLOT=1..4`).

## Quick Start

```bash
cargo install promptseam   # or from source: cargo install --path .
promptseam                 # works immediately in any Git repo (Git-only mode)
```

Connect your coding agent (prints copy-pasteable hook configs without editing dotfiles):

```bash
promptseam setup claude       # Claude Code (.claude/settings.json)
promptseam setup gemini       # Gemini CLI (.gemini/settings.json)
promptseam setup antigravity  # Antigravity CLI (~/.gemini/config/hooks.json)
promptseam setup generic      # Any other harness via `promptseam emit`
```

## Layouts & Keys

- **Strip mode (`height ≤ 8`):** 1 row per session (`[1]`–`[4]`), sized to sit above or below a 2×2 terminal grid.
- **Full mode (`height > 8`):** Orientation + session bar, collapsible Chain tree, **Needs you**, and **Can you trust it?** (adapts to wide and narrow split panes).
- **Inline Diff (`d` or `Enter` on a file/gap):** Scrollable unified diff for any commit, prompt, file, or between-prompt gap.

| Key | Action |
| :--- | :--- |
| `1`–`4` | Switch session |
| `[` / `]` | Pin/move session slot left/right |
| `↑`/`↓` (`k`/`j`), `PgUp`/`PgDn` | Move selection / scroll diff (or switch sessions in Strip mode) |
| `Enter` / `→` (`l`) / `←` (`h`) | Expand / collapse `▸`/`▾` layers (or jump to parent) |
| `d` | Toggle inline diff |
| `r` | Manual refresh (also auto-refreshes quietly when events or branch refs change) |
| `Esc` / `q` / `Ctrl+C` | Close diff / quit |

## Accessibility

- Uses ANSI theme colors paired with distinct symbols (`✓` `✗` `~` `!` `?`) and plain text (colorblind-safe).
- Honors `NO_COLOR` automatically.
- High-contrast selection without faint `DIM + REVERSED` combinations.

## Open Protocol & Custom Harnesses

`promptseam` is vendor-agnostic by design:

- [PROTOCOL.md](PROTOCOL.md) — 5-event JSONL v1 specification (`session_start`, `prompt_start`, `prompt_end`, `check`, `attention`).
- [docs/adapters.md](docs/adapters.md) — plugging in Cursor, OpenCode, Codex, Aider, or any custom tool.

## License

MIT or Apache-2.0, at your option.
