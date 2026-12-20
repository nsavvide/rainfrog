use color_eyre::eyre::Result;
use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use ratatui::{prelude::*, widgets::*};

use super::{PopUp, PopUpPayload};
use crate::app::AppState;

/// What a line typed into a [`TextInput`] is for.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum InputPurpose {
  BrowseFilter,
  EditCell,
}

/// A one-line prompt, like lazygit's commit-message and filter prompts.
pub struct TextInput {
  purpose: InputPurpose,
  title: String,
  help: String,
  text: String,
}

impl TextInput {
  pub fn new(purpose: InputPurpose, title: &str, help: &str, text: String) -> Self {
    Self { purpose, title: title.to_owned(), help: help.to_owned(), text }
  }
}

impl PopUp for TextInput {
  fn handle_key_events(
    &mut self,
    key: KeyEvent,
    _app_state: &mut AppState,
  ) -> Result<Option<PopUpPayload>> {
    match key.code {
      KeyCode::Esc => return Ok(Some(PopUpPayload::Cancel)),
      KeyCode::Enter => {
        return Ok(Some(PopUpPayload::TextInput(self.purpose.clone(), self.text.clone())));
      },
      KeyCode::Backspace if key.modifiers.contains(KeyModifiers::ALT) => {
        let trimmed = self.text.trim_end_matches(|c: char| !c.is_whitespace()).trim_end();
        self.text.truncate(trimmed.len());
      },
      KeyCode::Backspace => {
        self.text.pop();
      },
      KeyCode::Char('u') if key.modifiers.contains(KeyModifiers::CONTROL) => self.text.clear(),
      KeyCode::Char(c) if !key.modifiers.intersects(KeyModifiers::CONTROL | KeyModifiers::ALT) => {
        self.text.push(c)
      },
      _ => {},
    }
    Ok(None)
  }

  fn handle_paste_events(&mut self, text: &str, _app_state: &mut AppState) -> Result<()> {
    self.text.push_str(&text.replace(['\r', '\n'], " "));
    Ok(())
  }

  fn render(&self, frame: &mut Frame, area: Rect) -> bool {
    let width = area.width.saturating_mul(2) / 3;
    let inner_width = width.saturating_sub(2) as usize;
    let popup = Rect {
      x: area.x + area.width.saturating_sub(width) / 2,
      y: area.y + area.height.saturating_sub(4) / 2,
      width,
      height: 4.min(area.height),
    };
    // keep the end of a long line, where the cursor is, in view
    let shown: String = {
      let chars: Vec<char> = self.text.chars().collect();
      chars[chars.len().saturating_sub(inner_width.saturating_sub(1))..].iter().collect()
    };
    let block = Block::default()
      .borders(Borders::ALL)
      .border_style(Style::new().fg(Color::Green))
      .title(format!(" {} ", self.title))
      .title_bottom(Line::from(format!(" {} ", self.help)).right_aligned());
    frame.render_widget(Clear, popup);
    frame.render_widget(
      Paragraph::new(vec![Line::from(vec![
        Span::raw(shown),
        Span::styled(" ", Style::new().add_modifier(Modifier::REVERSED)),
      ])])
      .block(block),
      popup,
    );
    true
  }
}

#[cfg(test)]
mod tests {
  use super::*;
  use crate::{components::app_state_with_focus, focus::Focus};

  #[test]
  fn edits_then_submits_the_line() {
    let mut input = TextInput::new(InputPurpose::BrowseFilter, "t", "h", "a = 1".into());
    let mut state = app_state_with_focus(Focus::PopUp);
    let mut press = |code, modifiers| {
      input.handle_key_events(KeyEvent::new(code, modifiers), &mut state).unwrap()
    };
    press(KeyCode::Backspace, KeyModifiers::ALT);
    press(KeyCode::Char('2'), KeyModifiers::NONE);
    let payload = press(KeyCode::Enter, KeyModifiers::NONE);
    assert!(
      matches!(payload, Some(PopUpPayload::TextInput(InputPurpose::BrowseFilter, t)) if t == "a =2")
    );
  }
}
