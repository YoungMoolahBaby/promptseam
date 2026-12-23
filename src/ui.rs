//! Everything that is drawn.

use ratatui::{
    Frame,
    layout::{Constraint, Layout, Rect},
    style::Stylize,
    text::Line,
    widgets::{Block, Padding, Paragraph, Wrap},
};

pub fn draw(frame: &mut Frame) {
    let [title, body, help] = Layout::vertical([
        Constraint::Length(1),
        Constraint::Min(0),
        Constraint::Length(1),
    ])
    .areas(frame.area());
    let [attention, trust] =
        Layout::horizontal([Constraint::Fill(1), Constraint::Fill(1)]).areas(body);

    frame.render_widget(Line::from(" clearhead").bold(), title);
    draw_panel(frame, attention, " Needs you ");
    draw_panel(frame, trust, " Can you trust it? ");
    frame.render_widget(Line::from(" q  quit").dim(), help);
}

/// Says plainly that nothing is measured yet, so an empty panel never reads as "all clear".
fn draw_panel(frame: &mut Frame, area: Rect, title: &str) {
    let panel = Paragraph::new("Not connected to anything yet.".dim())
        .wrap(Wrap { trim: true })
        .block(
            Block::bordered()
                .title(title)
                .padding(Padding::symmetric(2, 1)),
        );
    frame.render_widget(panel, area);
}

#[cfg(test)]
mod tests {
    use super::*;
    use ratatui::{Terminal, backend::TestBackend};

    fn screen(width: u16, height: u16) -> String {
        let mut terminal = Terminal::new(TestBackend::new(width, height)).unwrap();
        terminal.draw(draw).unwrap();
        terminal.backend().to_string()
    }

    #[test]
    fn shows_both_panels_and_does_not_claim_all_clear() {
        let screen = screen(80, 12);
        println!("{screen}");
        assert!(screen.contains("Needs you"));
        assert!(screen.contains("Can you trust it?"));
        assert_eq!(screen.matches("Not connected to anything yet.").count(), 2);
        assert!(screen.contains("q  quit"));
    }

    #[test]
    fn survives_a_tiny_window() {
        for (width, height) in [(1, 1), (5, 2), (20, 4)] {
            screen(width, height);
        }
    }
}
