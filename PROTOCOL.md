# Promptseam Event Protocol (v1)

Harness-agnostic, append-only JSONL protocol for coding-agent supervision.
Any agent, editor plugin, shell wrapper, or human script can emit events without vendor lock-in.

## Storage

- **Per-worktree event log:** `<git-dir>/promptseam/events.jsonl`
  - Lives inside Git metadata (never dirties `git status`, requires no `.gitignore` entry).
  - Uses `git rev-parse --git-dir`, so each Git worktree gets its own isolated log.
- **Global session registry:** `~/.promptseam/sessions.json` (`%USERPROFILE%\.promptseam\sessions.json` on Windows; override with `PROMPTSEAM_HOME`)
  - Indexes active sessions across repos/worktrees (`v`, `sessions[{session_id, harness, repo, git_dir, last_seen, slot?}]`). The TUI displays up to 4 (pinned slots `1..=4` first, then most recent `last_seen`).

## Common Envelope

Every line in `events.jsonl` is one UTF-8 JSON object:

| Field | Type | Required | Description |
| :--- | :--- | :--- | :--- |
| `v` | `u32` | yes | Schema version (`1`) |
| `time` | `string` | yes | RFC 3339 timestamp with local offset (e.g. `2026-12-22T22:10:00-08:00`) |
| `kind` | `string` | yes | Event kind (see below) |
| `harness` | `string` | yes | Source tool (e.g. `claude`, `gemini`, `antigravity`, `cursor`, `opencode`, `manual`) |
| `session_id` | `string` | yes | Stable ID for the agent session |
| `repo` | `string` | yes | Working-tree root path |
| `slot` | `u8` (`1..=4`) | no | Optional quadrant pin |

Optional `git` snapshot object on state-bearing events:

```json
{ "head": "0f142ae...", "tree": "4b825dc..." }
```

- `head`: `HEAD` commit SHA (`null`/omitted on an unborn branch).
- `tree`: working-tree SHA from shadow `GIT_INDEX_FILE` + `git write-tree` (`null`/omitted if snapshot unavailable — rendered honestly as `not checked`).

## Event Kinds (5)

### 1. `session_start`
Announces a connected session before the first prompt.
```json
{"v":1,"time":"2026-12-22T22:00:00-08:00","kind":"session_start","harness":"claude","session_id":"s1","repo":"C:/dev/app","slot":1}
```

### 2. `prompt_start`
Recorded when the user submits a prompt, before the agent acts.
```json
{"v":1,"time":"2026-12-22T22:01:10-08:00","kind":"prompt_start","harness":"claude","session_id":"s1","repo":"C:/dev/app","prompt":"Add protocol parser","git":{"head":"0f142ae","tree":"4b825dc"}}
```

### 3. `prompt_end`
Recorded when the agent finishes its turn.
```json
{"v":1,"time":"2026-12-22T22:02:05-08:00","kind":"prompt_end","harness":"claude","session_id":"s1","repo":"C:/dev/app","git":{"head":"0f142ae","tree":"9c11a0f"}}
```

### 4. `check`
Recorded when a verification command (tests, linter, typecheck, build) finishes.
```json
{"v":1,"time":"2026-12-22T22:02:00-08:00","kind":"check","harness":"claude","session_id":"s1","repo":"C:/dev/app","cmd":"cargo test","passed":true,"git":{"head":"0f142ae","tree":"9c11a0f"}}
```

### 5. `attention`
Recorded when agent attention state changes (`working`, `waiting`, `idle`).
```json
{"v":1,"time":"2026-12-22T22:03:00-08:00","kind":"attention","harness":"claude","session_id":"s1","repo":"C:/dev/app","state":"waiting","reason":"Approve bash command"}
```

## Compatibility & Validation Rules

- `time` must be valid RFC 3339; `harness`, `session_id`, `repo`, `prompt` (`prompt_start`), and `cmd` (`check`) must be non-empty; `slot` if present must be `1..=4`.
- `repo` and `git_dir` paths are normalized to forward slashes with no trailing slash.
- Unknown JSON fields are ignored (forward-compatible).
- Corrupted or unsupported-version lines are never fatal: readers skip them and surface a count honestly (`N unreadable event line(s) skipped`).
- Hook adapters (`promptseam ingest`) always print `{}` and exit `0` on valid harness selection so they never block an agent session.
