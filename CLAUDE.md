# promptseam

A Rust terminal app (ratatui) about cognitive load, information efficiency, and trust while using coding agents.
Read `README.md` and `PROTOCOL.md` first — ground rules: information-efficient, calm, and honest about what was not checked.

- `src/main.rs` is the CLI dispatch, event loop, and keys; `src/ui.rs` is everything drawn.
- `src/protocol.rs` + `src/store.rs` + `src/emit.rs` implement the harness-agnostic v1 JSONL protocol and registry.
- `src/git.rs` + `src/chain.rs` implement zero-impact shadow snapshots, diffs, seams, overlap, and check freshness.
- `src/app.rs` holds multi-session state, `▸`/`▾` tree expansion, slot pinning, and lazy diff loading.
- `src/adapters/` holds pure native hook translators (`claude`, `gemini`, `antigravity`).
- Screens are tested with ratatui's `TestBackend` (color & `NO_COLOR`); keep them working in small windows and Strip mode (`height <= 8`).
- Before committing: `cargo fmt`, `cargo clippy --all-targets -- -D warnings`, `cargo test`.
- Commit right after reviewing a piece of work. Push only when Jon says so.
- Build output goes to D: (`.cargo/config.toml`, gitignored).
