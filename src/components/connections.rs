use color_eyre::eyre::Result;
use crossterm::event::{KeyCode, KeyEvent};
use ratatui::{prelude::*, widgets::*};

use super::{Component, Frame, KeyHint, hint};
use crate::{action::Action, app::AppState, config::Config, database::Monitor, focus::Focus};

/// The lazygit "status" panel: the saved connections, with the current one marked.
#[derive(Default)]
pub struct Connections {
  names: Vec<String>,
  list_state: ListState,
}

impl Connections {
  pub fn new() -> Self {
    Self::default()
  }
}

impl Component for Connections {
  fn register_config_handler(&mut self, config: Config) -> Result<()> {
    self.names = config.db.keys().cloned().collect();
    self.names.sort();
    Ok(())
  }

  fn key_hints(&self) -> Vec<KeyHint> {
    vec![
      hint('a', "session monitor"),
      hint('L', "lock monitor"),
      hint('j', "next connection"),
      hint('k', "previous connection"),
      KeyHint::new(KeyCode::Enter, "switch to connection"),
    ]
  }

  fn handle_key_events(&mut self, key: KeyEvent, app_state: &AppState) -> Result<Option<Action>> {
    if app_state.focus != Focus::Connections {
      return Ok(None);
    }
    match key.code {
      KeyCode::Char('a') => return Ok(Some(Action::ShowMonitor(Monitor::Sessions))),
      KeyCode::Char('L') => return Ok(Some(Action::ShowMonitor(Monitor::Locks))),
      _ if self.names.is_empty() => return Ok(None),
      _ => {},
    }
    let last = self.names.len() - 1;
    let current = self.list_state.selected().unwrap_or(0);
    match key.code {
      KeyCode::Char('j') | KeyCode::Down => self.list_state.select(Some((current + 1).min(last))),
      KeyCode::Char('k') | KeyCode::Up => self.list_state.select(Some(current.saturating_sub(1))),
      KeyCode::Enter => {
        let name = &self.names[current];
        if *name != app_state.connection_name {
          return Ok(Some(Action::SwitchConnection(name.clone())));
        }
      },
      _ => {},
    }
    Ok(None)
  }

  fn draw(&mut self, f: &mut Frame<'_>, area: Rect, app_state: &AppState) -> Result<()> {
    let focused = app_state.focus == Focus::Connections;
    let driver = format!("{:?}", app_state.driver).to_lowercase();
    let block = Block::default()
      .borders(Borders::ALL)
      .border_style(if focused { Style::new().green() } else { Style::new().dim() })
      .title(Focus::Connections.panel_title("connections"));
    let block = if self.names.contains(&app_state.connection_name) {
      block
    } else {
      // a connection from the command line or environment, not saved in the config
      block.title(format!(" {driver} {} ", app_state.connection_name))
    };
    if self.names.is_empty() {
      let help = "no saved connections: add them with `rainfrog edit`";
      f.render_widget(Paragraph::new(help).dim().block(block), area);
      return Ok(());
    }
    let items = self.names.iter().map(|name| {
      if *name == app_state.connection_name {
        ListItem::new(Line::from(vec![
          Span::styled("● ", Style::new().green()),
          Span::raw(name.clone()),
          Span::styled(format!(" {driver}"), Style::new().fg(Color::Cyan)),
        ]))
      } else {
        ListItem::new(format!("  {name}"))
      }
    });
    let list = List::new(items).block(block).highlight_style(if focused {
      Style::new().fg(Color::Blue).reversed()
    } else {
      Style::new()
    });
    if self.list_state.selected().is_none() {
      self.list_state.select(self.names.iter().position(|n| *n == app_state.connection_name));
    }
    f.render_stateful_widget(list, area, &mut self.list_state);
    Ok(())
  }
}
