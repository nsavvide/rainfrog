use color_eyre::eyre::Result;
use crossterm::event::KeyEvent;
use ratatui::{prelude::*, widgets::*};

use super::{PopUp, PopUpPayload};
use crate::app::AppState;

/// A notice that any key dismisses.
pub struct Message {
  title: String,
  text: String,
}

impl Message {
  pub fn new(title: &str, text: String) -> Self {
    Self { title: title.to_owned(), text }
  }
}

impl PopUp for Message {
  fn handle_key_events(
    &mut self,
    _key: KeyEvent,
    _app_state: &mut AppState,
  ) -> Result<Option<PopUpPayload>> {
    Ok(Some(PopUpPayload::Cancel))
  }

  fn render(&self, frame: &mut Frame, area: Rect) -> bool {
    let popup = crate::ui::center(area, Constraint::Percentage(70), Constraint::Percentage(40));
    let block = Block::default()
      .borders(Borders::ALL)
      .border_style(Style::new().fg(Color::Red))
      .title(format!(" {} ", self.title))
      .title_bottom(Line::from(" any key: close ").right_aligned());
    frame.render_widget(Clear, popup);
    frame.render_widget(
      Paragraph::new(self.text.clone()).block(block).wrap(Wrap { trim: false }),
      popup,
    );
    true
  }
}
