//! Full-text search: the default parser, the built-in configurations and dictionaries, and the
//! matching and ranking of `tsvector` values against `tsquery` ones.

pub mod dict;
pub mod matching;
pub mod parser;
pub mod rank;
mod snowball;
pub mod to_ts;
