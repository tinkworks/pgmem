//! `ts_rank` and `ts_rank_cd` (`tsrank.c`). The arithmetic keeps C's mix of `float` and
//! `double`, which shows in the results.
#![allow(clippy::cast_possible_truncation, clippy::cast_precision_loss)]

use super::matching::{Lookup, Match, lexemes, matches};
use pgmem_types::tsquery::{Item, Op, Operand, TsQuery};
use pgmem_types::tsvector::{MAX_POSITION, Position, TsVector};
use pgmem_types::{SqlError, SqlResult, code};

/// What the weights D, C, B and A count for.
pub const DEFAULT_WEIGHTS: [f32; 4] = [0.1, 0.2, 0.4, 1.0];

/// The bits of the normalization argument.
const LOG_LENGTH: i32 = 1;
const LENGTH: i32 = 2;
const EXTENT_DISTANCE: i32 = 4;
const UNIQUE: i32 = 8;
const LOG_UNIQUE: i32 = 16;
const PLUS_ONE: i32 = 32;

fn weight_error() -> SqlError {
    SqlError::new(code::INVALID_PARAMETER_VALUE, "weight out of range")
}

/// The weights of an array argument; negative ones stand for the defaults (`getWeights`).
pub fn weights(given: &[f32]) -> SqlResult<[f32; 4]> {
    let mut out = DEFAULT_WEIGHTS;
    for (to, from) in out.iter_mut().zip(given) {
        if *from >= 0.0 {
            *to = *from;
        }
        if *to > 1.0 {
            return Err(weight_error());
        }
    }
    Ok(out)
}

/// How much two words at a distance count for together.
fn word_distance(distance: u16) -> f32 {
    if distance > 100 {
        return 1e-30;
    }
    (1.0 / (1.005 + 0.05 * (f64::from(f32::from(distance)) / 1.5 - 2.0).exp())) as f32
}

fn length(vector: &TsVector) -> usize {
    vector.0.iter().map(|l| l.positions.len().max(1)).sum()
}

/// The operands of a query in order, each word once. Of `a:* & a` the first one stays; Postgres
/// sorts them unstably, so with seven operands or more it may keep the other.
fn unique_operands(query: &TsQuery) -> Vec<&Operand> {
    let mut operands: Vec<&Operand> = query.operands().collect();
    operands.sort_by(|a, b| a.word.as_bytes().cmp(b.word.as_bytes()));
    operands.dedup_by(|a, b| a.word == b.word);
    operands
}

fn weight(w: &[f32; 4], p: Position) -> f32 {
    w[usize::from(p.weight())]
}

/// `calc_rank_and`: how near the words of the query are to each other.
fn rank_and(w: &[f32; 4], vector: &TsVector, query: &TsQuery) -> f32 {
    let operands = unique_operands(query);
    if operands.len() < 2 {
        return rank_or(w, vector, query);
    }
    let unknown = [Position::new(usize::from(MAX_POSITION - 1), 0)];
    // The positions of the last lexeme found for each operand, and whether they are known.
    let mut seen: Vec<Option<(&[Position], bool)>> = vec![None; operands.len()];
    let mut rank = -1.0f32;
    for (i, operand) in operands.iter().enumerate() {
        for l in &vector.0[lexemes(vector, operand)] {
            let known = !l.positions.is_empty();
            let here: &[Position] = if known { &l.positions } else { &unknown };
            seen[i] = Some((here, known));
            for (there, there_known) in seen[..i].iter().flatten() {
                for p in here {
                    for q in *there {
                        let mut distance = p.pos().abs_diff(q.pos());
                        if distance == 0 {
                            if known && *there_known {
                                continue;
                            }
                            distance = MAX_POSITION;
                        }
                        let near = f64::from(weight(w, *p) * weight(w, *q) * word_distance(distance)).sqrt() as f32;
                        rank = if rank < 0.0 { near } else { (1.0 - (1.0 - f64::from(rank)) * (1.0 - f64::from(near))) as f32 };
                    }
                }
            }
        }
    }
    rank
}

/// `calc_rank_or`: how often the words of the query occur.
fn rank_or(w: &[f32; 4], vector: &TsVector, query: &TsQuery) -> f32 {
    let unknown = [Position::new(0, 0)];
    let operands = unique_operands(query);
    let mut rank = 0.0f32;
    for operand in &operands {
        for l in &vector.0[lexemes(vector, operand)] {
            let positions: &[Position] = if l.positions.is_empty() { &unknown } else { &l.positions };
            let (mut sum, mut best, mut best_at) = (0.0f32, -1.0f32, 0usize);
            for (j, p) in positions.iter().enumerate() {
                sum += weight(w, *p) / ((j + 1) * (j + 1)) as f32;
                if weight(w, *p) > best {
                    best = weight(w, *p);
                    best_at = j;
                }
            }
            let all = best + sum - best / ((best_at + 1) * (best_at + 1)) as f32;
            rank = (f64::from(rank) + f64::from(all) / 1.644_934_066_85) as f32;
        }
    }
    if operands.is_empty() { rank } else { rank / operands.len() as f32 }
}

/// `ts_rank`.
pub fn rank(w: &[f32; 4], vector: &TsVector, query: &TsQuery, method: i32) -> f32 {
    let size = vector.0.len();
    if size == 0 || query.is_empty() {
        return 0.0;
    }
    let mut rank = match &query.0[0] {
        Item::Operator { op: Op::And | Op::Phrase, .. } => rank_and(w, vector, query),
        _ => rank_or(w, vector, query),
    };
    if rank < 0.0 {
        rank = 1e-20;
    }
    let by_log = |rank: f32, n: usize| (f64::from(rank) / (((n + 1) as f64).ln() / 2f64.ln())) as f32;
    if method & LOG_LENGTH != 0 {
        rank = by_log(rank, length(vector));
    }
    if method & LENGTH != 0 {
        rank /= length(vector) as f32;
    }
    if method & UNIQUE != 0 {
        rank /= size as f32;
    }
    if method & LOG_UNIQUE != 0 {
        rank = by_log(rank, size);
    }
    if method & PLUS_ONE != 0 {
        rank /= rank + 1.0;
    }
    rank
}

/// A position of the document, and the operands of the query found there.
struct Entry {
    position: Position,
    items: Vec<usize>,
}

/// The words of the query that a run of entries holds.
struct Extent<'a>(&'a [Entry]);

impl Lookup for Extent<'_> {
    fn look_up(&self, item: usize, _: &Operand, _: bool) -> (Match, Vec<u16>) {
        let mut positions: Vec<u16> = self.0.iter().filter(|e| e.items.contains(&item)).map(|e| e.position.pos()).collect();
        positions.dedup();
        (if positions.is_empty() { Match::No } else { Match::Yes }, positions)
    }
}

/// The entries of the document the query asks for, in order (`get_docrep`).
fn entries(vector: &TsVector, query: &TsQuery) -> Vec<Entry> {
    let mut found: Vec<(Position, usize, usize)> = Vec::new();
    for (i, item) in query.0.iter().enumerate() {
        let Item::Operand(o) = item else { continue };
        for lexeme in lexemes(vector, o) {
            let wanted = |p: &&Position| o.weights == 0 || o.weights >> p.weight() & 1 == 1;
            found.extend(vector.0[lexeme].positions.iter().filter(wanted).map(|p| (*p, lexeme, i)));
        }
    }
    found.sort_by_key(|(p, lexeme, item)| (p.pos(), p.weight(), *lexeme, *item));
    found
        .chunk_by(|a, b| a.0 == b.0 && a.1 == b.1)
        .map(|same| Entry { position: same[0].0, items: same.iter().map(|(_, _, i)| *i).collect() })
        .collect()
}

/// The next shortest run of entries from `from` on that matches the query (`Cover`): its first
/// and last entry.
fn cover(doc: &[Entry], query: &TsQuery, from: &mut usize) -> SqlResult<Option<(usize, usize)>> {
    loop {
        let mut last = None;
        for i in *from..doc.len() {
            if matches(query, &Extent(&doc[*from..=i]))? {
                last = Some(i).filter(|i| doc[*i].position.pos() > 0);
                break;
            }
        }
        let Some(last) = last else { return Ok(None) };
        for i in (*from..=last).rev() {
            if matches(query, &Extent(&doc[i..=last]))? {
                *from = i + 1;
                return Ok(Some((i, last)));
            }
        }
        *from += 1;
    }
}

/// `ts_rank_cd`: how dense the runs of the document that match the query are.
pub fn rank_cd(w: &[f32; 4], vector: &TsVector, query: &TsQuery, method: i32) -> SqlResult<f32> {
    let doc = entries(vector, query);
    let inverse = w.map(|w| 1.0 / f64::from(w));
    let (mut rank, mut distances, mut previous, mut extents) = (0.0f64, 0.0f64, 0.0f64, 0u32);
    let mut from = 0;
    if doc.is_empty() {
        return Ok(0.0);
    }
    while let Some((first, last)) = cover(&doc, query, &mut from)? {
        let sum: f64 = doc[first..=last].iter().map(|e| inverse[usize::from(e.position.weight())]).sum();
        let others = last - first;
        let (p, q) = (usize::from(doc[first].position.pos()), usize::from(doc[last].position.pos()));
        // Positions past the last one are all the same: guess then.
        let noise = (q - p).checked_sub(others).unwrap_or(others / 2);
        rank += (others + 1) as f64 / sum / (1 + noise) as f64;
        let center = (q + p) as f64 / 2.0;
        if extents > 0 && center > previous {
            distances += 1.0 / (center - previous);
        }
        previous = center;
        extents += 1;
    }
    let size = vector.0.len();
    if method & LOG_LENGTH != 0 {
        rank /= ((length(vector) + 1) as f64).ln();
    }
    if method & LENGTH != 0 {
        rank /= length(vector) as f64;
    }
    if method & EXTENT_DISTANCE != 0 && extents > 0 && distances > 0.0 {
        rank /= f64::from(extents) / distances;
    }
    if method & UNIQUE != 0 {
        rank /= size as f64;
    }
    if method & LOG_UNIQUE != 0 {
        rank /= ((size + 1) as f64).ln() / 2f64.ln();
    }
    if method & PLUS_ONE != 0 {
        rank /= rank + 1.0;
    }
    Ok(rank as f32)
}
