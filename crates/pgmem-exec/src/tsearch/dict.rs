//! The built-in text search dictionaries and configurations (`dict_simple.c`,
//! `dict_snowball.c`, `snowball_create.pl`): `simple`, and one with a stemmer and usually stop
//! words for each language.

use super::parser::Token;
use super::snowball;
use pgmem_types::SqlResult;
use std::collections::{HashMap, HashSet};
use std::sync::LazyLock;

/// The stop words of the languages that have them.
static STOP_WORDS: LazyLock<HashMap<&'static str, HashSet<&'static str>>> = LazyLock::new(|| {
    macro_rules! lists {
        ($($language:literal)*) => {
            [$(($language, include_str!(concat!("stopwords/", $language, ".stop")))),*]
        };
    }
    lists! {
        "danish" "dutch" "english" "finnish" "french" "german" "hungarian" "italian" "nepali" "norwegian" "portuguese" "russian"
        "spanish" "swedish" "turkish"
    }
    .into_iter()
    .map(|(language, list)| (language, list.split_whitespace().collect()))
    .collect()
});

/// Lowercases as libc's `towlower` does: character by character.
fn lower(word: &str) -> String {
    word.chars()
        .map(|c| {
            let mut to = c.to_lowercase();
            match (to.next(), to.next()) {
                (Some(l), None) => l,
                // The only character whose lowercase is longer: `İ`.
                _ => 'i',
            }
        })
        .collect()
}

/// The lexeme a dictionary (`simple`, `english_stem`, ...) makes of a word; `None` for a stop
/// word.
pub fn lexize(dictionary: &str, word: &str) -> SqlResult<Option<String>> {
    let lexeme = lower(word);
    let Some(language) = dictionary.strip_suffix("_stem") else { return Ok(Some(lexeme)) };
    // Longer ones are no words of any language.
    if word.len() > 1000 {
        return Ok(Some(lexeme));
    }
    if lexeme.is_empty() || STOP_WORDS.get(language).is_some_and(|l| l.contains(lexeme.as_str())) {
        return Ok(None);
    }
    // A word that is all suffix stays as it is.
    let stem = snowball::stem(language, &lexeme)?;
    Ok(Some(if stem.is_empty() { lexeme } else { stem }))
}

/// The dictionary a configuration looks a token up in, or `None` if it skips such tokens.
pub fn dictionary(config: &str, token: Token) -> Option<String> {
    use Token::{AsciiHyphenPart, AsciiHyphenWord, AsciiWord, Entity, HyphenPart, HyphenWord, Protocol, Space, Tag, Word};
    let language = match token {
        Space | Tag | Protocol | Entity => return None,
        // Languages with another script take ASCII words for English ones.
        AsciiWord | AsciiHyphenPart | AsciiHyphenWord if matches!(config, "hindi" | "russian") => "english",
        AsciiWord | AsciiHyphenPart | AsciiHyphenWord | Word | HyphenPart | HyphenWord => config,
        _ => "simple",
    };
    Some(if language == "simple" { "simple".to_owned() } else { format!("{language}_stem") })
}
