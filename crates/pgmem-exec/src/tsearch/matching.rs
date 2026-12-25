//! `tsvector @@ tsquery` (`TS_execute` and what it calls in `tsvector_op.c`).

use pgmem_types::tsquery::{Item, Op, Operand, TsQuery};
use pgmem_types::tsvector::{Lexeme, TsVector};
use pgmem_types::{SqlResult, stack};
use std::ops::Range;

/// Whether a part of a query matches. A phrase cannot tell for lexemes without positions.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Match {
    No,
    Yes,
    Maybe,
}

/// Where a part of a query matches: at the positions, or (`negate`) everywhere but there.
#[derive(Clone, Debug, Default)]
pub struct Places {
    pub positions: Vec<u16>,
    pub negate: bool,
    /// How many lexemes before its position a match starts.
    width: i32,
}

/// Looks an operand (the item at an index) up in a document; positions are asked for with the
/// flag. They are sorted and unique.
pub trait Lookup {
    fn look_up(&self, item: usize, operand: &Operand, positions: bool) -> (Match, Vec<u16>);
}

/// The lexemes an operand stands for: the one it names, or those it is a prefix of.
pub fn lexemes(vector: &TsVector, operand: &Operand) -> Range<usize> {
    let from = vector.0.partition_point(|l| l.word.as_bytes() < operand.word.as_bytes());
    let matches = |l: &Lexeme| if operand.prefix { l.word.starts_with(&operand.word) } else { l.word == operand.word };
    from..from + vector.0[from..].iter().take_while(|l| matches(l)).count()
}

impl Lookup for TsVector {
    fn look_up(&self, _: usize, operand: &Operand, wanted: bool) -> (Match, Vec<u16>) {
        let mut positions = Vec::new();
        let mut found = Match::No;
        for l in &self.0[lexemes(self, operand)] {
            // A lexeme without positions has any weight, but its place is unknown.
            if l.positions.is_empty() {
                if wanted {
                    return (Match::Maybe, Vec::new());
                }
                return (Match::Yes, positions);
            }
            let before = positions.len();
            positions
                .extend(l.positions.iter().filter(|p| operand.weights == 0 || operand.weights >> p.weight() & 1 == 1).map(|p| p.pos()));
            if positions.len() > before {
                found = Match::Yes;
            }
        }
        positions.sort_unstable();
        positions.dedup();
        (found, positions)
    }
}

/// Whether a query matches a document. An empty query matches nothing.
pub fn matches(query: &TsQuery, document: &impl Lookup) -> SqlResult<bool> {
    Ok(!query.is_empty() && execute(query, 0, document)? == Match::Yes)
}

/// `TS_execute_recurse`, above any phrase operator.
fn execute(query: &TsQuery, at: usize, document: &impl Lookup) -> SqlResult<Match> {
    stack::check()?;
    let (op, left) = match &query.0[at] {
        Item::Operand(o) => return Ok(document.look_up(at, o, false).0),
        Item::Stop => return Ok(Match::No),
        Item::Operator { op, left, .. } => (*op, at + left),
    };
    Ok(match op {
        Op::Not => match execute(query, at + 1, document)? {
            Match::No => Match::Yes,
            Match::Yes => Match::No,
            Match::Maybe => Match::Maybe,
        },
        // Nothing below answers "maybe": a phrase that cannot tell does not match.
        Op::And if execute(query, left, document)? == Match::No => Match::No,
        Op::Or if execute(query, left, document)? == Match::Yes => Match::Yes,
        Op::And | Op::Or => execute(query, at + 1, document)?,
        Op::Phrase => match phrase(query, at, document)?.0 {
            Match::Maybe => Match::No,
            known => known,
        },
    })
}

/// Which positions [`merge`] keeps.
#[derive(Clone, Copy)]
struct Keep {
    left: bool,
    both: bool,
    right: bool,
}

/// Merges two sorted lists of positions, each moved by its offset (`TS_phrase_output`).
fn merge(l: &[u16], r: &[u16], keep: Keep, offsets: (i32, i32)) -> Vec<u16> {
    let mut out = Vec::new();
    let (mut i, mut j) = (0, 0);
    loop {
        let at = |list: &[u16], i: usize, offset: i32| list.get(i).map(|p| i32::from(*p) + offset);
        let (a, b) = (at(l, i, offsets.0), at(r, j, offsets.1));
        let (position, kept) = match (a, b) {
            (Some(a), Some(b)) if a == b => (a, keep.both),
            (Some(a), b) if b.is_none_or(|b| a < b) => (a, keep.left),
            (_, Some(b)) => (b, keep.right),
            _ => return out,
        };
        i += usize::from(a == Some(position));
        j += usize::from(b == Some(position));
        if kept && position > 0 {
            // Postgres keeps 14 bits when it reads a position back.
            out.push(u16::try_from(position & 0x3fff).unwrap_or(0));
        }
    }
}

/// Runs the part of a query at or below a phrase operator (`TS_phrase_execute`).
fn phrase(query: &TsQuery, at: usize, document: &impl Lookup) -> SqlResult<(Match, Places)> {
    stack::check()?;
    let nowhere = |m| Ok((m, Places::default()));
    let (op, distance, left) = match &query.0[at] {
        Item::Operand(o) => {
            let (found, positions) = document.look_up(at, o, true);
            return Ok((found, Places { positions, ..Places::default() }));
        }
        Item::Stop => return nowhere(Match::No),
        Item::Operator { op, distance, left } => (*op, i32::from(*distance), at + left),
    };
    if op == Op::Not {
        let (found, mut places) = phrase(query, at + 1, document)?;
        return match found {
            Match::Maybe => nowhere(Match::Maybe),
            Match::Yes if places.positions.is_empty() && places.negate => nowhere(Match::No),
            _ => {
                places.negate = !places.negate;
                Ok((Match::Yes, places))
            }
        };
    }
    let (l_match, mut l) = phrase(query, left, document)?;
    if op != Op::Or && l_match == Match::No {
        return nowhere(Match::No);
    }
    let (r_match, mut r) = phrase(query, at + 1, document)?;
    if (l_match == Match::No && r_match == Match::No) || (op != Op::Or && r_match == Match::No) {
        return nowhere(Match::No);
    }
    if l_match == Match::Maybe || r_match == Match::Maybe {
        return nowhere(Match::Maybe);
    }
    for (found, side) in [(l_match, &mut l), (r_match, &mut r)] {
        if found == Match::No {
            side.width = 0;
        }
    }
    let (width, offsets) = if op == Op::Phrase {
        (distance + l.width + r.width, (distance + r.width, 0))
    } else {
        let width = l.width.max(r.width);
        (width, (width - l.width, width - r.width))
    };
    let (left, both, right, negate) = match (op == Op::Or, l.negate, r.negate) {
        // !L & !R is !(L | R)
        (false, true, true) => (true, true, true, true),
        (false, true, false) => (false, false, true, false),
        (false, false, true) => (true, false, false, false),
        (false, false, false) => (false, true, false, false),
        // !L | !R is !(L & R), !L | R is !(L & !R)
        (true, true, true) => (false, true, false, true),
        (true, true, false) => (true, false, false, true),
        (true, false, true) => (false, false, true, true),
        (true, false, false) => (true, true, true, false),
    };
    let positions = merge(&l.positions, &r.positions, Keep { left, both, right }, offsets);
    let found = if negate || !positions.is_empty() { Match::Yes } else { Match::No };
    Ok((found, Places { positions, negate, width }))
}
