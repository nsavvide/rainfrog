use color_eyre::eyre::Result;
use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use ratatui::{prelude::*, widgets::*};

use super::{PopUp, PopUpPayload};
use crate::{action::Action, app::AppState};

/// What choosing a keybindings menu entry does once the menu closes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum KeymapRun {
  Action(Action),
  Key(KeyEvent),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct KeymapEntry {
  pub keys: String,
  pub label: String,
  pub run: KeymapRun,
}

/// lazygit's `?` menu: every key the focused panel answers to. `/` filters, enter runs.
pub struct Keymap {
  title: String,
  entries: Vec<KeymapEntry>,
  selected: usize,
  filter: String,
  filtering: bool,
}

impl Keymap {
  pub fn new(title: String, entries: Vec<KeymapEntry>) -> Self {
    Self { title, entries, selected: 0, filter: String::new(), filtering: false }
  }

  fn visible(&self) -> Vec<&KeymapEntry> {
    let filter = self.filter.to_lowercase();
    self
      .entries
      .iter()
      .filter(|e| {
        filter.is_empty()
          || e.label.to_lowercase().contains(&filter)
          || e.keys.to_lowercase().contains(&filter)
      })
      .collect()
  }

  fn move_selection(&mut self, delta: isize) {
    let len = self.visible().len();
    if len == 0 {
      self.selected = 0;
      return;
    }
    self.selected = (self.selected as isize + delta).rem_euclid(len as isize) as usize;
  }
}

impl PopUp for Keymap {
  fn handle_key_events(
    &mut self,
    key: KeyEvent,
    _app_state: &mut AppState,
  ) -> Result<Option<PopUpPayload>> {
    if self.filtering {
      match key.code {
        KeyCode::Esc => {
          self.filtering = false;
          self.filter.clear();
        },
        KeyCode::Enter => self.filtering = false,
        KeyCode::Backspace => {
          self.filter.pop();
        },
        KeyCode::Char(c)
          if !key.modifiers.intersects(KeyModifiers::CONTROL | KeyModifiers::ALT) =>
        {
          self.filter.push(c);
          self.selected = 0;
        },
        KeyCode::Down => self.move_selection(1),
        KeyCode::Up => self.move_selection(-1),
        _ => {},
      }
      return Ok(None);
    }
    match key.code {
      KeyCode::Esc | KeyCode::Char('q') | KeyCode::Char('?') => {
        return Ok(Some(PopUpPayload::Cancel));
      },
      KeyCode::Char('/') => self.filtering = true,
      KeyCode::Down | KeyCode::Char('j') => self.move_selection(1),
      KeyCode::Up | KeyCode::Char('k') => self.move_selection(-1),
      KeyCode::Enter | KeyCode::Char(' ') => {
        if let Some(entry) = self.visible().get(self.selected) {
          return Ok(Some(PopUpPayload::RunKeymap(entry.run.clone())));
        }
      },
      _ => {},
    }
    Ok(None)
  }

  fn render(&self, frame: &mut Frame, area: Rect) -> bool {
    let visible = self.visible();
    let key_width = visible.iter().map(|e| e.keys.chars().count()).max().unwrap_or(0);
    let items: Vec<ListItem> = visible
      .iter()
      .map(|e| {
        ListItem::new(Line::from(vec![
          Span::styled(format!("{:<key_width$}  ", e.keys), Style::new().fg(Color::Cyan)),
          Span::raw(e.label.clone()),
        ]))
      })
      .collect();
    let label_width = visible.iter().map(|e| e.label.chars().count()).max().unwrap_or(0);
    let width = (key_width as u16 + label_width as u16 + 6).clamp(40, area.width);
    let height = (items.len() as u16 + 3).clamp(5, area.height);
    let popup = Rect {
      x: area.x + area.width.saturating_sub(width) / 2,
      y: area.y + area.height.saturating_sub(height) / 2,
      width,
      height,
    };
    let bottom = if self.filtering || !self.filter.is_empty() {
      format!(" / {}{} ", self.filter, if self.filtering { "█" } else { "" })
    } else {
      " /: filter  enter: run  esc: close ".to_owned()
    };
    let block = Block::default()
      .borders(Borders::ALL)
      .border_style(Style::new().fg(Color::Green))
      .title(format!(" {} ", self.title))
      .title_bottom(Line::from(bottom).right_aligned());
    let list =
      List::new(items).block(block).highlight_style(Style::new().fg(Color::Black).bg(Color::Blue));
    let mut state = ListState::default().with_selected(Some(self.selected));
    frame.render_widget(Clear, popup);
    frame.render_stateful_widget(list, popup, &mut state);
    true
  }
}

#[cfg(test)]
mod tests {
  use super::*;
  use crate::{components::app_state_with_focus, focus::Focus};

  fn entry(keys: &str, label: &str) -> KeymapEntry {
    KeymapEntry {
      keys: keys.into(),
      label: label.into(),
      run: KeymapRun::Key(KeyEvent::from(KeyCode::Char(keys.chars().next().unwrap()))),
    }
  }

  #[test]
  fn filter_then_enter_runs_the_matching_entry() {
    let mut keymap = Keymap::new("t".into(), vec![entry("y", "copy name"), entry("R", "refresh")]);
    let mut state = app_state_with_focus(Focus::PopUp);
    for code in [KeyCode::Char('/'), KeyCode::Char('r'), KeyCode::Char('e'), KeyCode::Enter] {
      assert!(keymap.handle_key_events(KeyEvent::from(code), &mut state).unwrap().is_none());
    }
    let payload = keymap.handle_key_events(KeyEvent::from(KeyCode::Enter), &mut state).unwrap();
    assert!(matches!(
      payload,
      Some(PopUpPayload::RunKeymap(KeymapRun::Key(k))) if k.code == KeyCode::Char('R')
    ));
  }

  #[test]
  fn selection_wraps_and_survives_an_empty_filter() {
    let mut keymap = Keymap::new("t".into(), vec![entry("a", "one"), entry("b", "two")]);
    let mut state = app_state_with_focus(Focus::PopUp);
    keymap.handle_key_events(KeyEvent::from(KeyCode::Char('k')), &mut state).unwrap();
    assert_eq!(keymap.selected, 1);
    for code in [KeyCode::Char('/'), KeyCode::Char('z'), KeyCode::Enter, KeyCode::Char('j')] {
      keymap.handle_key_events(KeyEvent::from(code), &mut state).unwrap();
    }
    assert!(
      keymap.handle_key_events(KeyEvent::from(KeyCode::Enter), &mut state).unwrap().is_none()
    );
  }
}
