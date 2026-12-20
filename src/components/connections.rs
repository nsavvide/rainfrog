use color_eyre::eyre::Result;
use ratatui::{prelude::*, widgets::*};

use super::{Component, Frame};
use crate::{app::AppState, focus::Focus};

/// The lazygit "status" panel: which database this session is connected to.
#[derive(Default)]
pub struct Connections {}

impl Connections {
  pub fn new() -> Self {
    Self {}
  }
}

impl Component for Connections {
  fn draw(&mut self, f: &mut Frame<'_>, area: Rect, app_state: &AppState) -> Result<()> {
    let focused = app_state.focus == Focus::Connections;
    let block = Block::default()
      .borders(Borders::ALL)
      .border_style(if focused { Style::new().green() } else { Style::new().dim() })
      .title(Focus::Connections.panel_title("connection"));
    let line = Line::from(vec![
      Span::styled(format!("{:?}", app_state.driver).to_lowercase(), Style::new().fg(Color::Cyan)),
      Span::raw(" "),
      Span::raw(app_state.connection_name.clone()),
    ]);
    f.render_widget(Paragraph::new(line).block(block), area);
    Ok(())
  }
}
