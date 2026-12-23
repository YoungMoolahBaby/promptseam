//! clearhead: a calm screen to keep beside your coding agents.

use std::process::ExitCode;

use clearhead::{emit, ui};
use ratatui::crossterm::event::{self, Event, KeyCode, KeyEvent, KeyEventKind, KeyModifiers};

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    if let Some(cmd) = args.first().map(String::as_str) {
        match cmd {
            "emit" => {
                return match emit::run_emit(&args[1..]) {
                    Ok(()) => ExitCode::SUCCESS,
                    Err(err) => {
                        eprintln!("clearhead emit: {err}");
                        ExitCode::FAILURE
                    }
                };
            }
            "-h" | "--help" | "help" => {
                print!("{}", emit::USAGE);
                return ExitCode::SUCCESS;
            }
            other => {
                eprintln!("clearhead: unknown command '{other}'\n\n{}", emit::USAGE);
                return ExitCode::FAILURE;
            }
        }
    }

    match run_tui() {
        Ok(()) => ExitCode::SUCCESS,
        Err(err) => {
            eprintln!("clearhead: {err}");
            ExitCode::FAILURE
        }
    }
}

fn run_tui() -> std::io::Result<()> {
    ratatui::run(|terminal| {
        loop {
            terminal.draw(ui::draw)?;
            // Waits for input: nothing on this screen moves by itself.
            if let Event::Key(key) = event::read()?
                && is_quit(key)
            {
                return Ok(());
            }
        }
    })
}

/// `q`, Esc or Ctrl+C. Windows also reports key releases, which must not count.
fn is_quit(key: KeyEvent) -> bool {
    if key.kind != KeyEventKind::Press {
        return false;
    }
    match key.code {
        KeyCode::Char('q') | KeyCode::Esc => true,
        KeyCode::Char('c') => key.modifiers.contains(KeyModifiers::CONTROL),
        _ => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn quits_on_the_right_keys_only() {
        let press = |code, modifiers| KeyEvent::new(code, modifiers);
        assert!(is_quit(press(KeyCode::Char('q'), KeyModifiers::NONE)));
        assert!(is_quit(press(KeyCode::Esc, KeyModifiers::NONE)));
        assert!(is_quit(press(KeyCode::Char('c'), KeyModifiers::CONTROL)));
        assert!(!is_quit(press(KeyCode::Char('c'), KeyModifiers::NONE)));

        let release = KeyEvent::new_with_kind(
            KeyCode::Char('q'),
            KeyModifiers::NONE,
            KeyEventKind::Release,
        );
        assert!(!is_quit(release));
    }
}
