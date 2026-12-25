# Adding a Coding Harness Adapter

`promptseam` keeps its core and TUI 100% vendor-agnostic. Any tool can integrate in two ways:

## Option 1: Zero-Code Integration (`promptseam emit`)

Call `promptseam emit` from any hook, plugin (e.g. OpenCode TypeScript plugin, Cursor `.cursor/hooks.json`, shell wrapper), or script. `promptseam` automatically stamps local wall-clock `time`, resolves the Git worktree, captures shadow working-tree snapshots, and updates `~/.promptseam/sessions.json`.

```bash
promptseam emit session-start --harness opencode --session "$SESSION_ID"
promptseam emit prompt-start  --harness opencode --session "$SESSION_ID" --prompt "$PROMPT"
promptseam emit check         --harness opencode --session "$SESSION_ID" --cmd "cargo test" --exit 0
promptseam emit prompt-end    --harness opencode --session "$SESSION_ID"
promptseam emit attention     --harness opencode --session "$SESSION_ID" --state waiting --reason "Approve edit"
```

Or pipe a raw v1 JSONL event (see [PROTOCOL.md](../PROTOCOL.md)) into `promptseam emit --json`.

Set `PROMPTSEAM_SLOT=1..4` in a pane's environment to auto-pin that session to a quadrant.

## Option 2: Built-In `promptseam ingest <harness>` Adapter (~40 lines)

Built-in adapters are pure JSON-in → `Option<TranslatedEvent>`-out translators with zero I/O. See [src/adapters/claude.rs](../src/adapters/claude.rs) and [src/adapters/gemini.rs](../src/adapters/gemini.rs) as templates.

### Steps
1. Create `src/adapters/<tool>.rs` implementing:
   ```rust
   pub fn translate(
       event_hint: Option<&str>,
       raw_json: &str,
   ) -> Result<Option<TranslatedEvent>, String>
   ```
2. Reuse shared helpers from `crate::adapters`:
   - `parse_hook_envelope(event_hint, raw_json, "<tool>-default")`
   - `check_payload(command, failed)` — records a pass only when the command line's exit 0 proves the check succeeded, so `cargo test | tail` or `cargo test; echo done` is not logged as passed. Neither is a command with shell syntax it does not follow, such as `( )`, `$( )` or a heredoc, or a flag that checks nothing, such as `--no-run`
   - `response_indicates_failure(&val)`
3. Register the module and dispatch arm in `src/adapters/mod.rs` (`run_ingest` + `run_setup`), and list the harness in `USAGE` (`src/emit.rs`).
4. Add unit tests with real hook JSON fixtures and run:
   ```bash
   cargo fmt --check
   cargo clippy --all-targets -- -D warnings
   cargo test
   ```

### Adapter Invariants
- **Fail-open:** `promptseam ingest` must always print `{}` and exit `0` on valid harness selection so a malformed payload or non-Git directory never blocks the user's agent.
- **No direct Git I/O in `translate()`:** Return `git: None` on `PromptStart`, `PromptEnd`, and `Check`; `persist_translated` attaches the zero-impact shadow snapshot automatically.
- **Return `Ok(None)` for noisy/irrelevant hooks** (such as read-only file lookups).
