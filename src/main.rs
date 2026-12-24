//! promptseam: a calm screen to keep beside your coding agents.

use std::{process::ExitCode, time::Duration};

use promptseam::{adapters, app::App, emit, store, ui};
use ratatui::crossterm::event::{self, Event, KeyCode, KeyEvent, KeyEventKind, KeyModifiers};

/// Quiet disk-check cadence when idle. Nothing moves unless a file actually changed on disk.
const POLL_INTERVAL: Duration = Duration::from_millis(1000);

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    if let Some(cmd) = args.first().map(String::as_str) {
        match cmd {
            "emit" => {
                return match emit::run_emit(&args[1..]) {
                    Ok(()) => ExitCode::SUCCESS,
                    Err(err) => {
                        eprintln!("promptseam emit: {err}");
                        ExitCode::FAILURE
                    }
                };
            }
            "ingest" => {
                return match adapters::run_ingest(&args[1..]) {
                    Ok(()) => ExitCode::SUCCESS,
                    Err(err) => {
                        eprintln!("promptseam ingest: {err}");
                        ExitCode::FAILURE
                    }
                };
            }
            "setup" => {
                return match adapters::run_setup(&args[1..]) {
                    Ok(()) => ExitCode::SUCCESS,
                    Err(err) => {
                        eprintln!("promptseam setup: {err}");
                        ExitCode::FAILURE
                    }
                };
            }
            "-h" | "--help" | "help" => {
                print!("{}", emit::USAGE);
                return ExitCode::SUCCESS;
            }
            "-V" | "--version" | "version" => {
                println!("promptseam {}", env!("CARGO_PKG_VERSION"));
                return ExitCode::SUCCESS;
            }
            other => {
                eprintln!("promptseam: unknown command '{other}'\n\n{}", emit::USAGE);
                return ExitCode::FAILURE;
            }
        }
    }

    match run_tui() {
        Ok(()) => ExitCode::SUCCESS,
        Err(err) => {
            eprintln!("promptseam: {err}");
            ExitCode::FAILURE
        }
    }
}

fn run_tui() -> std::io::Result<()> {
    let cwd = std::env::current_dir()?;
    let mut app = App::load(cwd, store::registry_path());
    let mut dirty = true;

    ratatui::run(|terminal| {
        loop {
            if dirty {
                terminal.draw(|frame| {
                    app.strip_mode = frame.area().height <= ui::STRIP_MAX_HEIGHT;
                    ui::draw(frame, &app);
                })?;
                dirty = false;
            }

            if event::poll(POLL_INTERVAL)? {
                match event::read()? {
                    Event::Key(key) if key.kind == KeyEventKind::Press => {
                        if handle_key(&mut app, key) {
                            return Ok(());
                        }
                        dirty = true;
                    }
                    Event::Resize(_, _) => {
                        dirty = true;
                    }
                    _ => {}
                }
            } else if app.has_disk_changes() {
                app.refresh();
                dirty = true;
            }
        }
    })
}

/// Processes one key press. Returns `true` when the user wants to quit.
fn handle_key(app: &mut App, key: KeyEvent) -> bool {
    if key.kind != KeyEventKind::Press {
        return false;
    }
    if key.modifiers.contains(KeyModifiers::CONTROL) && key.code == KeyCode::Char('c') {
        return true;
    }
    match key.code {
        KeyCode::Char('q') => return true,
        KeyCode::Esc => {
            if !app.close_diff() {
                return true;
            }
        }
        KeyCode::Up | KeyCode::Char('k') => app.move_selection(-1),
        KeyCode::Down | KeyCode::Char('j') => app.move_selection(1),
        KeyCode::PageUp => app.move_selection(-10),
        KeyCode::PageDown => app.move_selection(10),
        KeyCode::Home => app.jump_top(),
        KeyCode::End => app.jump_bottom(),
        KeyCode::Enter => app.expand_or_open(),
        KeyCode::Right | KeyCode::Char('l') => app.expand_right(),
        KeyCode::Left | KeyCode::Char('h') => app.collapse_or_parent(),
        KeyCode::Char('d') => app.toggle_diff(),
        KeyCode::Char('r') => app.refresh(),
        KeyCode::Char('[') => app.shift_slot(-1),
        KeyCode::Char(']') => app.shift_slot(1),
        KeyCode::Char('1') => app.select_session(0),
        KeyCode::Char('2') => app.select_session(1),
        KeyCode::Char('3') => app.select_session(2),
        KeyCode::Char('4') => app.select_session(3),
        _ => {}
    }
    false
}

#[cfg(test)]
mod tests {
    use super::*;
    use promptseam::app::DiffView;

    #[test]
    fn quits_on_right_keys_and_esc_closes_diff_before_quitting() {
        let mut app = App::from_sessions(Vec::new());
        let press = |code, modifiers| KeyEvent::new(code, modifiers);

        assert!(handle_key(
            &mut app,
            press(KeyCode::Char('q'), KeyModifiers::NONE)
        ));
        assert!(handle_key(
            &mut app,
            press(KeyCode::Char('c'), KeyModifiers::CONTROL)
        ));
        assert!(!handle_key(
            &mut app,
            press(KeyCode::Char('c'), KeyModifiers::NONE)
        ));

        // Esc closes inline diff first; second Esc quits.
        app.diff = Some(DiffView {
            title: "t".to_string(),
            lines: vec![],
            scroll: 0,
        });
        assert!(!handle_key(
            &mut app,
            press(KeyCode::Esc, KeyModifiers::NONE)
        ));
        assert!(app.diff.is_none());
        assert!(handle_key(
            &mut app,
            press(KeyCode::Esc, KeyModifiers::NONE)
        ));

        // Windows key releases must never trigger actions.
        let release = KeyEvent::new_with_kind(
            KeyCode::Char('q'),
            KeyModifiers::NONE,
            KeyEventKind::Release,
        );
        assert!(!handle_key(&mut app, release));
    }
}
