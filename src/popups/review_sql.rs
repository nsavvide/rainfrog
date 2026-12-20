use color_eyre::eyre::Result;
use crossterm::event::{KeyCode, KeyEvent};
use ratatui::{prelude::*, widgets::*};

use super::{PopUp, PopUpPayload};
use crate::app::AppState;

/// Shows generated statements before they run, like lazygit's commit confirmation.
pub struct ReviewSql {
  title: String,
  statements: Vec<String>,
  scroll: u16,
}

impl ReviewSql {
  pub fn new(title: String, statements: Vec<String>) -> Self {
    Self { title, statements, scroll: 0 }
  }
}

impl PopUp for ReviewSql {
  fn handle_key_events(
    &mut self,
    key: KeyEvent,
    _app_state: &mut AppState,
  ) -> Result<Option<PopUpPayload>> {
    Ok(match key.code {
      KeyCode::Enter | KeyCode::Char('y') => {
        Some(PopUpPayload::ApplyEdits(self.statements.clone()))
      },
      KeyCode::Esc | KeyCode::Char('n') | KeyCode::Char('q') => Some(PopUpPayload::Cancel),
      KeyCode::Down | KeyCode::Char('j') => {
        self.scroll = self.scroll.saturating_add(1);
        None
      },
      KeyCode::Up | KeyCode::Char('k') => {
        self.scroll = self.scroll.saturating_sub(1);
        None
      },
      _ => None,
    })
  }

  fn render(&self, frame: &mut Frame, area: Rect) -> bool {
    let popup = crate::ui::center(area, Constraint::Percentage(80), Constraint::Percentage(60));
    let text: Vec<Line> = self.statements.iter().map(|s| Line::from(format!("{s};"))).collect();
    let block = Block::default()
      .borders(Borders::ALL)
      .border_style(Style::new().fg(Color::Yellow))
      .title(format!(" {} ", self.title))
      .title_bottom(
        Line::from(" enter/y: run in one transaction · esc/n: back · j/k: scroll ").right_aligned(),
      );
    frame.render_widget(Clear, popup);
    frame.render_widget(
      Paragraph::new(text).block(block).wrap(Wrap { trim: false }).scroll((self.scroll, 0)),
      popup,
    );
    true
  }
}
