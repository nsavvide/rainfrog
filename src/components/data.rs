use std::collections::VecDeque;

use color_eyre::eyre::{self, Result};
use crossterm::event::{KeyEvent, MouseEventKind};
use csv::Writer;
use ratatui::{prelude::*, symbols::scrollbar, widgets::*};
use ratatui_textarea::{Input, Key};
use sqlparser::ast::Statement;
use tokio::sync::mpsc::UnboundedSender;
use unicode_segmentation::UnicodeSegmentation;
use unicode_width::UnicodeWidthStr;

use super::{
  Frame, KeyHint, hint,
  scroll_table::{COLUMN_SPACING, ScrollDirection, ScrollTable, SelectionMode},
};
use crate::{
  action::Action,
  app::AppState,
  components::Component,
  config::Config,
  database::{Rows, header_to_vec, statement_type_string},
  edits::{CellView, PendingEdits},
  focus::Focus,
  utils::get_export_dir,
};

const MAX_COLUMN_WIDTH: u16 = 36;
const TITLE_CELL_PREVIEW_MAX_CHARS: usize = 96;

#[allow(clippy::large_enum_variant)]
#[derive(Default)]
pub enum DataState<'a> {
  #[default]
  Blank,
  Loading,
  NoResults,
  HasResults(Rows),
  Explain(Text<'a>),
  Error(eyre::Report),
  Cancelled,
  RowsAffected(u64),
  StatementCompleted(Statement),
}

#[derive(Clone, Debug)]
pub struct ExplainOffsets {
  pub y_offset: u16,
  pub x_offset: u16,
}

pub trait SettableDataTable<'a> {
  fn set_data_state(&mut self, data: Option<Result<Rows>>, statement_type: Option<Statement>);
  fn set_loading(&mut self);
  fn set_cancelled(&mut self);
}

pub trait DataComponent<'a>: Component + SettableDataTable<'a> {}
impl<'a, T> DataComponent<'a> for T where T: Component + SettableDataTable<'a> {}

#[derive(Default)]
pub struct Data<'a> {
  command_tx: Option<UnboundedSender<Action>>,
  config: Config,
  scrollable: ScrollTable<'a>,
  data_state: DataState<'a>,
  explain_scroll: Option<ExplainOffsets>,
  explain_width: u16,
  explain_height: u16,
  explain_max_x_offset: u16,
  explain_max_y_offset: u16,
  search_draft: Option<String>,
  search: Option<String>,
  search_matches: Vec<(usize, usize)>,
  search_index: Option<usize>,
  column_before_loading: Option<(Vec<String>, usize)>,
  edits: PendingEdits,
  // a one-off message in the title, cleared by the next key
  notice: Option<String>,
}

fn error_text(error: &eyre::Report) -> String {
  format!("{error:#}")
}

impl Data<'_> {
  pub fn new() -> Self {
    Data {
      command_tx: None,
      config: Config::default(),
      scrollable: ScrollTable::default(),
      data_state: DataState::Blank,
      explain_scroll: None,
      explain_width: 0,
      explain_height: 0,
      explain_max_x_offset: 0,
      explain_max_y_offset: 0,
      search_draft: None,
      search: None,
      search_matches: Vec::new(),
      search_index: None,
      column_before_loading: None,
      edits: PendingEdits::default(),
      notice: None,
    }
  }

  /// Sorting, filtering and paging keys, which only apply to rows that know their source.
  fn browse_action(&self, input: &Input, app_state: &AppState) -> Option<Action> {
    if input.ctrl || input.alt || app_state.browse.is_none() {
      return None;
    }
    let DataState::HasResults(rows) = &self.data_state else {
      return None;
    };
    let (x, y) = self.scrollable.get_cell_offsets();
    let column = rows.headers.get(x).map(|h| h.name.clone());
    let value = rows.rows.get(y).and_then(|r| r.get(x));
    if !self.edits.is_empty()
      && matches!(input.key, Key::Char('s' | '=' | '!' | 'f' | 'X' | ']' | '[' | '<' | '>'))
    {
      return Some(Action::Error("commit (c) or discard (U) your changes first".to_owned()));
    }
    match input.key {
      Key::Char('s') => column.map(Action::BrowseSort),
      Key::Char(c @ ('=' | '!')) => Some(Action::BrowseAddFilter(crate::browse::equals_clause(
        app_state.driver,
        &column?,
        value?,
        c == '!',
      ))),
      Key::Char('f') => Some(Action::RequestBrowseFilter),
      Key::Char('X') => Some(Action::BrowseClear),
      Key::Char(c @ (']' | '[')) => Some(Action::BrowsePage(c == ']', rows.rows.len())),
      Key::Char('<') => Some(Action::BrowseBack),
      Key::Char('>') => {
        let keys = app_state.browse.as_ref()?.keys.as_ref()?;
        let column = column?;
        let row = rows.rows.get(y)?;
        let values_for = |columns: &[String]| -> Option<Vec<String>> {
          columns
            .iter()
            .map(|c| {
              rows.headers.iter().position(|h| &h.name == c).and_then(|i| row.get(i)).cloned()
            })
            .collect()
        };
        if let Some(key) = keys.outgoing_for(&column) {
          return Some(Action::BrowseFollow(key.clone(), values_for(&key.columns)?));
        }
        let choices: Vec<_> = keys
          .incoming_for(&column)
          .into_iter()
          .filter_map(|key| Some((key.clone(), values_for(&key.columns)?)))
          .collect();
        match choices.len() {
          0 => None,
          1 => Some(Action::BrowseFollow(choices[0].0.clone(), choices[0].1.clone())),
          _ => Some(Action::BrowseChooseReference(choices)),
        }
      },
      _ => None,
    }
  }

  fn is_search_input(input: &Input) -> bool {
    match input.key {
      Key::Enter | Key::Esc => true,
      Key::Char(_) | Key::Backspace => !input.ctrl && !input.alt,
      _ => false,
    }
  }

  fn cell_matches(value: &str, search: Option<&str>) -> bool {
    search.is_some_and(|search| value.to_lowercase().contains(search))
  }

  fn rebuild_table(&mut self, rows: &Rows) {
    let search = self.search.as_deref();
    let row_spacing_enabled = self.config.settings.data_row_spacer.unwrap_or(false);
    let row_bottom_margin: u16 = if row_spacing_enabled { 1 } else { 0 };
    let header_height: u16 = 2;
    let data_row_offset = header_height.saturating_add(row_bottom_margin);
    let column_widths = self.column_widths(rows);
    let header_row = Row::new(
      rows
        .headers
        .iter()
        .enumerate()
        .map(|(index, h)| {
          let col_width = column_widths.get(index).copied().unwrap_or(MAX_COLUMN_WIDTH) as usize;
          let header_name = Self::clamp_render_text(&h.name, col_width);
          let header_type = Self::clamp_render_text(&h.type_name, col_width);
          Cell::from(format!("{header_name}\n{header_type}"))
        })
        .collect::<Vec<Cell>>(),
    )
    .height(header_height)
    .bottom_margin(row_bottom_margin);
    let row_count = rows.rows.len();
    let column_count = rows.headers.len();
    let edits = &self.edits;
    let empty_row = vec![String::new(); column_count];
    let value_rows = (0..row_count + edits.inserts.len()).map(|row_index| {
      let r = rows.rows.get(row_index).unwrap_or(&empty_row);
      Row::new(
        r.iter()
          .enumerate()
          .map(|(index, value)| {
            let col_width = column_widths.get(index).copied().unwrap_or(MAX_COLUMN_WIDTH) as usize;
            let text = |value: &str| Cell::from(Self::clamp_render_text(value, col_width));
            match edits.cell(row_index, index, row_count) {
              CellView::Unchanged if Self::cell_matches(value, search) => {
                text(value).style(Style::default().fg(Color::Black).bg(Color::Yellow))
              },
              CellView::Unchanged => text(value),
              CellView::Changed(new) => text(new.as_deref().unwrap_or("NULL"))
                .style(Style::default().fg(Color::Black).bg(Color::LightYellow)),
              CellView::Deleted => text(value)
                .style(Style::default().fg(Color::Red).add_modifier(Modifier::CROSSED_OUT)),
              CellView::Inserted(Some(new)) => text(new.as_deref().unwrap_or("NULL"))
                .style(Style::default().fg(Color::Black).bg(Color::LightGreen)),
              CellView::Inserted(None) => {
                text("DEFAULT").style(Style::default().fg(Color::Green).dim())
              },
            }
          })
          .collect::<Vec<Cell>>(),
      )
      .bottom_margin(row_bottom_margin)
    });
    let buf_table = Table::new(value_rows, column_widths.clone())
      .header(header_row)
      .style(Style::default())
      .column_spacing(COLUMN_SPACING)
      .row_highlight_style(Style::default().fg(Color::LightBlue).reversed().bold());
    self.scrollable.set_table(
      buf_table,
      column_widths,
      rows.rows.len() + self.edits.inserts.len(),
      data_row_offset,
    );
  }

  /// Redraws the grid after the staged edits changed.
  fn refresh_edits(&mut self) {
    if let DataState::HasResults(rows) = std::mem::take(&mut self.data_state) {
      self.rebuild_table(&rows);
      self.data_state = DataState::HasResults(rows);
    }
  }

  /// Staging keys: changes collect in the grid until `c` shows and runs their SQL.
  fn edit_key(&mut self, input: &Input, app_state: &AppState) -> Result<bool> {
    if input.ctrl
      || input.alt
      || !matches!(input.key, Key::Char('i' | 'x' | 'd' | 'o' | 'u' | 'U' | 'c'))
    {
      return Ok(false);
    }
    let DataState::HasResults(rows) = &self.data_state else {
      return Ok(false);
    };
    let Some(browse) = app_state.browse.as_ref().filter(|b| b.table_name().is_some()) else {
      self.notice = Some("only tables opened from the schema panel can be edited".to_owned());
      return Ok(true);
    };
    let Some(keys) = &browse.keys else {
      self.notice = Some("still loading the table's keys".to_owned());
      return Ok(true);
    };
    let (x, y) = self.scrollable.get_cell_offsets();
    let row_count = rows.rows.len();
    let existing_row = y < row_count;
    let needs_key = existing_row && matches!(input.key, Key::Char('i' | 'x' | 'd'));
    if needs_key && keys.primary.is_empty() {
      self.notice =
        Some("no primary key: existing rows are read-only, o still adds rows".to_owned());
      return Ok(true);
    }
    let tx = self.command_tx.clone().unwrap();
    match input.key {
      Key::Char('i') => {
        let column = rows.headers.get(x).map(|h| h.name.clone()).unwrap_or_default();
        let current = match self.edits.cell(y, x, row_count) {
          CellView::Changed(v) | CellView::Inserted(Some(v)) => v,
          CellView::Inserted(None) => None,
          _ => rows.rows.get(y).and_then(|r| r.get(x)).filter(|v| *v != "NULL").cloned(),
        };
        tx.send(Action::RequestCellEdit(column, current.unwrap_or_default()))?;
        return Ok(true);
      },
      Key::Char('x') => self.edits.set(y, x, None, row_count),
      Key::Char('d') => self.edits.toggle_delete(y, row_count),
      Key::Char('o') => {
        let row = self.edits.add_row(row_count);
        self.refresh_edits();
        self.scrollable.select_cell(x, row);
        return Ok(true);
      },
      Key::Char('u') => self.edits.undo_cell(y, x, row_count),
      Key::Char('U') => self.edits = PendingEdits::default(),
      Key::Char('c') => {
        if self.edits.is_empty() {
          self.notice = Some("nothing to commit".to_owned());
          return Ok(true);
        }
        let headers = header_to_vec(&rows.headers);
        let table = browse.table_ref().unwrap_or_default();
        match self.edits.statements(app_state.driver, &table, &headers, &keys.primary, &rows.rows) {
          Ok(statements) => tx.send(Action::RequestApplyEdits(statements))?,
          Err(e) => self.notice = Some(e),
        }
        return Ok(true);
      },
      _ => return Ok(false),
    }
    self.refresh_edits();
    Ok(true)
  }

  fn commit_search(&mut self) {
    let draft = self.search_draft.take().unwrap_or_default().to_lowercase();
    if !matches!(self.data_state, DataState::HasResults(_)) {
      return;
    }
    let DataState::HasResults(rows) = std::mem::take(&mut self.data_state) else {
      unreachable!();
    };
    self.search = (!draft.is_empty()).then_some(draft);
    self.search_matches = rows
      .rows
      .iter()
      .enumerate()
      .flat_map(|(row, values)| {
        let search = self.search.as_deref();
        values
          .iter()
          .enumerate()
          .filter(move |(_, value)| Self::cell_matches(value, search))
          .map(move |(col, _)| (row, col))
      })
      .collect();
    self.search_index = None;
    self.rebuild_table(&rows);
    self.data_state = DataState::HasResults(rows);
    self.jump_to_match(false);
  }

  fn clear_search(&mut self) {
    if self.search.take().is_none() {
      return;
    }
    self.search_matches.clear();
    self.search_index = None;
    if let DataState::HasResults(rows) = std::mem::take(&mut self.data_state) {
      self.rebuild_table(&rows);
      self.data_state = DataState::HasResults(rows);
    }
  }

  fn jump_to_match(&mut self, backward: bool) {
    if self.search_matches.is_empty() {
      return;
    }
    let (col, row) = self.scrollable.get_cell_offsets();
    let cursor = (row, col);
    let index = match self.search_index {
      // the cursor is still on the current match: step from it
      Some(i) if self.search_matches[i] == cursor => {
        let n = self.search_matches.len();
        if backward { (i + n - 1) % n } else { (i + 1) % n }
      },
      _ if backward => self
        .search_matches
        .iter()
        .rposition(|m| *m < cursor)
        .unwrap_or(self.search_matches.len() - 1),
      _ => self.search_matches.iter().position(|m| *m >= cursor).unwrap_or(0),
    };
    let (row, col) = self.search_matches[index];
    self.search_index = Some(index);
    self.scrollable.select_cell(col, row);
    self.scrollable.transition_selection_mode(Some(SelectionMode::Cell));
  }

  fn search_title(&self) -> String {
    if let Some(draft) = &self.search_draft {
      return format!(" / {draft}█ ");
    }
    let Some(search) = &self.search else {
      return String::new();
    };
    match (self.search_index, self.search_matches.len()) {
      (_, 0) => format!(" [/{search}: no matches] "),
      (Some(i), n) => format!(" [/{search}: match {} of {n}, n/N] ", i + 1),
      (None, n) => format!(" [/{search}: {n} matches, n/N] "),
    }
  }

  pub fn scroll(&mut self, direction: ScrollDirection) {
    if let DataState::Explain(_) = self.data_state {
      if let Some(offsets) = self.explain_scroll.clone() {
        match direction {
          ScrollDirection::Up => {
            self.explain_scroll = Some(ExplainOffsets {
              y_offset: offsets.y_offset.saturating_sub(1),
              x_offset: offsets.x_offset,
            });
          },
          ScrollDirection::Down => {
            self.explain_scroll = Some(ExplainOffsets {
              y_offset: offsets.y_offset.saturating_add(1),
              x_offset: offsets.x_offset,
            });
          },
          ScrollDirection::Left => {
            self.explain_scroll = Some(ExplainOffsets {
              y_offset: offsets.y_offset,
              x_offset: offsets.x_offset.saturating_sub(2),
            });
          },
          ScrollDirection::Right => {
            self.explain_scroll = Some(ExplainOffsets {
              y_offset: offsets.y_offset,
              x_offset: offsets.x_offset.saturating_add(2),
            });
          },
        };
      }
    } else if let DataState::HasResults(_) = self.data_state {
      self.scrollable.scroll(direction);
    }
  }

  pub fn top(&mut self) {
    if let DataState::Explain(_) = self.data_state {
      match self.explain_scroll {
        Some(ExplainOffsets { x_offset, .. }) => {
          self.explain_scroll = Some(ExplainOffsets { y_offset: 0, x_offset });
        },
        _ => {
          self.explain_scroll = Some(ExplainOffsets { y_offset: 0, x_offset: 0 });
        },
      }
    } else if let DataState::HasResults(_) = self.data_state {
      self.scrollable.top_row();
    }
  }

  pub fn bottom(&mut self) {
    if let DataState::Explain(_) = self.data_state {
      match self.explain_scroll {
        Some(ExplainOffsets { x_offset, .. }) => {
          self.explain_scroll =
            Some(ExplainOffsets { y_offset: self.explain_max_y_offset, x_offset });
        },
        _ => {
          self.explain_scroll =
            Some(ExplainOffsets { y_offset: self.explain_max_y_offset, x_offset: 0 });
        },
      }
    } else if let DataState::HasResults(_) = self.data_state {
      self.scrollable.bottom_row();
    }
  }

  pub fn left(&mut self) {
    if let DataState::Explain(_) = self.data_state {
      match self.explain_scroll {
        Some(ExplainOffsets { y_offset, .. }) => {
          self.explain_scroll = Some(ExplainOffsets { y_offset, x_offset: 0 });
        },
        _ => {
          self.explain_scroll = Some(ExplainOffsets { y_offset: 0, x_offset: 0 });
        },
      }
    } else if let DataState::HasResults(_) = self.data_state {
      self.scrollable.first_column();
    }
  }

  pub fn right(&mut self) {
    if let DataState::Explain(_) = self.data_state {
      match self.explain_scroll {
        Some(ExplainOffsets { y_offset, .. }) => {
          self.explain_scroll =
            Some(ExplainOffsets { y_offset, x_offset: self.explain_max_x_offset });
        },
        _ => {
          self.explain_scroll =
            Some(ExplainOffsets { y_offset: 0, x_offset: self.explain_max_x_offset });
        },
      }
    } else if let DataState::HasResults(_) = self.data_state {
      self.scrollable.last_column();
    }
  }

  fn column_widths(&self, rows: &Rows) -> Vec<u16> {
    if self.config.settings.data_compact_columns.unwrap_or(false) {
      Self::compact_column_widths(rows)
    } else {
      vec![MAX_COLUMN_WIDTH; rows.headers.len()]
    }
  }

  fn compact_column_widths(rows: &Rows) -> Vec<u16> {
    let column_count = rows.headers.len();
    if column_count == 0 {
      return Vec::new();
    }
    let mut widths = vec![0_usize; column_count];
    for (index, header) in rows.headers.iter().enumerate() {
      widths[index] =
        Self::cell_display_width(&header.name).max(Self::cell_display_width(&header.type_name));
    }
    for row in &rows.rows {
      for (index, value) in row.iter().enumerate().take(column_count) {
        widths[index] = widths[index].max(Self::cell_display_width(value));
      }
    }
    widths
      .into_iter()
      .map(|len| {
        let len_with_padding = len.saturating_add(1);
        let clamped = std::cmp::min(len_with_padding, MAX_COLUMN_WIDTH as usize);
        std::cmp::max(1, clamped) as u16
      })
      .collect()
  }

  fn cell_display_width(value: &str) -> usize {
    // stop once the cap is reached: a TEXT or JSON cell can be far longer than
    // any column we will ever draw, and only the capped value is used
    let mut width = 0_usize;
    for grapheme in value.graphemes(true) {
      width = width.saturating_add(grapheme.width());
      if width >= MAX_COLUMN_WIDTH as usize {
        return MAX_COLUMN_WIDTH as usize;
      }
    }
    width
  }

  fn clamp_render_text(value: &str, max_width: usize) -> String {
    if max_width == 0 || value.is_empty() {
      return String::new();
    }
    let mut width_seen = 0_usize;
    // measure per grapheme, not per char: a ZWJ sequence such as a family emoji
    // is one glyph whose width is less than the sum of its parts, and splitting
    // it would drop the rest of the value
    for (idx, grapheme) in value.grapheme_indices(true) {
      let grapheme_width = grapheme.width();
      if width_seen.saturating_add(grapheme_width) > max_width {
        return value[..idx].to_owned();
      }
      width_seen = width_seen.saturating_add(grapheme_width);
    }
    value.to_owned()
  }

  fn preview_text(value: &str, max_chars: usize) -> String {
    if max_chars == 0 || value.is_empty() {
      return String::new();
    }
    let mut chars_seen = 0_usize;
    for (idx, _) in value.char_indices() {
      if chars_seen == max_chars {
        let mut preview = value[..idx].to_owned();
        preview.push_str("...");
        return preview;
      }
      chars_seen = chars_seen.saturating_add(1);
    }
    value.to_owned()
  }
}

impl<'a> SettableDataTable<'a> for Data<'a> {
  fn set_data_state(&mut self, data: Option<Result<Rows>>, statement_type: Option<Statement>) {
    // a re-sorted or re-filtered result keeps the cursor on the same column
    let previous_column = match (self.column_before_loading.take(), &data) {
      (Some((headers, column)), Some(Ok(new))) if headers == header_to_vec(&new.headers) => {
        Some(column)
      },
      _ => None,
    };
    self.edits = PendingEdits::default();
    self.notice = None;
    self.explain_width = 0;
    self.explain_height = 0;
    self.explain_max_x_offset = 0;
    self.explain_max_y_offset = 0;
    self.explain_scroll = None;
    self.scrollable = ScrollTable::default();
    self.search_draft = None;
    self.search = None;
    self.search_matches.clear();
    self.search_index = None;
    match data {
      Some(Ok(rows)) => {
        if rows.rows.is_empty() && rows.rows_affected.is_some_and(|n| n > 0) {
          self.data_state = DataState::RowsAffected(rows.rows_affected.unwrap());
        } else if rows.rows.is_empty()
          && statement_type.is_some()
          && !matches!(statement_type, Some(Statement::Query(_)))
        {
          self.data_state = DataState::StatementCompleted(statement_type.unwrap());
        } else if rows.rows.is_empty() {
          self.data_state = DataState::NoResults;
        } else if matches!(statement_type, Some(Statement::Explain { .. })) {
          self.explain_width =
            rows.rows.iter().fold(0_u16, |acc, r| acc.max(r.join(" ").len() as u16));
          self.explain_height = rows.rows.len() as u16;
          self.explain_scroll = Some(ExplainOffsets { y_offset: 0, x_offset: 0 });
          self.data_state =
            DataState::Explain(Text::from_iter(rows.rows.iter().map(|r| plan_line(r.join(" ")))));
        } else {
          self.rebuild_table(&rows);
          if let Some(column) = previous_column {
            self.scrollable.select_cell(column, 0);
          }
          self.data_state = DataState::HasResults(rows);
        }
      },
      Some(Err(e)) => {
        self.data_state = DataState::Error(e);
      },
      _ => {
        self.data_state = DataState::Blank;
      },
    }
  }

  fn set_loading(&mut self) {
    if let DataState::HasResults(rows) = &self.data_state {
      self.column_before_loading =
        Some((header_to_vec(&rows.headers), self.scrollable.get_cell_offsets().0));
    }
    self.data_state = DataState::Loading;
  }

  fn set_cancelled(&mut self) {
    self.data_state = DataState::Cancelled;
  }
}

impl Component for Data<'_> {
  fn key_hints(&self) -> Vec<KeyHint> {
    use crossterm::event::KeyCode;
    vec![
      KeyHint::new(KeyCode::Enter, "select row / cell"),
      hint('s', "sort by column (asc/desc/off)"),
      hint('f', "filter (where clause)"),
      hint('=', "filter by cell value"),
      hint('y', "copy selection"),
      hint('/', "search"),
      hint('!', "exclude cell value"),
      hint('X', "clear filter and sort"),
      hint('i', "edit cell"),
      hint('o', "add row"),
      hint('d', "delete row (toggle)"),
      hint('x', "set cell to NULL"),
      hint('u', "undo staged cell / row"),
      hint('U', "discard all staged changes"),
      hint('c', "review and commit changes"),
      hint('>', "follow foreign key / referencing rows"),
      hint('<', "back"),
      hint(']', "next page"),
      hint('[', "previous page"),
      hint('F', "fullscreen"),
      hint('P', "export csv"),
      hint('Y', "copy all rows"),
      hint('v', "select cell"),
      hint('V', "select row"),
      hint('n', "next match"),
      hint('N', "previous match"),
      hint('w', "next column"),
      hint('b', "previous column"),
      hint('0', "first column"),
      hint('$', "last column"),
      hint('g', "top"),
      hint('G', "bottom"),
      KeyHint::new(KeyCode::Esc, "clear selection and search"),
    ]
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
    if app_state.focus != Focus::Data {
      return Ok(None);
    }
    match mouse.kind {
      MouseEventKind::ScrollDown => {
        self.scroll(ScrollDirection::Down);
      },
      MouseEventKind::ScrollUp => {
        self.scroll(ScrollDirection::Up);
      },
      MouseEventKind::ScrollLeft => {
        self.scroll(ScrollDirection::Left);
      },
      MouseEventKind::ScrollRight => {
        self.scroll(ScrollDirection::Right);
      },
      _ => {},
    };
    Ok(None)
  }

  fn captures_key(&self, key: KeyEvent) -> bool {
    self.search_draft.is_some() && Self::is_search_input(&Input::from(key))
  }

  fn handle_key_events(&mut self, key: KeyEvent, app_state: &AppState) -> Result<Option<Action>> {
    if app_state.focus != Focus::Data {
      return Ok(None);
    }
    let input = Input::from(key);
    if let Some(draft) = &mut self.search_draft {
      match input.key {
        _ if !Self::is_search_input(&input) => {},
        Key::Char(c) => draft.push(c),
        Key::Backspace => {
          draft.pop();
        },
        Key::Esc => self.search_draft = None,
        Key::Enter => self.commit_search(),
        _ => {},
      }
      return Ok(None);
    }
    self.notice = None;
    if let Some(action) = self.browse_action(&input, app_state) {
      match action {
        Action::Error(message) => self.notice = Some(message),
        action => self.command_tx.clone().unwrap().send(action)?,
      }
      return Ok(None);
    }
    if self.edit_key(&input, app_state)? {
      return Ok(None);
    }
    match input {
      Input { key: Key::Char('/'), ctrl: false, alt: false, .. }
        if matches!(self.data_state, DataState::HasResults(_)) =>
      {
        self.search_draft = Some(String::new());
      },
      Input { key: Key::Char('n'), ctrl: false, alt: false, .. } => self.jump_to_match(false),
      Input { key: Key::Char('N'), ctrl: false, alt: false, .. } => self.jump_to_match(true),
      Input { key: Key::Char('F'), .. } => {
        self.command_tx.clone().unwrap().send(Action::ToggleDataFullscreen)?;
      },
      Input { key: Key::Char('P'), .. } => {
        if let DataState::HasResults(rows) = &self.data_state {
          self
            .command_tx
            .clone()
            .unwrap()
            .send(Action::RequestExportData(rows.rows.len() as i64))?;
        }
      },
      Input { key: Key::Right, .. } | Input { key: Key::Char('l'), .. } => {
        self.scroll(ScrollDirection::Right);
      },
      Input { key: Key::Left, .. } | Input { key: Key::Char('h'), .. } => {
        self.scroll(ScrollDirection::Left);
      },
      Input { key: Key::Down, .. } | Input { key: Key::Char('j'), .. } => {
        self.scroll(ScrollDirection::Down);
      },
      Input { key: Key::Up, .. } | Input { key: Key::Char('k'), .. } => {
        self.scroll(ScrollDirection::Up);
      },
      Input { key: Key::Char('e'), .. } | Input { key: Key::Char('w'), .. } => {
        self.scrollable.next_column();
      },
      Input { key: Key::Char('b'), ctrl: false, .. } => {
        self.scrollable.prev_column();
      },
      Input { key: Key::Char('g'), .. } => {
        self.top();
      },
      Input { key: Key::Char('G'), .. } => {
        self.bottom();
      },
      Input { key: Key::Char('0'), .. } => {
        self.left();
      },
      Input { key: Key::Char('$'), .. } => {
        self.right();
      },
      Input { key: Key::Char('{'), .. }
      | Input { key: Key::Char('b'), ctrl: true, .. }
      | Input { key: Key::PageUp, .. } => {
        self.scrollable.pg_up();
      },
      Input { key: Key::Char('}'), .. }
      | Input { key: Key::Char('f'), ctrl: true, .. }
      | Input { key: Key::PageDown, .. } => {
        self.scrollable.pg_down();
      },
      Input { key: Key::Char('v'), .. } => {
        self.scrollable.transition_selection_mode(Some(SelectionMode::Cell));
      },
      Input { key: Key::Char('V'), .. } => {
        self.scrollable.transition_selection_mode(Some(SelectionMode::Row));
      },
      Input { key: Key::Enter, .. } => {
        match self.scrollable.get_selection_mode() {
          Some(SelectionMode::Row) => {
            self.scrollable.transition_selection_mode(Some(SelectionMode::Cell));
          },
          None | Some(SelectionMode::Copied) => {
            self.scrollable.transition_selection_mode(Some(SelectionMode::Row));
          },
          _ => {},
        };
      },
      Input { key: Key::Backspace, .. } => {
        match self.scrollable.get_selection_mode() {
          Some(SelectionMode::Row) => {
            self.scrollable.transition_selection_mode(None);
          },
          Some(SelectionMode::Cell) => {
            self.scrollable.transition_selection_mode(Some(SelectionMode::Row));
          },
          _ => {},
        };
      },
      Input { key: Key::Char('y'), .. } => {
        if let DataState::HasResults(Rows { rows, .. }) = &self.data_state {
          let should_render_as_paragraph =
            rows.len() == 1 && rows.first().is_some_and(|row| row.len() == 1);
          if should_render_as_paragraph {
            let cell = rows.first().and_then(|row| row.first()).cloned().unwrap_or_default();
            self.command_tx.clone().unwrap().send(Action::CopyData(cell))?;
            self.scrollable.transition_selection_mode(Some(SelectionMode::Copied));
          } else {
            let (x, y) = self.scrollable.get_cell_offsets();
            let Some(row) = rows.get(y) else {
              return Ok(None);
            };
            match self.scrollable.get_selection_mode() {
              Some(SelectionMode::Row) => {
                let row_string = row.join(", ");
                self.command_tx.clone().unwrap().send(Action::CopyData(row_string))?;
                self.scrollable.transition_selection_mode(Some(SelectionMode::Copied));
              },
              Some(SelectionMode::Cell) => {
                if let Some(cell) = row.get(x) {
                  self.command_tx.clone().unwrap().send(Action::CopyData(cell.clone()))?;
                  self.scrollable.transition_selection_mode(Some(SelectionMode::Copied));
                }
              },
              _ => {},
            }
          }
        } else if let DataState::Explain(text) = &self.data_state {
          self.command_tx.clone().unwrap().send(Action::CopyData(text.to_string()))?;
          self.scrollable.transition_selection_mode(Some(SelectionMode::Copied));
        } else if let DataState::Error(err) = &self.data_state {
          self.command_tx.clone().unwrap().send(Action::CopyData(error_text(err)))?;
          self.scrollable.transition_selection_mode(Some(SelectionMode::Copied));
        }
      },
      Input { key: Key::Char('Y'), .. } => {
        if let DataState::HasResults(rows) = &self.data_state {
          self.command_tx.clone().unwrap().send(Action::RequestYankAll(rows.rows.len() as i64))?;
        }
      },
      Input { key: Key::Esc, .. } => {
        self.scrollable.transition_selection_mode(None);
        self.clear_search();
      },
      _ => {},
    };
    Ok(None)
  }

  fn update(&mut self, action: Action, app_state: &AppState) -> Result<Option<Action>> {
    if app_state.focus != Focus::Data {
      self.search_draft = None;
    }
    match &action {
      Action::StageCellEdit(value) => {
        if let DataState::HasResults(rows) = &self.data_state {
          let (x, y) = self.scrollable.get_cell_offsets();
          self.edits.set(y, x, Some(value.clone()), rows.rows.len());
          self.refresh_edits();
        }
        return Ok(None);
      },
      Action::EditsApplied => {
        self.edits = PendingEdits::default();
        self.refresh_edits();
        return Ok(None);
      },
      _ => {},
    }
    if let Action::Query(query, confirmed, bypass) = action {
      self.scrollable.reset_scroll();
    } else if let Action::ExportData(format) = action {
      let DataState::HasResults(rows) = &self.data_state else {
        self.command_tx.clone().unwrap().send(Action::ExportDataFinished)?;
        return Ok(None);
      };
      let name =
        format!("rainfrog_export_{}_rows_{}.csv", rows.rows.len(), chrono::Utc::now().timestamp());
      let mut writer = Writer::from_path(get_export_dir().join(name))?;
      writer.write_record(header_to_vec(&rows.headers))?;
      for row in &rows.rows {
        writer.write_record(row)?;
      }
      writer.flush()?;
      self.command_tx.clone().unwrap().send(Action::ExportDataFinished)?;
    } else if let Action::YankAll = action {
      let DataState::HasResults(rows) = &self.data_state else {
        return Ok(None);
      };
      let table_for_yank = TableForYank::new(rows, app_state).yank();
      self.command_tx.clone().unwrap().send(Action::CopyData(table_for_yank))?;
      self.scrollable.transition_selection_mode(Some(SelectionMode::Copied));
    }
    Ok(None)
  }

  fn draw(&mut self, f: &mut Frame<'_>, area: Rect, app_state: &AppState) -> Result<()> {
    let focused = app_state.focus == Focus::Data;
    let focus_hint = Focus::Data.panel_number().map_or_else(String::new, |n| format!("[{n}] "));

    let mut block = Block::default().borders(Borders::ALL).border_style(if focused {
      Style::new().green()
    } else {
      Style::new().dim()
    });

    let inner_area = block.inner(area);

    self.explain_max_x_offset = self.explain_width.saturating_sub(inner_area.width);
    self.explain_max_y_offset = self.explain_height.saturating_sub(inner_area.height);
    if let Some(ExplainOffsets { y_offset, x_offset }) = self.explain_scroll {
      self.explain_scroll = Some(ExplainOffsets {
        y_offset: y_offset.min(self.explain_max_y_offset),
        x_offset: x_offset.min(self.explain_max_x_offset),
      });
    }

    if let DataState::HasResults(Rows { rows, headers, .. }) = &self.data_state {
      let (x, y) = self.scrollable.get_cell_offsets();
      let empty_row = Vec::new();
      let row = rows.get(y).unwrap_or(&empty_row);
      let title_string = match self.scrollable.get_selection_mode() {
        Some(SelectionMode::Row) => {
          format!(" {focus_hint}󰆼 results (row {} of {})", y.saturating_add(1), rows.len())
        },
        Some(SelectionMode::Cell) => {
          let cell = row
            .get(x)
            .map(|c| Self::preview_text(c, TITLE_CELL_PREVIEW_MAX_CHARS))
            .unwrap_or_default();
          format!(
            " {focus_hint}󰆼 results (row {} of {}) - {} ",
            y.saturating_add(1),
            rows.len(),
            cell
          )
        },
        Some(SelectionMode::Copied) => {
          format!(" {focus_hint}󰆼 results ({} rows) - copied! ", rows.len())
        },
        _ => format!(" {focus_hint}󰆼 results ({} rows)", rows.len()),
      };
      let column = headers.get(x).map(|h| h.name.as_str()).unwrap_or_default();
      let key_hint = app_state.browse.as_ref().and_then(|b| b.keys.as_ref()).and_then(|keys| {
        if let Some(key) = keys.outgoing_for(column) {
          return Some(format!("→ {} (>)", key.describe()));
        }
        let incoming = keys.incoming_for(column);
        (!incoming.is_empty()).then(|| format!("← {} referencing (>)", incoming.len()))
      });
      let browse = app_state
        .browse
        .as_ref()
        .map(|b| b.describe(rows.len()))
        .into_iter()
        .chain(key_hint)
        .filter(|d| !d.is_empty())
        .collect::<Vec<_>>()
        .join(" · ");
      let staged = (!self.edits.is_empty())
        .then(|| format!("staged: {} (c: review & commit, U: discard)", self.edits.summary()));
      let browse = [Some(browse), staged, self.notice.clone()]
        .into_iter()
        .flatten()
        .filter(|part| !part.is_empty())
        .collect::<Vec<_>>()
        .join(" · ");
      let browse = if browse.is_empty() { browse } else { format!(" · {browse} ") };
      block = block.title(title_string + &browse + &self.search_title());
    } else {
      let title_string = match self.scrollable.get_selection_mode() {
        Some(SelectionMode::Copied) => format!(" {focus_hint}󰆼 results - copied! "),
        _ => format!(" {focus_hint}󰆼 results"),
      };
      block = block.title(title_string);
    }

    match &self.data_state {
      DataState::NoResults => {
        f.render_widget(Paragraph::new("no results").wrap(Wrap { trim: false }).block(block), area);
      },
      DataState::StatementCompleted(statement) => {
        f.render_widget(
          Paragraph::new(format!(
            "{} statement completed",
            statement_type_string(Some(statement.clone()))
          ))
          .wrap(Wrap { trim: false })
          .block(block),
          area,
        );
      },
      DataState::RowsAffected(n) => {
        f.render_widget(
          Paragraph::new(format!("{} row{} affected", n, if *n == 1_u64 { "" } else { "s" }))
            .wrap(Wrap { trim: false })
            .block(block),
          area,
        );
      },
      DataState::Blank => {
        f.render_widget(Paragraph::new("").wrap(Wrap { trim: false }).block(block), area);
      },
      DataState::Explain(text) => {
        let mut paragraph = Paragraph::new(text.clone()).block(block);
        if let Some(offsets) = self.explain_scroll.clone() {
          paragraph = paragraph.scroll((offsets.y_offset, offsets.x_offset));
          f.render_widget(paragraph, area);
          let vertical_scrollbar =
            Scrollbar::new(ScrollbarOrientation::VerticalRight).symbols(scrollbar::VERTICAL);
          let mut vertical_scrollbar_state =
            ScrollbarState::new(self.explain_max_y_offset as usize)
              .position(offsets.y_offset as usize);
          let horizontal_scrollbar = Scrollbar::new(ScrollbarOrientation::HorizontalBottom)
            .symbols(scrollbar::HORIZONTAL)
            .thumb_symbol("▀");
          let mut horizontal_scrollbar_state =
            ScrollbarState::new(self.explain_max_x_offset as usize)
              .position(offsets.x_offset as usize);
          match (self.explain_max_x_offset, self.explain_max_y_offset) {
            (0, 0) => {},
            (0, y) => {
              f.render_stateful_widget(
                vertical_scrollbar,
                area.inner(Margin { vertical: 1, horizontal: 0 }),
                &mut vertical_scrollbar_state,
              );
            },
            (x, 0) => {
              f.render_stateful_widget(
                horizontal_scrollbar,
                area.inner(Margin { vertical: 0, horizontal: 1 }),
                &mut horizontal_scrollbar_state,
              );
            },
            (x, y) => {
              f.render_stateful_widget(
                vertical_scrollbar,
                area.inner(Margin { vertical: 1, horizontal: 0 }),
                &mut vertical_scrollbar_state,
              );
              f.render_stateful_widget(
                horizontal_scrollbar,
                area.inner(Margin { vertical: 0, horizontal: 1 }),
                &mut horizontal_scrollbar_state,
              );
            },
          };
        }
      },
      DataState::HasResults(rows) => {
        let should_render_as_paragraph = rows.headers.len() == 1
          && rows.rows.len() == 1
          && rows.rows.first().is_some_and(|row| row.len() == 1);
        if should_render_as_paragraph {
          let header = rows.headers.first();
          let column_name = header.map(|h| h.name.clone()).unwrap_or_else(|| "column".to_owned());
          let column_type =
            header.map(|h| h.type_name.clone()).unwrap_or_else(|| "unknown".to_owned());
          let value = rows.rows.first().and_then(|row| row.first()).cloned().unwrap_or_default();
          let paragraph_text = format!("{column_name}\n{column_type}\n\n{value}");
          f.render_widget(
            Paragraph::new(paragraph_text).wrap(Wrap { trim: false }).block(block),
            area,
          );
        } else {
          self.scrollable.block(block);
          self.scrollable.draw(f, area, app_state)?;
        }
      },
      DataState::Error(e) => {
        f.render_widget(
          Paragraph::new(error_text(e))
            .style(Style::default().fg(Color::Red))
            .wrap(Wrap { trim: true })
            .block(block),
          area,
        );
      },
      DataState::Loading => {
        f.render_widget(
          Paragraph::new(Text::from("loading...").fg(Color::Green))
            .wrap(Wrap { trim: false })
            .block(block),
          area,
        );
      },
      DataState::Cancelled => {
        f.render_widget(
          Paragraph::new(Text::from("query cancelled.").fg(Color::Yellow))
            .wrap(Wrap { trim: false })
            .block(block),
          area,
        );
      },
    }

    Ok(())
  }
}

struct TableForYank {
  sql: Vec<String>,
  table: Vec<VecDeque<String>>,
}

impl TableForYank {
  fn new(rows: &Rows, app_state: &AppState) -> Self {
    // history can be empty here: it is cleared with [D] in the history pane
    // while the results of the last query are still on screen
    let sql = app_state.history.first().map(|entry| entry.query_lines.clone()).unwrap_or_default();

    let headers: &Vec<String> = &rows.headers.iter().map(|h| h.name.clone()).collect();
    let rows = &rows.rows;

    let table = Self::to_columns(headers, rows);

    Self { sql, table }
  }

  fn yank(&mut self) -> String {
    let last_index = self.table.len() - 1;
    self
      .table
      .iter_mut()
      .enumerate()
      .for_each(|(index, col)| Self::format_column(col, index, last_index));

    let mut buff = String::new();

    for statement in &self.sql {
      buff.push_str(statement);
      buff.push('\n');
    }

    if !self.sql.is_empty() {
      buff.push('\n');
    }

    while let Some(col) = self.table.first() {
      if col.is_empty() {
        break;
      }

      for col in &mut self.table {
        if let Some(cell) = col.pop_front() {
          buff.push_str(&cell);
        }
      }
      buff.push('\n');
    }

    buff
  }

  fn format_column(col: &mut VecDeque<String>, index: usize, last_index: usize) {
    let width = col.iter().map(|s| s.width()).max().unwrap_or(1) + 1;

    let format_cell = |s: &str| {
      let prefix = if index == 0 { "" } else { "| " };
      let padding = if index == last_index {
        " ".repeat(0)
      } else {
        " ".repeat(width.saturating_sub(s.width()))
      };
      format!("{prefix}{s}{padding}")
    };

    col.iter_mut().for_each(|s| *s = format_cell(s));

    if let Some(header) = col.pop_front() {
      let div = if index == 0 {
        "-".repeat(width + if index == 0 { 0 } else { 1 })
      } else {
        format!("+{}", "-".repeat(width + 1))
      };
      col.push_front(div);
      col.push_front(header);
    }
  }

  fn to_columns(headers: &[String], rows: &[Vec<String>]) -> Vec<VecDeque<String>> {
    headers
      .iter()
      .enumerate()
      .map(|(i, h)| {
        let mut col: VecDeque<String> = VecDeque::from([h.clone()]);
        rows.iter().filter_map(|row| row.get(i)).cloned().for_each(|v| col.push_back(v));
        col
      })
      .collect()
  }
}

/// Colours one line of a query plan: plan nodes stand out, full scans warn, and costs and
/// timings fade so the shape of the plan reads first.
fn plan_line(line: String) -> Line<'static> {
  let warn = ["Seq Scan", "SCAN ", "Nested Loop", "Sort Method: external", "Disk:", "FULL"]
    .iter()
    .any(|w| line.contains(w));
  let node_style =
    if warn { Style::new().fg(Color::Yellow).bold() } else { Style::new().fg(Color::Cyan).bold() };
  let indent = line.len() - line.trim_start().len();
  let (indent_text, rest) = line.split_at(indent);
  let (arrow, rest) = rest.strip_prefix("->").map_or(("", rest), |r| ("->", r));
  let detail_start = rest.find("  (").or_else(|| rest.find(" (cost=")).unwrap_or(rest.len());
  let (node, detail) = rest.split_at(detail_start);
  let is_node =
    !arrow.is_empty() || indent == 0 || rest.contains("SCAN") || rest.contains("SEARCH");
  if !is_node {
    return Line::from(Span::styled(line.clone(), Style::new().dim()));
  }
  Line::from(vec![
    Span::raw(indent_text.to_owned()),
    Span::styled(arrow.to_owned(), Style::new().dim()),
    Span::styled(node.to_owned(), node_style),
    Span::styled(detail.to_owned(), Style::new().dim()),
  ])
}

#[cfg(test)]
mod tests {
  #[test]
  fn plan_lines_highlight_nodes_and_warn_on_scans() {
    let seq =
      super::plan_line("  ->  Seq Scan on part  (cost=0.00..27.00 rows=1700 width=4)".into());
    assert_eq!(seq.spans[2].content, "  Seq Scan on part");
    assert_eq!(seq.spans[2].style.fg, Some(Color::Yellow));
    assert!(seq.spans[3].content.starts_with("  (cost="));
    let index = super::plan_line("->  Index Scan using part_pkey on part  (cost=0.1..8.1)".into());
    assert_eq!(index.spans[2].style.fg, Some(Color::Cyan));
    let detail = super::plan_line("        Group Key: r.name".into());
    assert_eq!(detail.spans.len(), 1);
  }

  use super::*;

  #[test]
  fn requery_with_the_same_columns_keeps_the_cursor_column() {
    let rows = |n: &str| Rows {
      headers: ["a", "b", "c"]
        .map(|h| Header { name: h.into(), type_name: "text".into() })
        .to_vec(),
      rows: vec![vec![n.into(), "x".into(), "y".into()], vec!["z".into(), "x".into(), "y".into()]],
      rows_affected: None,
    };
    let mut data = Data::new();
    data.set_data_state(Some(Ok(rows("1"))), None);
    data.scrollable.select_cell(2, 0);
    data.set_loading();
    data.set_data_state(Some(Ok(rows("2"))), None);
    assert_eq!(data.scrollable.get_cell_offsets().0, 2);
    data.set_loading();
    data.set_data_state(Some(Err(eyre::eyre!("boom"))), None);
    data.set_loading();
    data.set_data_state(Some(Ok(rows("3"))), None);
    assert_eq!(data.scrollable.get_cell_offsets().0, 0, "an error in between starts over");
  }
  use crate::components::app_state_with_focus;
  use crate::database::Header;

  #[test]
  fn search_highlights_and_cycles_through_matching_cells() {
    use crossterm::event::{KeyCode, KeyModifiers};

    let mut data = Data::new();
    let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
    data.register_action_handler(tx).unwrap();
    data.set_data_state(
      Some(Ok(Rows {
        headers: vec![
          Header { name: "name".into(), type_name: "text".into() },
          Header { name: "fruit".into(), type_name: "text".into() },
        ],
        rows: vec![
          vec!["a".into(), "Apple".into()],
          vec!["b".into(), "pear".into()],
          vec!["pineapple".into(), "kiwi".into()],
        ],
        rows_affected: None,
      })),
      None,
    );
    let state = app_state_with_focus(Focus::Data);
    let press = |data: &mut Data, c: KeyCode| {
      data.handle_key_events(KeyEvent::new(c, KeyModifiers::NONE), &state).unwrap();
    };

    press(&mut data, KeyCode::Char('/'));
    assert!(data.captures_key(KeyEvent::new(KeyCode::Char('q'), KeyModifiers::NONE)));
    for c in "APP".chars() {
      press(&mut data, KeyCode::Char(c));
    }
    press(&mut data, KeyCode::Enter);
    assert_eq!(data.scrollable.get_cell_offsets(), (1, 0));
    assert_eq!(data.search_title(), " [/app: match 1 of 2, n/N] ");

    press(&mut data, KeyCode::Char('n'));
    assert_eq!(data.scrollable.get_cell_offsets(), (0, 2));
    press(&mut data, KeyCode::Char('n'));
    assert_eq!(data.scrollable.get_cell_offsets(), (1, 0));
    press(&mut data, KeyCode::Char('N'));
    assert_eq!(data.scrollable.get_cell_offsets(), (0, 2));

    let mut terminal = Terminal::new(ratatui::backend::TestBackend::new(100, 10)).unwrap();
    terminal.draw(|frame| data.draw(frame, frame.area(), &state).unwrap()).unwrap();
    let highlighted = terminal
      .backend()
      .buffer()
      .content
      .iter()
      .filter(|cell| cell.bg == Color::Yellow)
      .map(|cell| cell.symbol())
      .collect::<String>();
    assert!(highlighted.contains("pineapple"));
    assert!(!highlighted.contains("kiwi"));

    press(&mut data, KeyCode::Esc);
    assert_eq!(data.search_title(), "");
  }

  #[test]
  fn query_errors_are_rendered_and_copied_with_the_underlying_cause() {
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    let mut data = Data::new();
    data.register_action_handler(tx).unwrap();
    let error = std::io::Error::new(std::io::ErrorKind::NotFound, "editor executable missing");
    data.set_data_state(
      Some(Err(eyre::Report::new(error).wrap_err("Failed to launch editor"))),
      None,
    );
    let state = app_state_with_focus(Focus::Data);
    let mut terminal = Terminal::new(ratatui::backend::TestBackend::new(100, 8)).unwrap();
    terminal.draw(|frame| data.draw(frame, frame.area(), &state).unwrap()).unwrap();
    let rendered: String =
      terminal.backend().buffer().content.iter().map(|cell| cell.symbol()).collect();
    let expected = "Failed to launch editor: editor executable missing";
    assert!(rendered.contains(expected));

    data
      .handle_key_events(
        KeyEvent::new(crossterm::event::KeyCode::Char('y'), crossterm::event::KeyModifiers::NONE),
        &state,
      )
      .unwrap();
    assert_eq!(rx.try_recv().unwrap(), Action::CopyData(expected.into()));
  }

  #[test]
  fn compact_results_render_unicode_and_cap_long_values_without_losing_copied_data() {
    let family = "👨‍👩‍👧‍👦";
    let long = "日".repeat(50_000);
    let mut data = Data::new();
    let config: Config = toml::from_str("[settings]\ndata_compact_columns = true").unwrap();
    data.register_config_handler(config).unwrap();
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    data.register_action_handler(tx).unwrap();
    data.set_data_state(
      Some(Ok(Rows {
        headers: vec![
          Header { name: "name".into(), type_name: "text".into() },
          Header { name: "value".into(), type_name: "text".into() },
        ],
        rows: vec![vec!["日本語".into(), family.into()], vec!["café".into(), long.clone()]],
        rows_affected: None,
      })),
      None,
    );
    let state = app_state_with_focus(Focus::Data);
    let mut terminal = Terminal::new(ratatui::backend::TestBackend::new(80, 12)).unwrap();
    terminal.draw(|frame| data.draw(frame, frame.area(), &state).unwrap()).unwrap();
    let buffer = terminal.backend().buffer();
    let rendered: String = buffer.content.iter().map(|cell| cell.symbol()).collect();
    assert!(rendered.contains(family));
    assert!(rendered.contains("café"));
    // Wide characters occupy two cells. The second column starts after the
    // seven-cell compact name column and the configured inter-column spacing.
    let japanese_row =
      (0..12).find(|&y| buffer.cell(Position::new(1, y)).unwrap().symbol() == "日").unwrap();
    assert_eq!(
      buffer.cell(Position::new(1 + 7 + COLUMN_SPACING, japanese_row)).unwrap().symbol(),
      family
    );
    assert_eq!(buffer.content.iter().filter(|cell| cell.symbol() == "日").count(), 19);

    // Rendering truncates the long value; copying the selected cell preserves it.
    for code in [
      crossterm::event::KeyCode::Char('j'),
      crossterm::event::KeyCode::Char('w'),
      crossterm::event::KeyCode::Char('v'),
      crossterm::event::KeyCode::Char('y'),
    ] {
      data
        .handle_key_events(KeyEvent::new(code, crossterm::event::KeyModifiers::NONE), &state)
        .unwrap();
    }
    assert_eq!(rx.try_recv().unwrap(), Action::CopyData(long));
  }

  #[test]
  fn yank_all_includes_query_history_and_aligns_unicode_columns() {
    let mut state = app_state_with_focus(Focus::Data);
    state.history.push(crate::history::HistoryEntry {
      query_lines: vec!["select *".into(), "from t".into()],
      timestamp: chrono::Local::now(),
    });
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    let mut data = Data::new();
    data.register_action_handler(tx).unwrap();
    data.set_data_state(
      Some(Ok(Rows {
        headers: vec![
          Header { name: "id".into(), type_name: "int".into() },
          Header { name: "name".into(), type_name: "text".into() },
          Header { name: "age".into(), type_name: "int".into() },
        ],
        rows: vec![
          vec!["1".into(), "café".into(), "30".into()],
          vec!["2".into(), "abcd".into(), "40".into()],
          vec!["3".into(), "日本語".into(), "50".into()],
        ],
        rows_affected: None,
      })),
      None,
    );
    data.update(Action::YankAll, &state).unwrap();
    assert_eq!(rx.try_recv().unwrap(), Action::CopyData("select *\nfrom t\n\nid | name   | age\n---+--------+-----\n1  | café   | 30\n2  | abcd   | 40\n3  | 日本語 | 50\n".into()));
  }

  #[test]
  fn yank_all_after_the_history_is_cleared_does_not_panic() {
    // [D] in the history pane clears the history while the results of the last
    // query are still displayed, so [Y] must not assume history is non-empty
    let app_state = crate::components::app_state_with_focus(Focus::Data);
    assert!(app_state.history.is_empty());

    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    let mut data = Data::new();
    data.register_action_handler(tx).unwrap();
    data.set_data_state(
      Some(Ok(Rows {
        headers: vec![Header { name: "id".to_owned(), type_name: "int4".to_owned() }],
        rows: vec![vec!["1".to_owned()], vec!["2".to_owned()]],
        rows_affected: None,
      })),
      None,
    );

    data.update(Action::YankAll, &app_state).unwrap();

    let Some(Action::CopyData(yanked)) = rx.try_recv().ok() else {
      panic!("expected the yanked table to be copied");
    };
    assert_eq!(yanked, "id\n---\n1\n2\n");
  }

  #[test]
  fn uppercase_f_requests_fullscreen_toggle() {
    let app_state = crate::components::app_state_with_focus(Focus::Data);
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    let mut data = Data::new();
    data.register_action_handler(tx).unwrap();

    data
      .handle_key_events(
        crossterm::event::KeyEvent::new(
          crossterm::event::KeyCode::Char('F'),
          crossterm::event::KeyModifiers::SHIFT,
        ),
        &app_state,
      )
      .unwrap();

    assert_eq!(rx.try_recv(), Ok(Action::ToggleDataFullscreen));
  }
}
