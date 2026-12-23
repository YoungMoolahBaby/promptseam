# clearhead

A Rust terminal app (ratatui) about cognitive load and trust while using coding agents.
Read `README.md` first, above all the ground rules: calm, and honest about what was not checked.

- `src/main.rs` is the loop and the keys, `src/ui.rs` is everything drawn.
- Screens are tested with ratatui's `TestBackend`; keep them working in small windows.
- Before committing: `cargo fmt`, `cargo clippy --all-targets -- -D warnings`, `cargo test`.
- Commit right after reviewing a piece of work. Push only when Jon says so.
- Build output goes to D: (`.cargo/config.toml`, gitignored).
