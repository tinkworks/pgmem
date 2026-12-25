//! The stemmers of PostgreSQL 18's text search dictionaries: the algorithms of the Snowball
//! project (`algorithms/`, under its own license, `algorithms/COPYING`), as of the commit
//! PostgreSQL 18 is built from (d19326ac6c1b9a417fc872f7c2f845265a5e9ece), and an interpreter
//! for the language they are written in.

mod compile;
mod run;

use compile::Program;
use pgmem_types::{SqlError, SqlResult};
use std::sync::{LazyLock, OnceLock};

struct Algorithm {
    language: &'static str,
    source: &'static str,
    program: OnceLock<Result<Program, String>>,
}

macro_rules! algorithms {
    ($($language:literal)*) => {
        vec![$(Algorithm {
            language: $language,
            source: include_str!(concat!("algorithms/", $language, ".sbl")),
            program: OnceLock::new(),
        }),*]
    };
}

static ALGORITHMS: LazyLock<Vec<Algorithm>> = LazyLock::new(|| {
    algorithms! {
        "arabic" "armenian" "basque" "catalan" "danish" "dutch" "english" "estonian" "finnish" "french" "german" "greek" "hindi"
        "hungarian" "indonesian" "irish" "italian" "lithuanian" "nepali" "norwegian" "portuguese" "romanian" "russian" "serbian"
        "spanish" "swedish" "tamil" "turkish" "yiddish"
    }
});

/// The stem of a lowercase word.
pub fn stem(language: &str, word: &str) -> SqlResult<String> {
    let algorithm = ALGORITHMS
        .iter()
        .find(|a| a.language == language)
        .ok_or_else(|| SqlError::internal(format!("no Snowball stemmer available for language \"{language}\"")))?;
    match algorithm.program.get_or_init(|| compile::compile(algorithm.source)) {
        Ok(program) => run::stem(program, word),
        Err(e) => Err(SqlError::internal(format!("Snowball stemmer for {language}: {e}"))),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_algorithm_compiles() {
        for a in ALGORITHMS.iter() {
            if let Err(e) = compile::compile(a.source) {
                panic!("{}: {e}", a.language);
            }
        }
    }

    // `ts_lexize('<language>_stem', word)` on PostgreSQL 18.
    #[test]
    fn stems() {
        for (language, word, expected) in include_str!("stems.txt").lines().map(|l| {
            let mut f = l.split(' ');
            (f.next().unwrap_or(""), f.next().unwrap_or(""), f.next().unwrap_or(""))
        }) {
            assert_eq!(stem(language, word).as_deref().ok(), Some(expected), "{language} {word}");
        }
    }

    #[test]
    fn long_words_do_not_overflow_the_stack() {
        for a in ALGORITHMS.iter() {
            for part in ["a", "lar", "ing", "y"] {
                assert!(stem(a.language, &part.repeat(1000 / part.len())).is_ok(), "{} {part}", a.language);
            }
        }
    }
}
