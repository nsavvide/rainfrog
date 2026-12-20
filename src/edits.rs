//! Changes staged in the results grid, lazygit style: edit, delete and add rows, review the
//! generated SQL, then commit it as one transaction.

use std::collections::{BTreeMap, BTreeSet};

use crate::{
  browse::{quote_ident, value_literal},
  cli::Driver,
};

/// A cell value to write: `None` is SQL NULL.
pub type CellValue = Option<String>;

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct PendingEdits {
  /// New values of existing cells, by (row, column).
  pub updates: BTreeMap<(usize, usize), CellValue>,
  pub deletes: BTreeSet<usize>,
  /// Rows to add, shown after the existing ones. Columns left out take their default.
  pub inserts: Vec<BTreeMap<usize, CellValue>>,
}

/// How one cell of the grid looks once the staged changes apply.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CellView {
  Unchanged,
  Changed(CellValue),
  Deleted,
  /// A cell of an added row; `None` when it is left to the column default.
  Inserted(Option<CellValue>),
}

impl PendingEdits {
  pub fn is_empty(&self) -> bool {
    self.updates.is_empty() && self.deletes.is_empty() && self.inserts.is_empty()
  }

  pub fn summary(&self) -> String {
    let mut parts = Vec::new();
    let changed_rows = self.updates.keys().map(|(row, _)| row).collect::<BTreeSet<_>>().len();
    if changed_rows > 0 {
      parts.push(format!("{changed_rows} changed"));
    }
    if !self.deletes.is_empty() {
      parts.push(format!("{} deleted", self.deletes.len()));
    }
    if !self.inserts.is_empty() {
      parts.push(format!("{} added", self.inserts.len()));
    }
    parts.join(", ")
  }

  pub fn set(&mut self, row: usize, column: usize, value: CellValue, row_count: usize) {
    match row.checked_sub(row_count) {
      Some(insert) => {
        if let Some(values) = self.inserts.get_mut(insert) {
          values.insert(column, value);
        }
      },
      None => {
        self.updates.insert((row, column), value);
      },
    }
  }

  /// Marks an existing row for deletion, or unmarks it; an added row is dropped.
  pub fn toggle_delete(&mut self, row: usize, row_count: usize) {
    match row.checked_sub(row_count) {
      Some(insert) if insert < self.inserts.len() => {
        self.inserts.remove(insert);
      },
      Some(_) => {},
      None => {
        if !self.deletes.remove(&row) {
          self.deletes.insert(row);
        }
      },
    }
  }

  /// Adds an empty row and returns its index in the grid.
  pub fn add_row(&mut self, row_count: usize) -> usize {
    self.inserts.push(BTreeMap::new());
    row_count + self.inserts.len() - 1
  }

  /// Undoes what is staged on one cell: its new value, or its row's deletion.
  pub fn undo_cell(&mut self, row: usize, column: usize, row_count: usize) {
    match row.checked_sub(row_count) {
      Some(insert) => {
        if let Some(values) = self.inserts.get_mut(insert) {
          values.remove(&column);
        }
      },
      None => {
        if !self.deletes.remove(&row) {
          self.updates.remove(&(row, column));
        }
      },
    }
  }

  pub fn cell(&self, row: usize, column: usize, row_count: usize) -> CellView {
    if let Some(insert) = row.checked_sub(row_count) {
      return CellView::Inserted(self.inserts.get(insert).and_then(|v| v.get(&column)).cloned());
    }
    if self.deletes.contains(&row) {
      return CellView::Deleted;
    }
    match self.updates.get(&(row, column)) {
      Some(value) => CellView::Changed(value.clone()),
      None => CellView::Unchanged,
    }
  }

  /// The statements that apply the staged changes: deletes, then updates, then inserts.
  pub fn statements(
    &self,
    driver: Driver,
    table: &str,
    headers: &[String],
    primary_key: &[String],
    rows: &[Vec<String>],
  ) -> Result<Vec<String>, String> {
    let literal = |value: &CellValue| value.as_deref().map_or("NULL".to_owned(), value_literal);
    let column = |index: usize| quote_ident(driver, &headers[index]);
    let row_filter = |row: usize| -> Result<String, String> {
      if primary_key.is_empty() {
        return Err("this table has no primary key, so only added rows can be saved".to_owned());
      }
      primary_key
        .iter()
        .map(|key| {
          let index = headers
            .iter()
            .position(|h| h == key)
            .ok_or_else(|| format!("primary key column {key} is not in the results"))?;
          let value = &rows[row][index];
          Ok(format!("{} = {}", quote_ident(driver, key), value_literal(value)))
        })
        .collect::<Result<Vec<_>, String>>()
        .map(|clauses| clauses.join(" and "))
    };

    let mut statements = Vec::new();
    for row in &self.deletes {
      statements.push(format!("delete from {table} where {}", row_filter(*row)?));
    }
    let mut updated_rows: BTreeMap<usize, Vec<String>> = BTreeMap::new();
    for ((row, col), value) in &self.updates {
      if !self.deletes.contains(row) {
        updated_rows.entry(*row).or_default().push(format!(
          "{} = {}",
          column(*col),
          literal(value)
        ));
      }
    }
    for (row, assignments) in updated_rows {
      statements.push(format!(
        "update {table} set {} where {}",
        assignments.join(", "),
        row_filter(row)?
      ));
    }
    for values in &self.inserts {
      statements.push(if values.is_empty() {
        match driver {
          Driver::MySql => format!("insert into {table} () values ()"),
          _ => format!("insert into {table} default values"),
        }
      } else {
        format!(
          "insert into {table} ({}) values ({})",
          values.keys().map(|c| column(*c)).collect::<Vec<_>>().join(", "),
          values.values().map(literal).collect::<Vec<_>>().join(", ")
        )
      });
    }
    Ok(statements)
  }
}

#[cfg(test)]
mod tests {
  use super::*;

  fn grid() -> (Vec<String>, Vec<Vec<String>>) {
    let headers = ["id", "name", "note"].map(String::from).to_vec();
    let rows = vec![
      ["1", "a", "x"].map(String::from).to_vec(),
      ["2", "b's", "y"].map(String::from).to_vec(),
    ];
    (headers, rows)
  }

  #[test]
  fn staged_changes_become_keyed_statements() {
    let (headers, rows) = grid();
    let mut edits = PendingEdits::default();
    edits.set(1, 1, Some("it's".into()), 2);
    edits.set(1, 2, None, 2);
    edits.set(0, 1, Some("gone".into()), 2);
    edits.toggle_delete(0, 2);
    let added = edits.add_row(2);
    edits.set(added, 1, Some("new".into()), 2);
    edits.add_row(2);
    assert_eq!(edits.summary(), "2 changed, 1 deleted, 2 added");
    assert_eq!(
      edits.statements(Driver::Postgres, "\"t\"", &headers, &["id".into()], &rows).unwrap(),
      [
        r#"delete from "t" where "id" = '1'"#,
        r#"update "t" set "name" = 'it''s', "note" = NULL where "id" = '2'"#,
        r#"insert into "t" ("name") values ('new')"#,
        r#"insert into "t" default values"#,
      ]
    );
  }

  #[test]
  fn without_a_primary_key_only_inserts_are_allowed() {
    let (headers, rows) = grid();
    let mut edits = PendingEdits::default();
    edits.add_row(2);
    assert_eq!(
      edits.statements(Driver::MySql, "`t`", &headers, &[], &rows).unwrap(),
      ["insert into `t` () values ()"]
    );
    edits.set(0, 1, Some("z".into()), 2);
    assert!(edits.statements(Driver::MySql, "`t`", &headers, &[], &rows).is_err());
  }

  #[test]
  fn undo_and_toggle_walk_back_one_cell_or_row() {
    let mut edits = PendingEdits::default();
    edits.set(0, 1, Some("v".into()), 2);
    edits.toggle_delete(0, 2);
    assert_eq!(edits.cell(0, 1, 2), CellView::Deleted);
    edits.undo_cell(0, 1, 2);
    assert_eq!(edits.cell(0, 1, 2), CellView::Changed(Some("v".into())));
    edits.undo_cell(0, 1, 2);
    let added = edits.add_row(2);
    assert_eq!(edits.cell(added, 0, 2), CellView::Inserted(None));
    edits.toggle_delete(added, 2);
    assert!(edits.is_empty());
  }
}
