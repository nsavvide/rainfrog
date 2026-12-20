use serde::{Deserialize, Serialize};

#[derive(Default, Debug, Copy, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum Focus {
  Connections,
  #[default]
  Menu,
  Editor,
  History,
  Data,
  PopUp,
  Favorites,
}

impl Focus {
  /// Panels in lazygit order: the side column top to bottom, then the main view.
  pub const PANELS: [Focus; 6] =
    [Focus::Connections, Focus::Menu, Focus::History, Focus::Favorites, Focus::Editor, Focus::Data];

  pub fn is_side_panel(&self) -> bool {
    matches!(self, Focus::Connections | Focus::Menu | Focus::History | Focus::Favorites)
  }

  /// The number shown in the panel title, and the key that jumps to it.
  pub fn panel_number(&self) -> Option<usize> {
    Self::PANELS.iter().position(|panel| panel == self).map(|i| i + 1)
  }

  pub fn panel_title(&self, name: &str) -> String {
    match self.panel_number() {
      Some(n) => format!(" [{n}] {name} "),
      None => format!(" {name} "),
    }
  }

  pub fn cycled(&self, forwards: bool) -> Focus {
    let Some(i) = Self::PANELS.iter().position(|panel| panel == self) else {
      return *self;
    };
    let n = Self::PANELS.len();
    Self::PANELS[if forwards { (i + 1) % n } else { (i + n - 1) % n }]
  }
}
