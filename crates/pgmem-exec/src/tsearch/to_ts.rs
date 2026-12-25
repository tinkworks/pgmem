//! Documents to `tsvector` and search terms to `tsquery` (`to_tsany.c`, `ts_parse.c`).

use super::{dict, parser};
use pgmem_types::SqlResult;
use pgmem_types::tsquery::{self, Builder, Op, Parsed, Syntax};
use pgmem_types::tsvector::{Lexeme, MAX_LEXEME, MAX_POSITION, MAX_POSITIONS, Position, TsVector};

/// A lexeme of a document, and which of its words it is.
struct Word {
    lexeme: String,
    position: usize,
}

/// The lexemes of the texts of a document.
pub struct Document<'a> {
    config: &'a str,
    words: Vec<Word>,
    position: usize,
    /// How many words were too long to be indexed, each worth a NOTICE.
    pub too_long: usize,
}

impl<'a> Document<'a> {
    pub fn new(config: &'a str) -> Document<'a> {
        Document { config, words: Vec::new(), position: 0, too_long: 0 }
    }

    /// `parsetext`: a stop word has a position too, but no lexeme.
    fn parse(&mut self, text: &str) -> SqlResult<()> {
        for (token, word) in parser::tokens(text) {
            if word.len() > MAX_LEXEME {
                self.too_long += 1;
                continue;
            }
            let Some(dictionary) = dict::dictionary(self.config, token) else { continue };
            self.position += 1;
            if let Some(lexeme) = dict::lexize(&dictionary, word)? {
                self.words.push(Word { lexeme, position: self.position.min(usize::from(MAX_POSITION - 1)) });
            }
        }
        Ok(())
    }

    /// Adds a string of a json document: a phrase does not go on in the next one.
    pub fn add(&mut self, text: &str) -> SqlResult<()> {
        let before = self.words.len();
        self.parse(text)?;
        self.position += usize::from(self.words.len() > before);
        Ok(())
    }

    /// `make_tsvector`.
    pub fn into_vector(mut self) -> SqlResult<TsVector> {
        self.words.sort_by(|a, b| a.lexeme.as_bytes().cmp(b.lexeme.as_bytes()).then(a.position.cmp(&b.position)));
        let mut out: Vec<Lexeme> = Vec::new();
        for Word { lexeme, position } in self.words {
            let position = Position::new(position, 0);
            match out.last_mut() {
                Some(l) if l.word == lexeme => {
                    if l.positions.len() < MAX_POSITIONS - 1 && l.positions.last() != Some(&position) {
                        l.positions.push(position);
                    }
                }
                _ => out.push(Lexeme { word: lexeme, positions: vec![position] }),
            }
        }
        TsVector(out).checked()
    }
}

/// A query, and how many of its words were too long.
pub struct Query {
    pub parsed: Parsed,
    pub too_long: usize,
}

/// `to_tsquery`, `plainto_tsquery`, `phraseto_tsquery` and `websearch_to_tsquery`: `join` is the
/// operator between the words of an operand that has several.
pub fn query(config: &str, text: &str, syntax: Syntax, join: Op) -> SqlResult<Query> {
    let mut too_long = 0;
    let parsed = tsquery::parse(text, syntax, &mut |out: &mut Builder, operand, weights, prefix| {
        let mut document = Document::new(config);
        document.parse(operand)?;
        too_long += document.too_long;
        push_words(out, &document.words, weights, prefix, join)
    })?;
    Ok(Query { parsed, too_long })
}

/// `pushval_morph`: where a stop word was between two others, a placeholder keeps the distance.
fn push_words(out: &mut Builder, words: &[Word], weights: u8, prefix: bool, join: Op) -> SqlResult<()> {
    if words.is_empty() {
        out.stop();
        return Ok(());
    }
    let mut last: Option<usize> = None;
    for same in words.chunk_by(|a, b| a.position == b.position) {
        let position = same[0].position;
        for _ in last.map_or(position, |l| l + 1)..position {
            out.stop();
            out.operator(join, 1);
        }
        for (i, w) in same.iter().enumerate() {
            out.operand(&w.lexeme, weights, prefix)?;
            if i > 0 {
                out.operator(Op::And, 0);
            }
        }
        if last.is_some() {
            out.operator(join, 1);
        }
        last = Some(position);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn positions_count_stop_words() {
        let mut d = Document::new("english");
        d.add("The fat cats sat on a mat").expect("parse");
        assert_eq!(d.into_vector().expect("vector").to_string(), "'cat':3 'fat':2 'mat':7 'sat':4");
    }
}
