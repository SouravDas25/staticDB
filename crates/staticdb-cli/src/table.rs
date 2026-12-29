//! Tables of objects, and single objects.

use std::fmt::{self, Display, Formatter};

use rmpv::Value;

use crate::values::{Row, cell, show};

/// Some objects below each other. It only keeps what it shows of them.
#[derive(Default)]
pub struct Table {
    columns: Vec<Column>,
    /// The cells of each row. Those at its end can be missing.
    rows: Vec<Vec<String>>,
}

struct Column {
    name: Value,
    width: usize,
    /// Numbers are on the right. For that, there can be nothing else in the column.
    is_right: bool,
}

impl Table {
    pub fn add(&mut self, row: Row) {
        let mut cells = vec![String::new(); self.columns.len()];
        for (name, value) in row {
            let at = self.columns.iter().position(|column| column.name == name);
            let at = at.unwrap_or_else(|| {
                self.columns.push(Column {
                    width: cell(&name).chars().count(),
                    name,
                    is_right: true,
                });
                cells.push(String::new());
                cells.len() - 1
            });
            let column = &mut self.columns[at];
            cells[at] = cell(&value);
            column.width = column.width.max(cells[at].chars().count());
            column.is_right &= value.is_number() || value.is_nil();
        }
        self.rows.push(cells);
    }

    pub const fn is_empty(&self) -> bool {
        self.rows.is_empty()
    }
}

impl Display for Table {
    fn fmt(&self, f: &mut Formatter<'_>) -> fmt::Result {
        let columns = self.columns.iter();
        let names = columns.map(|column| cell(&column.name)).collect();
        for (at, row) in [&names].into_iter().chain(&self.rows).enumerate() {
            let mut line = String::with_capacity(128);
            for (column, cell) in self.columns.iter().zip(row) {
                let width = column.width;
                line += &match column.is_right {
                    true => format!("{cell:>width$}   "),
                    false => format!("{cell:<width$}   "),
                };
            }
            let end = if at > 0 { "\n" } else { "" };
            write!(f, "{end}{}", line.trim_end())?;
        }
        Ok(())
    }
}

/// A single object, with one field in each line.
pub fn fields(row: &Row) -> String {
    let widths = row.iter().map(|(name, _)| show(name).chars().count());
    let width = widths.max().unwrap_or_default();
    let line = |(name, value): &(Value, Value)| {
        let line = format!("{:<width$}  {}", show(name), show(value));
        line.trim_end().to_owned()
    };
    row.iter().map(line).collect::<Vec<_>>().join("\n")
}
