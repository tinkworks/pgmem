//! Where in the input of a COPY FROM an error of its INSERT happened (`CopyFromErrorCallback`).
//!
//! COPY FROM inserts its rows with one INSERT, which notes how far it got ([`Stage`]); its errors
//! get the `CONTEXT` line PostgreSQL gives them:
//!
//! - converting a value (a domain's CHECK, a type modifier): line, column and value;
//! - anything else done row by row (defaults, BEFORE ROW triggers, NOT NULL, CHECK, routing to a
//!   partition): line and its text;
//! - unique indexes and exclusion constraints: PostgreSQL inserts into them in batches, when the
//!   line's text is gone, so the line only; its text too when it cannot batch the rows;
//! - what runs after the last row (foreign keys, AFTER triggers, deferrable constraints): none.

use crate::copy::{self, Field, Kind, Options};
use pgmem_catalog::TableDef;
use pgmem_types::SqlError;
use std::cell::Cell;
use std::sync::Arc;

/// How far an INSERT got.
#[derive(Clone, Copy, Debug, Default)]
pub(crate) enum Stage {
    /// Before the first row, or after the last one.
    #[default]
    Statement,
    /// Converting the value for a column (its physical slot) of a source row, or evaluating the
    /// default the row asks for there.
    Value { row: usize, slot: usize },
    /// Computing or checking a source row.
    Row(usize),
    /// Adding a source row to the indexes.
    Index(usize),
}

pub(crate) type Progress = Cell<Stage>;

/// One input row's line number and text (empty in binary format).
#[derive(Debug)]
pub(crate) struct Line {
    pub number: usize,
    pub raw: Vec<u8>,
}

/// The input a COPY FROM inserts, one line per row of the INSERT.
#[derive(Debug)]
pub(crate) struct Source {
    pub relation: String,
    pub options: Options,
    /// The copied columns.
    pub columns: Vec<String>,
    pub lines: Vec<Line>,
}

/// The part of a COPY's input that an INSERT stores.
#[derive(Clone, Debug)]
pub(crate) struct CopyRows {
    source: Arc<Source>,
    /// The line of the INSERT's first row.
    start: usize,
    /// PostgreSQL inserts these rows one by one (`CIM_SINGLE`).
    single: bool,
}

impl CopyRows {
    pub fn new(source: Source, single: bool) -> CopyRows {
        CopyRows { source: Arc::new(source), start: 0, single }
    }

    /// The rows from `offset` on, stored in one partition.
    pub fn from(&self, offset: usize) -> CopyRows {
        CopyRows { start: self.start + offset, ..self.clone() }
    }

    /// `e`, raised at `stage` of an INSERT into `table`, with its COPY context after the
    /// context it has.
    pub fn locate(&self, e: SqlError, stage: Stage, table: &TableDef, row_triggers: bool) -> SqlError {
        let context = match stage {
            Stage::Statement => None,
            Stage::Value { row, slot } => self.value(row, table.columns.get(slot).map_or("", |c| c.name.as_str())),
            Stage::Row(row) => self.line(row, true),
            Stage::Index(row) => self.line(row, self.single || row_triggers),
        };
        let Some(context) = context else { return e };
        let context = match e.context() {
            Some(inner) => format!("{inner}\n{context}"),
            None => context,
        };
        e.with_context(context)
    }

    fn line(&self, row: usize, text: bool) -> Option<String> {
        let s = &self.source;
        let line = s.lines.get(self.start + row)?;
        Some(if text && s.options.kind != Kind::Binary {
            copy::copy_line_context(&s.relation, line.number, &line.raw)
        } else {
            copy::copy_line_only(&s.relation, line.number)
        })
    }

    fn value(&self, row: usize, column: &str) -> Option<String> {
        let s = &self.source;
        let line = s.lines.get(self.start + row)?;
        let Some(i) = s.columns.iter().position(|c| c == column) else { return self.line(row, true) };
        if s.options.kind == Kind::Binary {
            return Some(copy::copy_column_only(&s.relation, line.number, column));
        }
        // Only a failing row needs its fields again.
        match copy::line_fields(&s.options, &line.raw, &s.columns).ok()?.get(i) {
            Some(Field::Text(v)) => Some(copy::copy_column_context(&s.relation, line.number, column, v)),
            Some(Field::Null) => Some(format!("{}: null input", copy::copy_column_only(&s.relation, line.number, column))),
            Some(Field::Default) => {
                let marker = s.options.default.as_deref().unwrap_or_default();
                Some(copy::copy_column_context(&s.relation, line.number, column, marker))
            }
            None => self.line(row, true),
        }
    }
}
