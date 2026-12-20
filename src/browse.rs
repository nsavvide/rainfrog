//! Where the rows in the results pane came from, so they can be sorted, filtered and paged
//! without the user rewriting the query: DBeaver's data grid, driven by keys.

use crate::cli::Driver;

pub const PAGE_SIZE: usize = 100;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BrowseSource {
  /// A table or view opened from the schema tree: paged, and editable when it has a key.
  Table { schema: String, name: String },
  /// A select the user ran: filters and sorts wrap it as a subquery.
  Query(String),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Browse {
  pub source: BrowseSource,
  /// A where clause, as the user typed it or as built from cell values.
  pub filter: Option<String>,
  /// Column and whether it sorts descending.
  pub order: Option<(String, bool)>,
  pub page: usize,
  /// The statement last sent for this browse. A query that differs came from elsewhere.
  pub sql: String,
  driver: Driver,
}

pub fn quote_ident(driver: Driver, ident: &str) -> String {
  match driver {
    Driver::MySql => format!("`{}`", ident.replace('`', "``")),
    _ => format!("\"{}\"", ident.replace('"', "\"\"")),
  }
}

pub fn value_literal(value: &str) -> String {
  format!("'{}'", value.replace('\'', "''"))
}

/// `column = value`, or `is null` for a NULL cell.
// ponytail: rows reach the grid as strings, so a text cell holding "NULL" reads as null too.
pub fn equals_clause(driver: Driver, column: &str, value: &str, negate: bool) -> String {
  let column = quote_ident(driver, column);
  match (value == "NULL", negate) {
    (true, false) => format!("{column} is null"),
    (true, true) => format!("{column} is not null"),
    (false, false) => format!("{column} = {}", value_literal(value)),
    (false, true) => format!("({column} <> {} or {column} is null)", value_literal(value)),
  }
}

impl Browse {
  pub fn table(driver: Driver, schema: &str, name: &str) -> Self {
    let mut browse = Self {
      source: BrowseSource::Table { schema: schema.to_owned(), name: name.to_owned() },
      filter: None,
      order: None,
      page: 0,
      sql: String::new(),
      driver,
    };
    browse.rebuild();
    browse
  }

  pub fn query(driver: Driver, sql: &str) -> Self {
    let mut browse = Self {
      source: BrowseSource::Query(sql.trim().trim_end_matches(';').trim_end().to_owned()),
      filter: None,
      order: None,
      page: 0,
      sql: String::new(),
      driver,
    };
    browse.rebuild_if_wrapped();
    browse
  }

  pub fn table_ref(&self) -> Option<String> {
    match &self.source {
      BrowseSource::Table { schema, name } if schema.is_empty() => {
        Some(quote_ident(self.driver, name))
      },
      BrowseSource::Table { schema, name } => {
        Some(format!("{}.{}", quote_ident(self.driver, schema), quote_ident(self.driver, name)))
      },
      BrowseSource::Query(_) => None,
    }
  }

  fn rebuild_if_wrapped(&mut self) {
    if self.filter.is_some() || self.order.is_some() {
      self.rebuild();
    } else if let BrowseSource::Query(sql) = &self.source {
      self.sql = sql.clone();
    } else {
      self.rebuild();
    }
  }

  pub fn rebuild(&mut self) {
    let from = match (&self.source, self.table_ref()) {
      (_, Some(table)) => table,
      (BrowseSource::Query(sql), None) => format!("({sql}) q"),
      _ => unreachable!(),
    };
    let mut sql = format!("select * from {from}");
    if let Some(filter) = &self.filter {
      sql.push_str(&format!(" where {filter}"));
    }
    if let Some((column, desc)) = &self.order {
      sql.push_str(&format!(
        " order by {}{}",
        quote_ident(self.driver, column),
        if *desc { " desc" } else { "" }
      ));
    }
    if matches!(self.source, BrowseSource::Table { .. }) {
      let offset = self.page * PAGE_SIZE;
      sql.push_str(&match self.driver {
        #[cfg(feature = "oracle")]
        Driver::Oracle => format!(" offset {offset} rows fetch next {PAGE_SIZE} rows only"),
        _ => format!(" limit {PAGE_SIZE} offset {offset}"),
      });
    }
    self.sql = sql;
  }

  /// Sorting a column cycles ascending, descending, unsorted, like clicking a grid header.
  pub fn toggle_sort(&mut self, column: &str) {
    self.order = match &self.order {
      Some((current, false)) if current == column => Some((column.to_owned(), true)),
      Some((current, true)) if current == column => None,
      _ => Some((column.to_owned(), false)),
    };
    self.page = 0;
    self.rebuild_if_wrapped();
  }

  pub fn set_filter(&mut self, filter: Option<String>) {
    self.filter = filter.map(|f| f.trim().to_owned()).filter(|f| !f.is_empty());
    self.page = 0;
    self.rebuild_if_wrapped();
  }

  pub fn add_filter(&mut self, clause: String) {
    let combined = match self.filter.take() {
      Some(existing) => format!("({existing}) and {clause}"),
      None => clause,
    };
    self.set_filter(Some(combined));
  }

  /// Returns false when there is nothing to move to.
  pub fn turn_page(&mut self, forwards: bool, rows_on_page: usize) -> bool {
    if !matches!(self.source, BrowseSource::Table { .. }) {
      return false;
    }
    if forwards && rows_on_page < PAGE_SIZE || !forwards && self.page == 0 {
      return false;
    }
    self.page = if forwards { self.page + 1 } else { self.page - 1 };
    self.rebuild();
    true
  }

  /// A one-line summary for the results title.
  pub fn describe(&self, rows_on_page: usize) -> String {
    let mut parts = Vec::new();
    if let BrowseSource::Table { name, .. } = &self.source {
      parts.push(name.clone());
    }
    if let Some(filter) = &self.filter {
      parts.push(format!("where {filter}"));
    }
    if let Some((column, desc)) = &self.order {
      parts.push(format!("{} {}", column, if *desc { "▼" } else { "▲" }));
    }
    if matches!(self.source, BrowseSource::Table { .. }) {
      let first = self.page * PAGE_SIZE + 1;
      parts.push(format!("rows {first}-{}", first + rows_on_page.saturating_sub(1)));
    }
    parts.join(" · ")
  }
}

#[cfg(test)]
mod tests {
  use super::*;

  #[test]
  fn table_browse_sorts_filters_and_pages() {
    let mut browse = Browse::table(Driver::Postgres, "public", "users");
    assert_eq!(browse.sql, r#"select * from "public"."users" limit 100 offset 0"#);
    browse.toggle_sort("name");
    browse.add_filter(equals_clause(Driver::Postgres, "age", "30", false));
    browse.add_filter("x > 1".into());
    assert!(browse.turn_page(true, 100));
    assert_eq!(
      browse.sql,
      r#"select * from "public"."users" where ("age" = '30') and x > 1 order by "name" limit 100 offset 100"#
    );
    assert!(!browse.turn_page(true, 12), "a short page is the last one");
    browse.toggle_sort("name");
    assert!(browse.sql.contains(r#"order by "name" desc"#));
    assert_eq!(browse.page, 0, "sorting starts over at the first page");
    browse.toggle_sort("name");
    browse.set_filter(Some("  ".into()));
    assert_eq!(browse.sql, r#"select * from "public"."users" limit 100 offset 0"#);
  }

  #[test]
  fn query_browse_wraps_only_when_needed() {
    let mut browse = Browse::query(Driver::MySql, "select * from t;\n");
    assert_eq!(browse.sql, "select * from t");
    assert!(!browse.turn_page(true, 100));
    browse.toggle_sort("a`b");
    assert_eq!(browse.sql, "select * from (select * from t) q order by `a``b`");
  }

  #[test]
  fn null_cells_filter_with_is_null_and_quotes_are_escaped() {
    assert_eq!(equals_clause(Driver::Sqlite, "n", "NULL", false), r#""n" is null"#);
    assert_eq!(
      equals_clause(Driver::Postgres, "n", "it's", true),
      r#"("n" <> 'it''s' or "n" is null)"#
    );
    let browse = Browse::table(Driver::Sqlite, "", "t");
    assert_eq!(browse.table_ref().unwrap(), r#""t""#);
  }
}
