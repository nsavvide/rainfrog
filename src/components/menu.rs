use std::collections::{HashMap, HashSet};

use color_eyre::eyre::Result;
use crossterm::event::{KeyCode, KeyEvent, MouseEventKind};
use indexmap::IndexMap;
use ratatui::{prelude::*, widgets::*};
use symbols::scrollbar;
use tokio::sync::mpsc::UnboundedSender;

use super::{Component, Frame, KeyHint, hint, is_printable_key};
use crate::{
  action::{Action, MenuItemKind, MenuPreview, MenuTarget, ObjectDetail},
  app::AppState,
  config::Config,
  database::Rows,
  focus::Focus,
};

#[derive(Debug, Clone, Default)]
struct MenuSchemaItems {
  tables: Vec<String>,
  views: Vec<(String, bool)>,
  functions: Vec<String>,
  sequences: Vec<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
enum GroupKind {
  Tables,
  Views,
  Functions,
  Sequences,
}

impl GroupKind {
  const ALL: [GroupKind; 4] = [Self::Tables, Self::Views, Self::Functions, Self::Sequences];

  fn label(&self) -> &'static str {
    match self {
      Self::Tables => "tables",
      Self::Views => "views",
      Self::Functions => "functions",
      Self::Sequences => "sequences",
    }
  }

  fn objects(&self, items: &MenuSchemaItems) -> Vec<(String, MenuItemKind)> {
    match self {
      Self::Tables => items.tables.iter().map(|t| (t.clone(), MenuItemKind::Table)).collect(),
      Self::Views => items
        .views
        .iter()
        .map(|(v, materialized)| (v.clone(), MenuItemKind::View { materialized: *materialized }))
        .collect(),
      Self::Functions => {
        items.functions.iter().map(|f| (f.clone(), MenuItemKind::Function)).collect()
      },
      Self::Sequences => {
        items.sequences.iter().map(|s| (s.clone(), MenuItemKind::Sequence)).collect()
      },
    }
  }
}

/// One node of the schema tree. Every node knows its whole path, so expansion state and the
/// selection survive a refresh.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
enum NodeId {
  Schema(String),
  Group(String, GroupKind),
  Object(MenuTarget),
  Detail(MenuTarget, ObjectDetail),
  Leaf(MenuTarget, ObjectDetail, usize),
}

impl NodeId {
  fn target(&self) -> Option<&MenuTarget> {
    match self {
      NodeId::Object(t) | NodeId::Detail(t, _) | NodeId::Leaf(t, _, _) => Some(t),
      _ => None,
    }
  }

  fn parent(&self) -> Option<NodeId> {
    match self {
      NodeId::Schema(_) => None,
      NodeId::Group(schema, _) => Some(NodeId::Schema(schema.clone())),
      NodeId::Object(t) => Some(NodeId::Group(t.schema.clone(), group_of(&t.kind))),
      NodeId::Detail(t, _) => Some(NodeId::Object(t.clone())),
      NodeId::Leaf(t, d, _) => Some(NodeId::Detail(t.clone(), *d)),
    }
  }
}

fn group_of(kind: &MenuItemKind) -> GroupKind {
  match kind {
    MenuItemKind::Table => GroupKind::Tables,
    MenuItemKind::View { .. } => GroupKind::Views,
    MenuItemKind::Function => GroupKind::Functions,
    MenuItemKind::Sequence => GroupKind::Sequences,
  }
}

fn details_of(kind: &MenuItemKind) -> &'static [ObjectDetail] {
  match kind {
    MenuItemKind::Table => {
      &[ObjectDetail::Columns, ObjectDetail::Keys, ObjectDetail::Indexes, ObjectDetail::Triggers]
    },
    MenuItemKind::View { .. } => &[ObjectDetail::Columns],
    MenuItemKind::Function | MenuItemKind::Sequence => &[],
  }
}

#[derive(Debug, Clone)]
enum DetailState {
  Loading,
  Loaded(Vec<(String, String)>),
  Failed(String),
}

#[derive(Debug, Clone)]
struct TreeRow {
  id: NodeId,
  depth: usize,
  label: String,
  detail: String,
  expandable: bool,
  expanded: bool,
}

pub trait SettableTableList<'a> {
  fn set_table_list(&mut self, data: Option<Result<Rows>>);
  fn set_detail(&mut self, target: MenuTarget, detail: ObjectDetail, rows: Result<Rows>);
}

pub trait MenuComponent<'a>: Component + SettableTableList<'a> {}

impl<'a, T> MenuComponent<'a> for T where T: Component + SettableTableList<'a> {}

/// The schema panel: a lazygit-style tree of schemas, object groups, objects and, loaded on
/// demand, their columns, keys, indexes and triggers.
#[derive(Debug, Clone)]
pub struct Menu {
  command_tx: Option<UnboundedSender<Action>>,
  config: Config,
  table_map: IndexMap<String, MenuSchemaItems>,
  expanded: HashSet<NodeId>,
  details: HashMap<(MenuTarget, ObjectDetail), DetailState>,
  selected: Option<NodeId>,
  list_state: ListState,
  search: Option<String>,
  search_focused: bool,
  copied: Option<NodeId>,
  loading: bool,
  loaded_once: bool,
}

impl Menu {
  pub fn new() -> Self {
    Menu {
      command_tx: None,
      config: Config::default(),
      table_map: IndexMap::new(),
      expanded: HashSet::new(),
      details: HashMap::new(),
      selected: None,
      list_state: ListState::default(),
      search: None,
      search_focused: false,
      copied: None,
      loading: true,
      loaded_once: false,
    }
  }

  fn send(&self, action: Action) -> Result<()> {
    if let Some(tx) = &self.command_tx {
      tx.send(action)?;
    }
    Ok(())
  }

  fn search_term(&self) -> Option<String> {
    self.search.as_ref().map(|s| s.trim().to_lowercase()).filter(|s| !s.is_empty())
  }

  /// The tree as it is drawn: expanded nodes show their children, and a search shows every
  /// matching object together with its schema and group.
  fn rows(&self) -> Vec<TreeRow> {
    let search = self.search_term();
    let matches = |name: &str| search.as_ref().is_none_or(|s| name.to_lowercase().contains(s));
    let is_open = |id: &NodeId| search.is_some() || self.expanded.contains(id);
    let mut rows = Vec::new();
    for (schema, items) in &self.table_map {
      let groups: Vec<(GroupKind, Vec<(String, MenuItemKind)>)> = GroupKind::ALL
        .iter()
        .map(|g| (*g, g.objects(items).into_iter().filter(|(name, _)| matches(name)).collect()))
        .filter(|(_, objects): &(GroupKind, Vec<_>)| !objects.is_empty())
        .collect();
      if groups.is_empty() && search.is_some() {
        continue;
      }
      let schema_id = NodeId::Schema(schema.clone());
      let schema_open = is_open(&schema_id);
      rows.push(TreeRow {
        id: schema_id,
        depth: 0,
        label: if schema.is_empty() { "main".to_owned() } else { schema.clone() },
        detail: String::new(),
        expandable: true,
        expanded: schema_open,
      });
      if !schema_open {
        continue;
      }
      for (group, objects) in groups {
        let group_id = NodeId::Group(schema.clone(), group);
        let group_open = is_open(&group_id);
        rows.push(TreeRow {
          id: group_id,
          depth: 1,
          label: group.label().to_owned(),
          detail: objects.len().to_string(),
          expandable: true,
          expanded: group_open,
        });
        if !group_open {
          continue;
        }
        for (name, kind) in objects {
          let target =
            MenuTarget { schema: schema.clone(), name: name.clone(), kind: kind.clone() };
          let object_id = NodeId::Object(target.clone());
          let details = details_of(&kind);
          let object_open = self.expanded.contains(&object_id);
          rows.push(TreeRow {
            id: object_id,
            depth: 2,
            label: name,
            detail: match kind {
              MenuItemKind::View { materialized: true } => "materialized".to_owned(),
              _ => String::new(),
            },
            expandable: !details.is_empty(),
            expanded: object_open,
          });
          if !object_open {
            continue;
          }
          for detail in details {
            let detail_id = NodeId::Detail(target.clone(), *detail);
            let detail_open = self.expanded.contains(&detail_id);
            let state = self.details.get(&(target.clone(), *detail));
            rows.push(TreeRow {
              id: detail_id,
              depth: 3,
              label: detail.label().to_owned(),
              detail: match state {
                Some(DetailState::Loaded(children)) => children.len().to_string(),
                Some(DetailState::Loading) => "loading...".to_owned(),
                _ => String::new(),
              },
              expandable: true,
              expanded: detail_open,
            });
            if !detail_open {
              continue;
            }
            match state {
              Some(DetailState::Loaded(children)) => {
                rows.extend(children.iter().enumerate().map(|(i, (name, info))| TreeRow {
                  id: NodeId::Leaf(target.clone(), *detail, i),
                  depth: 4,
                  label: name.clone(),
                  detail: info.clone(),
                  expandable: false,
                  expanded: false,
                }))
              },
              Some(DetailState::Failed(error)) => rows.push(TreeRow {
                id: NodeId::Leaf(target.clone(), *detail, 0),
                depth: 4,
                label: "error".to_owned(),
                detail: error.clone(),
                expandable: false,
                expanded: false,
              }),
              _ => {},
            }
          }
        }
      }
    }
    rows
  }

  fn selected_index(&self, rows: &[TreeRow]) -> Option<usize> {
    let selected = self.selected.as_ref()?;
    rows.iter().position(|r| &r.id == selected)
  }

  fn select_index(&mut self, rows: &[TreeRow], index: usize) {
    self.selected = rows.get(index.min(rows.len().saturating_sub(1))).map(|r| r.id.clone());
  }

  /// Keeps the selection on a visible row: when the selected node disappears (a collapsed
  /// parent, a narrower search) the nearest visible ancestor, or the first row, takes over.
  fn fix_selection(&mut self) {
    let rows = self.rows();
    if self.selected_index(&rows).is_some() {
      return;
    }
    let mut ancestor = self.selected.as_ref().and_then(|s| s.parent());
    while let Some(id) = ancestor {
      if rows.iter().any(|r| r.id == id) {
        self.selected = Some(id);
        return;
      }
      ancestor = id.parent();
    }
    let first_object =
      if self.search_term().is_some() { rows.iter().position(|r| r.depth == 2) } else { None };
    self.select_index(&rows, first_object.unwrap_or(0));
  }

  fn move_selection(&mut self, delta: isize) {
    let rows = self.rows();
    if rows.is_empty() {
      return;
    }
    let current = self.selected_index(&rows).unwrap_or(0) as isize;
    let next = (current + delta).clamp(0, rows.len() as isize - 1) as usize;
    self.select_index(&rows, next);
  }

  fn set_expanded(&mut self, id: &NodeId, open: bool) -> Result<()> {
    if !open {
      self.expanded.remove(id);
      return Ok(());
    }
    self.expanded.insert(id.clone());
    if let NodeId::Detail(target, detail) = id {
      let key = (target.clone(), *detail);
      if !matches!(self.details.get(&key), Some(DetailState::Loaded(_) | DetailState::Loading)) {
        self.details.insert(key, DetailState::Loading);
        self.send(Action::LoadMenuDetail(target.clone(), *detail))?;
      }
    }
    Ok(())
  }

  fn selected_row(&self) -> Option<TreeRow> {
    let rows = self.rows();
    self.selected_index(&rows).map(|i| rows[i].clone())
  }

  fn toggle_selected(&mut self) -> Result<()> {
    if let Some(row) = self.selected_row()
      && row.expandable
    {
      self.set_expanded(&row.id, !row.expanded)?;
    }
    Ok(())
  }

  fn expand_or_descend(&mut self) -> Result<()> {
    let Some(row) = self.selected_row() else {
      return Ok(());
    };
    if row.expandable && !row.expanded {
      self.set_expanded(&row.id, true)?;
    } else if row.expanded {
      self.move_selection(1);
    }
    Ok(())
  }

  fn collapse_or_ascend(&mut self) -> Result<()> {
    let Some(row) = self.selected_row() else {
      return Ok(());
    };
    if row.expanded && self.search_term().is_none() {
      self.set_expanded(&row.id, false)?;
    } else if let Some(parent) = row.id.parent() {
      self.selected = Some(parent);
    }
    Ok(())
  }

  fn collapse_all(&mut self) {
    self.expanded.clear();
    self.fix_selection();
  }

  fn expand_all_groups(&mut self) {
    for (schema, _) in &self.table_map {
      self.expanded.insert(NodeId::Schema(schema.clone()));
      for group in GroupKind::ALL {
        self.expanded.insert(NodeId::Group(schema.clone(), group));
      }
    }
  }

  fn preview(&self, code: KeyCode) -> Result<()> {
    let Some(target) = self.selected.as_ref().and_then(|s| s.target()).cloned() else {
      return Ok(());
    };
    let preview = match (code, &target.kind) {
      (KeyCode::Enter, MenuItemKind::Function) => Some(MenuPreview::Definition),
      (KeyCode::Enter, _) => Some(MenuPreview::Rows),
      (KeyCode::Char('c'), MenuItemKind::Table | MenuItemKind::View { .. }) => {
        Some(MenuPreview::Columns)
      },
      (KeyCode::Char('d'), _) => Some(MenuPreview::Definition),
      (KeyCode::Char('o'), MenuItemKind::Table) => Some(MenuPreview::Constraints),
      (KeyCode::Char('i'), MenuItemKind::Table) => Some(MenuPreview::Indexes),
      (KeyCode::Char('p'), MenuItemKind::Table) => Some(MenuPreview::Policies),
      _ => None,
    };
    if let Some(preview) = preview {
      self.send(Action::MenuPreview(preview, target))?;
    }
    Ok(())
  }

  fn copy_selected_name(&mut self) -> Result<()> {
    let Some(row) = self.selected_row() else {
      return Ok(());
    };
    let name = match &row.id {
      NodeId::Schema(schema) => schema.clone(),
      NodeId::Group(..) | NodeId::Detail(..) => return Ok(()),
      NodeId::Object(target) => target.name.clone(),
      NodeId::Leaf(..) => row.label.clone(),
    };
    self.send(Action::CopyData(name))?;
    self.copied = Some(row.id);
    Ok(())
  }

  fn edit_search(&mut self, edit: impl FnOnce(&mut String)) {
    if let Some(search) = self.search.as_mut() {
      edit(search);
    }
    let rows = self.rows();
    match rows.iter().position(|r| r.depth == 2) {
      Some(first_match) => self.select_index(&rows, first_match),
      None => self.fix_selection(),
    }
  }

  fn reset_search(&mut self) {
    self.search = None;
    self.search_focused = false;
    // reveal the object the search led to
    let mut ancestor = self.selected.as_ref().and_then(|s| s.parent());
    while let Some(id) = ancestor {
      ancestor = id.parent();
      self.expanded.insert(id);
    }
    self.fix_selection();
  }

  fn draw_loading_skeleton(&self, f: &mut Frame<'_>, area: Rect, focused: bool) {
    let border_style = if focused { Style::default().fg(Color::Green) } else { Style::new().dim() };
    let block = Block::default()
      .title(Focus::Menu.panel_title("schema (loading...)"))
      .borders(Borders::ALL)
      .border_style(border_style);
    let dim = Style::default().fg(Color::DarkGray).dim();
    let skeleton = Text::from(vec![
      Line::styled("▾ ████████", Style::default().fg(Color::DarkGray)),
      Line::styled("  ▾ tables", Style::default().fg(Color::DarkGray)),
      Line::styled("      █████████████", dim),
      Line::styled("      ██████████", dim),
      Line::styled("      ███████████████", dim),
      Line::styled("  ▸ views", Style::default().fg(Color::DarkGray)),
    ]);
    f.render_widget(Paragraph::new(skeleton).block(block), area);
  }
}

impl SettableTableList<'_> for Menu {
  fn set_table_list(&mut self, data: Option<Result<Rows>>) {
    match data {
      Some(Ok(rows)) => {
        self.loading = false;
        let mut table_map: IndexMap<String, MenuSchemaItems> = IndexMap::new();
        for row in &rows.rows {
          let schema = row.first().cloned().unwrap_or_default();
          let name = row.get(1).cloned().unwrap_or_default();
          let kind = row.get(2).map(|v| v.to_lowercase()).unwrap_or_else(|| "table".to_owned());
          let entry = table_map.entry(schema).or_default();
          match kind.as_str() {
            "view" => entry.views.push((name, false)),
            "materialized_view" | "materialized view" | "mview" => entry.views.push((name, true)),
            "function" => entry.functions.push(name),
            "sequence" => entry.sequences.push(name),
            _ => entry.tables.push(name),
          }
        }
        self.table_map = table_map;
        self.details.clear();
        if !self.loaded_once {
          self.loaded_once = true;
          if let Some(schema) = self.table_map.keys().next().cloned() {
            self.expanded.insert(NodeId::Schema(schema.clone()));
            self.expanded.insert(NodeId::Group(schema, GroupKind::Tables));
          }
          let rows = self.rows();
          let first_object = rows.iter().position(|r| r.depth == 2).unwrap_or(0);
          self.select_index(&rows, first_object);
        }
        // expanded details reload with the refreshed tree
        let open_details: Vec<NodeId> =
          self.expanded.iter().filter(|id| matches!(id, NodeId::Detail(..))).cloned().collect();
        for id in open_details {
          self.expanded.remove(&id);
          let _ = self.set_expanded(&id, true);
        }
        self.fix_selection();
      },
      Some(Err(e)) => {
        self.loading = false;
        log::error!("{e}");
      },
      None => self.loading = true,
    }
  }

  fn set_detail(&mut self, target: MenuTarget, detail: ObjectDetail, rows: Result<Rows>) {
    let state = match rows {
      Ok(rows) => DetailState::Loaded(
        rows
          .rows
          .into_iter()
          .map(|r| (r.first().cloned().unwrap_or_default(), r.get(1).cloned().unwrap_or_default()))
          .collect(),
      ),
      Err(e) => DetailState::Failed(format!("{e}")),
    };
    self.details.insert((target, detail), state);
  }
}

impl Default for Menu {
  fn default() -> Self {
    Self::new()
  }
}

impl Component for Menu {
  fn key_hints(&self) -> Vec<KeyHint> {
    vec![
      KeyHint::new(KeyCode::Enter, "browse rows / toggle"),
      hint(' ', "expand / collapse"),
      hint('d', "ddl / definition"),
      hint('c', "columns"),
      hint('/', "search"),
      hint('y', "copy name"),
      hint('o', "constraints"),
      hint('i', "indexes"),
      hint('p', "rls policies"),
      KeyHint::new(KeyCode::Right, "expand"),
      KeyHint::new(KeyCode::Left, "collapse / parent"),
      hint('-', "collapse all"),
      hint('=', "expand all groups"),
      hint('R', "refresh"),
      hint('j', "down"),
      hint('k', "up"),
      hint('g', "top"),
      hint('G', "bottom"),
    ]
  }

  fn captures_key(&self, key: KeyEvent) -> bool {
    !self.loading && self.search_focused && is_printable_key(key)
  }

  fn register_action_handler(&mut self, tx: UnboundedSender<Action>) -> Result<()> {
    self.command_tx = Some(tx);
    Ok(())
  }

  fn register_config_handler(&mut self, config: Config) -> Result<()> {
    self.config = config;
    Ok(())
  }

  fn handle_mouse_events(
    &mut self,
    mouse: crossterm::event::MouseEvent,
    app_state: &AppState,
  ) -> Result<Option<Action>> {
    if app_state.focus != Focus::Menu || self.loading {
      return Ok(None);
    }
    self.copied = None;
    match mouse.kind {
      MouseEventKind::ScrollDown => self.move_selection(1),
      MouseEventKind::ScrollUp => self.move_selection(-1),
      _ => {},
    };
    Ok(None)
  }

  fn handle_key_events(&mut self, key: KeyEvent, app_state: &AppState) -> Result<Option<Action>> {
    if app_state.focus != Focus::Menu {
      return Ok(None);
    }
    if self.loading {
      if key.code == KeyCode::Char('R') {
        self.send(Action::LoadMenu)?;
      }
      return Ok(None);
    }
    self.copied = None;
    if self.search_focused {
      match key.code {
        KeyCode::Char(c) => self.edit_search(|s| s.push(c)),
        KeyCode::Backspace => {
          if self.search.as_ref().is_some_and(|s| s.is_empty()) {
            self.reset_search();
          } else {
            self.edit_search(|s| {
              s.pop();
            });
          }
        },
        KeyCode::Enter => self.search_focused = false,
        KeyCode::Esc => self.reset_search(),
        KeyCode::Down => self.move_selection(1),
        KeyCode::Up => self.move_selection(-1),
        _ => {},
      }
      return Ok(None);
    }
    match key.code {
      KeyCode::Down | KeyCode::Char('j') => self.move_selection(1),
      KeyCode::Up | KeyCode::Char('k') => self.move_selection(-1),
      KeyCode::Char('g') | KeyCode::Home => self.move_selection(isize::MIN / 2),
      KeyCode::Char('G') | KeyCode::End => self.move_selection(isize::MAX / 2),
      KeyCode::PageDown => self.move_selection(10),
      KeyCode::PageUp => self.move_selection(-10),
      KeyCode::Right => self.expand_or_descend()?,
      KeyCode::Left | KeyCode::Backspace => self.collapse_or_ascend()?,
      KeyCode::Char(' ') => self.toggle_selected()?,
      KeyCode::Char('-') => self.collapse_all(),
      KeyCode::Char('=') => self.expand_all_groups(),
      KeyCode::Char('/') => {
        self.search_focused = true;
        self.search = Some(String::new());
      },
      KeyCode::Esc => self.reset_search(),
      KeyCode::Char('R') => self.send(Action::LoadMenu)?,
      KeyCode::Char('y') => self.copy_selected_name()?,
      KeyCode::Char('c' | 'd' | 'o' | 'i' | 'p') => self.preview(key.code)?,
      KeyCode::Enter => match self.selected_row() {
        Some(TreeRow { id: NodeId::Object(_), .. }) => self.preview(KeyCode::Enter)?,
        Some(_) => self.toggle_selected()?,
        None => {},
      },
      _ => {},
    }
    Ok(None)
  }

  fn handle_paste_events(&mut self, text: &str, app_state: &AppState) -> Result<Option<Action>> {
    if app_state.focus != Focus::Menu || self.loading || !self.search_focused {
      return Ok(None);
    }
    self.edit_search(|s| s.push_str(text));
    Ok(None)
  }

  fn draw(&mut self, f: &mut Frame<'_>, area: Rect, app_state: &AppState) -> Result<()> {
    let focused = app_state.focus == Focus::Menu;
    if self.loading {
      self.draw_loading_skeleton(f, area, focused);
      return Ok(());
    }
    let block = Block::default()
      .title(Focus::Menu.panel_title("schema"))
      .borders(Borders::ALL)
      .border_style(if focused { Style::default().fg(Color::Green) } else { Style::new().dim() });
    let inner = block.inner(area);
    f.render_widget(block, area);
    let [search_area, list_area] =
      Layout::vertical([Constraint::Length(self.search.is_some() as u16), Constraint::Fill(1)])
        .areas(inner);
    if let Some(search) = &self.search {
      let style = if !focused {
        Style::new().dim()
      } else if self.search_focused {
        Style::default().fg(Color::Yellow)
      } else {
        Style::default()
      };
      f.render_widget(Text::styled(format!("/ {search}"), style), search_area);
    }

    let rows = self.rows();
    let items: Vec<ListItem> = rows
      .iter()
      .map(|row| {
        let marker = match (row.expandable, row.expanded) {
          (true, true) => "▾ ",
          (true, false) => "▸ ",
          _ => "  ",
        };
        let label_style = match row.depth {
          0 => Style::new().bold(),
          1 | 3 => Style::new().fg(Color::Cyan),
          _ => Style::new(),
        };
        let copied = if self.copied.as_ref() == Some(&row.id) { " copied!" } else { "" };
        ListItem::new(Line::from(vec![
          Span::raw("  ".repeat(row.depth)),
          Span::styled(marker, Style::new().fg(Color::DarkGray)),
          Span::styled(row.label.clone(), label_style),
          Span::styled(
            if row.detail.is_empty() { String::new() } else { format!(" {}", row.detail) },
            Style::new().fg(Color::DarkGray),
          ),
          Span::styled(copied, Style::new().fg(Color::Yellow)),
        ]))
      })
      .collect();
    let selected = self.selected_index(&rows);
    *self.list_state.selected_mut() = selected;
    let list = List::new(items).highlight_style(if focused && !self.search_focused {
      Style::new().bg(Color::Blue).fg(Color::Black)
    } else {
      Style::new().add_modifier(Modifier::REVERSED)
    });
    f.render_stateful_widget(list, list_area, &mut self.list_state);
    if rows.len() > list_area.height as usize {
      let mut scrollbar_state =
        ScrollbarState::new(rows.len().saturating_sub(list_area.height as usize))
          .position(self.list_state.offset());
      f.render_stateful_widget(
        Scrollbar::new(ScrollbarOrientation::VerticalRight).symbols(scrollbar::VERTICAL),
        area.inner(Margin { vertical: 1, horizontal: 0 }),
        &mut scrollbar_state,
      );
    }
    Ok(())
  }
}

#[cfg(test)]
mod tests {
  use crossterm::event::KeyModifiers;

  use super::*;
  use crate::{components::app_state_with_focus, tui::Event};

  fn rows(items: &[(&str, &str, &str)]) -> Rows {
    Rows {
      headers: Vec::new(),
      rows: items
        .iter()
        .map(|(s, n, k)| vec![s.to_string(), n.to_string(), k.to_string()])
        .collect(),
      rows_affected: None,
    }
  }

  fn loaded_menu() -> (Menu, tokio::sync::mpsc::UnboundedReceiver<Action>) {
    let mut menu = Menu::new();
    let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
    menu.register_action_handler(tx).unwrap();
    menu.set_table_list(Some(Ok(rows(&[
      ("public", "users", "table"),
      ("public", "orders", "table"),
      ("public", "active_users", "view"),
      ("sales", "invoices", "table"),
      ("sales", "invoice_seq", "sequence"),
    ]))));
    (menu, rx)
  }

  fn press(menu: &mut Menu, code: KeyCode) {
    menu
      .handle_key_events(
        KeyEvent::new(code, KeyModifiers::NONE),
        &app_state_with_focus(Focus::Menu),
      )
      .unwrap();
  }

  fn labels(menu: &Menu) -> Vec<String> {
    menu.rows().iter().map(|r| format!("{}{}", "  ".repeat(r.depth), r.label)).collect()
  }

  fn target(name: &str) -> MenuTarget {
    MenuTarget { schema: "public".into(), name: name.into(), kind: MenuItemKind::Table }
  }

  #[test]
  fn first_load_opens_the_first_schema_tables_and_selects_the_first_table() {
    let (menu, _) = loaded_menu();
    assert_eq!(
      labels(&menu),
      ["public", "  tables", "    users", "    orders", "  views", "sales"]
    );
    assert_eq!(menu.selected, Some(NodeId::Object(target("users"))));
  }

  #[test]
  fn expanding_a_detail_loads_it_once_and_shows_its_children() {
    let (mut menu, mut rx) = loaded_menu();
    press(&mut menu, KeyCode::Char(' '));
    press(&mut menu, KeyCode::Char('j'));
    press(&mut menu, KeyCode::Enter);
    assert_eq!(
      rx.try_recv().unwrap(),
      Action::LoadMenuDetail(target("users"), ObjectDetail::Columns)
    );
    assert_eq!(menu.rows()[3].detail, "loading...");

    menu.set_detail(
      target("users"),
      ObjectDetail::Columns,
      Ok(Rows {
        headers: vec![],
        rows: vec![vec!["id".into(), "integer not null".into()]],
        rows_affected: None,
      }),
    );
    assert_eq!(labels(&menu)[4], "        id");
    press(&mut menu, KeyCode::Char(' '));
    press(&mut menu, KeyCode::Char(' '));
    assert!(rx.try_recv().is_err(), "a loaded detail is not fetched again");
  }

  #[test]
  fn left_collapses_then_walks_up_and_previews_need_an_object() {
    let (mut menu, mut rx) = loaded_menu();
    press(&mut menu, KeyCode::Left);
    assert_eq!(menu.selected, Some(NodeId::Group("public".into(), GroupKind::Tables)));
    press(&mut menu, KeyCode::Left);
    assert_eq!(labels(&menu).len(), 4);
    press(&mut menu, KeyCode::Char('d'));
    assert!(rx.try_recv().is_err());
    press(&mut menu, KeyCode::Right);
    press(&mut menu, KeyCode::Right);
    press(&mut menu, KeyCode::Char('d'));
    assert_eq!(
      rx.try_recv().unwrap(),
      Action::MenuPreview(MenuPreview::Definition, target("users"))
    );
  }

  #[test]
  fn search_shows_matches_with_their_ancestors_and_esc_reveals_the_choice() {
    let (mut menu, _) = loaded_menu();
    press(&mut menu, KeyCode::Char('/'));
    for c in "seq".chars() {
      press(&mut menu, KeyCode::Char(c));
    }
    assert_eq!(labels(&menu), ["sales", "  sequences", "    invoice_seq"]);
    assert_eq!(menu.selected_row().unwrap().label, "invoice_seq");
    press(&mut menu, KeyCode::Enter);
    press(&mut menu, KeyCode::Esc);
    assert_eq!(menu.selected_row().unwrap().label, "invoice_seq");
  }

  #[test]
  fn refresh_keeps_expansion_and_reloads_open_details() {
    let (mut menu, mut rx) = loaded_menu();
    press(&mut menu, KeyCode::Char(' '));
    press(&mut menu, KeyCode::Char('j'));
    press(&mut menu, KeyCode::Char(' '));
    rx.try_recv().unwrap();
    menu.set_table_list(Some(Ok(rows(&[("public", "users", "table")]))));
    assert_eq!(
      rx.try_recv().unwrap(),
      Action::LoadMenuDetail(target("users"), ObjectDetail::Columns)
    );
    assert_eq!(menu.selected_row().unwrap().label, "columns");
  }

  #[test]
  fn loading_skeleton_is_visible_before_the_menu_loads() {
    let mut menu = Menu::new();
    let mut terminal = ratatui::Terminal::new(ratatui::backend::TestBackend::new(40, 12)).unwrap();
    terminal
      .draw(|frame| menu.draw(frame, frame.area(), &app_state_with_focus(Focus::Menu)).unwrap())
      .unwrap();
    let rendered: String =
      terminal.backend().buffer().content.iter().map(|cell| cell.symbol()).collect();
    assert!(rendered.contains("loading..."));
    assert!(rendered.contains("██████████"));
  }

  #[test]
  fn failed_refresh_hides_skeleton_and_preserves_existing_menu() {
    let (mut menu, _) = loaded_menu();
    menu.set_table_list(None);
    assert!(menu.loading);
    menu.set_table_list(Some(Err(color_eyre::eyre::eyre!("refresh failed"))));
    assert!(!menu.loading);
    assert_eq!(menu.table_map["public"].tables, vec!["users", "orders"]);
  }

  #[test]
  fn loading_menu_ignores_hidden_inputs_except_refresh() {
    let (mut menu, mut rx) = loaded_menu();
    let selected = menu.selected.clone();
    menu.set_table_list(None);
    for code in [KeyCode::Down, KeyCode::Char('/'), KeyCode::Enter, KeyCode::Char('c')] {
      press(&mut menu, code);
    }
    menu
      .handle_mouse_events(
        crossterm::event::MouseEvent {
          kind: MouseEventKind::ScrollDown,
          column: 0,
          row: 0,
          modifiers: KeyModifiers::NONE,
        },
        &app_state_with_focus(Focus::Menu),
      )
      .unwrap();
    assert_eq!(menu.selected, selected);
    assert!(menu.search.is_none());
    assert!(rx.try_recv().is_err());
    press(&mut menu, KeyCode::Char('R'));
    assert_eq!(rx.try_recv().unwrap(), Action::LoadMenu);
  }

  #[test]
  fn paste_only_reaches_a_focused_search() {
    let (mut menu, _) = loaded_menu();
    menu.search = Some("ord".to_owned());
    let state = app_state_with_focus(Focus::Menu);
    menu.handle_events(Some(Event::Paste("x".into())), Vec::new(), &state).unwrap();
    assert_eq!(menu.search.as_deref(), Some("ord"));

    menu.search_focused = true;
    menu.handle_events(Some(Event::Paste("ers".into())), Vec::new(), &state).unwrap();
    assert_eq!(menu.search.as_deref(), Some("orders"));
    assert_eq!(menu.selected_row().unwrap().label, "orders");

    menu.loading = true;
    menu.handle_paste_events("s", &state).unwrap();
    assert_eq!(menu.search.as_deref(), Some("orders"));
  }
}
