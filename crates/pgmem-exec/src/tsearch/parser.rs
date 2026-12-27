//! The default text search parser (`wparser_def.c`): splits a document into words, numbers,
//! URLs and so on with a pushdown automaton. The rules are PostgreSQL's, in its order.

use std::ops::Range;

/// What a token is (`ts_token_type('default')`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Token {
    AsciiWord = 1,
    Word,
    NumWord,
    Email,
    Url,
    Host,
    Scientific,
    Version,
    NumHyphenPart,
    HyphenPart,
    AsciiHyphenPart,
    Space,
    Tag,
    Protocol,
    NumHyphenWord,
    AsciiHyphenWord,
    HyphenWord,
    UrlPath,
    File,
    Decimal,
    SignedInt,
    UnsignedInt,
    Entity,
}

/// The alias and the description of each [`Token`], in order.
pub const TOKEN_TYPES: &[(&str, &str)] = &[
    ("asciiword", "Word, all ASCII"),
    ("word", "Word, all letters"),
    ("numword", "Word, letters and digits"),
    ("email", "Email address"),
    ("url", "URL"),
    ("host", "Host"),
    ("sfloat", "Scientific notation"),
    ("version", "Version number"),
    ("hword_numpart", "Hyphenated word part, letters and digits"),
    ("hword_part", "Hyphenated word part, all letters"),
    ("hword_asciipart", "Hyphenated word part, all ASCII"),
    ("blank", "Space symbols"),
    ("tag", "XML tag"),
    ("protocol", "Protocol head"),
    ("numhword", "Hyphenated word, letters and digits"),
    ("asciihword", "Hyphenated word, all ASCII"),
    ("hword", "Hyphenated word, all letters"),
    ("url_path", "URL path"),
    ("file", "File or path name"),
    ("float", "Decimal notation"),
    ("int", "Signed integer"),
    ("uint", "Unsigned integer"),
    ("entity", "XML entity"),
];

/// The state of the automaton (`TParserState`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum S {
    Base,
    NumWord,
    AsciiWord,
    Word,
    UnsignedInt,
    SignedIntFirst,
    SignedInt,
    Space,
    UDecimalFirst,
    UDecimal,
    DecimalFirst,
    Decimal,
    VerVersion,
    SignedVerVersion,
    VersionFirst,
    Version,
    MantissaFirst,
    MantissaSign,
    Mantissa,
    XmlEntityFirst,
    XmlEntity,
    XmlEntityNumFirst,
    XmlEntityHexNumFirst,
    XmlEntityNum,
    XmlEntityHexNum,
    XmlEntityEnd,
    TagFirst,
    XmlBegin,
    TagCloseFirst,
    TagName,
    TagBeginEnd,
    Tag,
    TagEscapeK,
    TagEscapeKK,
    TagBackslashed,
    TagEnd,
    CommentFirst,
    CommentLast,
    Comment,
    CloseCommentFirst,
    CloseCommentLast,
    CommentEnd,
    HostFirstDomain,
    HostDomainSecond,
    HostDomain,
    PortFirst,
    Port,
    HostFirstAN,
    Host,
    Email,
    FileFirst,
    FileTwiddle,
    PathFirst,
    PathFirstFirst,
    PathSecond,
    File,
    FileNext,
    UrlPathFirst,
    UrlPathStart,
    UrlPath,
    Furl,
    ProtocolFirst,
    ProtocolSecond,
    ProtocolEnd,
    HyphenAsciiWordFirst,
    HyphenAsciiWord,
    HyphenWordFirst,
    HyphenWord,
    HyphenNumWordFirst,
    HyphenNumWord,
    HyphenDigitLookahead,
    ParseHyphen,
    ParseHyphenHyphen,
    HyphenWordPart,
    HyphenAsciiWordPart,
    HyphenNumWordPart,
    HyphenUnsignedInt,
    /// In a rule: the state does not change.
    Same,
}

/// A test on the character at the current position.
#[derive(Clone, Copy, Debug)]
enum Test {
    Any,
    End,
    Is(char),
    Alpha,
    AlNum,
    NotAlNum,
    Digit,
    HexDigit,
    Space,
    AsciiLetter,
    /// A character that does not end a word although it is no letter.
    Mark,
    UrlChar,
    /// In a `<script>` or `<style>`.
    Ignored,
    /// The host of a URL was wanted (true once).
    StopHost,
    /// A host starts here; it is read.
    Host,
    /// A URL path starts here; it is read.
    UrlPath,
}

/// What else a rule does.
#[derive(Clone, Copy, Debug)]
enum Special {
    None,
    /// Tracks `<script>` and `<style>`.
    Tags,
    /// After a URL: reads it again as its host and path.
    Furl,
    /// After a hyphenated word: reads it again as its parts.
    Hyphen,
    VerVersion,
}

const NEXT: u8 = 0;
/// A token is found.
const BINGO: u8 = 1;
/// Back to the pushed state, at the rule after the one that pushed it.
const POP: u8 = 2;
const PUSH: u8 = 4;
/// Go on without reading a character.
const RERUN: u8 = 8;
/// Forget the state pushed last.
const CLEAR: u8 = 16;
/// Pop, but stay at the current position.
const MERGE: u8 = 32;
/// Forget every pushed state.
const CLRALL: u8 = 64;

struct Rule {
    test: Test,
    flags: u8,
    to: S,
    token: Option<Token>,
    special: Special,
}

const fn rule(test: Test, flags: u8, to: S) -> Rule {
    Rule { test, flags, to, token: None, special: Special::None }
}

const fn token(test: Test, flags: u8, to: S, token: Token) -> Rule {
    Rule { test, flags, to, token: Some(token), special: Special::None }
}

impl Rule {
    const fn with(self, special: Special) -> Rule {
        Rule { special, ..self }
    }
}

/// The rules of a state: the first whose test holds applies.
#[allow(clippy::too_many_lines)]
fn rules(state: S) -> &'static [Rule] {
    use Test::*;
    match state {
        S::Same => &[],
        S::Base => {
            const {
                &[
                    rule(End, NEXT, S::Same),
                    rule(Is('<'), PUSH, S::TagFirst),
                    rule(Ignored, NEXT, S::Space),
                    rule(AsciiLetter, NEXT, S::AsciiWord),
                    rule(Alpha, NEXT, S::Word),
                    rule(Digit, NEXT, S::UnsignedInt),
                    rule(Is('-'), PUSH, S::SignedIntFirst),
                    rule(Is('+'), PUSH, S::SignedIntFirst),
                    rule(Is('&'), PUSH, S::XmlEntityFirst),
                    rule(Is('~'), PUSH, S::FileTwiddle),
                    rule(Is('/'), PUSH, S::FileFirst),
                    rule(Is('.'), PUSH, S::PathFirstFirst),
                    rule(Any, NEXT, S::Space),
                ]
            }
        }
        S::NumWord => {
            const {
                &[
                    token(End, BINGO, S::Base, Token::NumWord),
                    rule(AlNum, NEXT, S::NumWord),
                    rule(Mark, NEXT, S::NumWord),
                    rule(Is('@'), PUSH, S::Email),
                    rule(Is('/'), PUSH, S::FileFirst),
                    rule(Is('.'), PUSH, S::FileNext),
                    rule(Is('-'), PUSH, S::HyphenNumWordFirst),
                    token(Any, BINGO, S::Base, Token::NumWord),
                ]
            }
        }
        S::AsciiWord => {
            const {
                &[
                    token(End, BINGO, S::Base, Token::AsciiWord),
                    rule(AsciiLetter, NEXT, S::Same),
                    rule(Is('.'), PUSH, S::HostFirstDomain),
                    rule(Is('.'), PUSH, S::FileNext),
                    rule(Is('-'), PUSH, S::HostFirstAN),
                    rule(Is('-'), PUSH, S::HyphenAsciiWordFirst),
                    rule(Is('_'), PUSH, S::HostFirstAN),
                    rule(Is('@'), PUSH, S::Email),
                    rule(Is(':'), PUSH, S::ProtocolFirst),
                    rule(Is('/'), PUSH, S::FileFirst),
                    rule(Digit, PUSH, S::Host),
                    rule(Digit, NEXT, S::NumWord),
                    rule(Alpha, NEXT, S::Word),
                    rule(Mark, NEXT, S::Word),
                    token(Any, BINGO, S::Base, Token::AsciiWord),
                ]
            }
        }
        S::Word => {
            const {
                &[
                    token(End, BINGO, S::Base, Token::Word),
                    rule(Alpha, NEXT, S::Same),
                    rule(Mark, NEXT, S::Same),
                    rule(Digit, NEXT, S::NumWord),
                    rule(Is('-'), PUSH, S::HyphenWordFirst),
                    token(Any, BINGO, S::Base, Token::Word),
                ]
            }
        }
        S::UnsignedInt => {
            const {
                &[
                    token(End, BINGO, S::Base, Token::UnsignedInt),
                    rule(Digit, NEXT, S::Same),
                    rule(Is('.'), PUSH, S::HostFirstDomain),
                    rule(Is('.'), PUSH, S::UDecimalFirst),
                    rule(Is('e'), PUSH, S::MantissaFirst),
                    rule(Is('E'), PUSH, S::MantissaFirst),
                    rule(Is('-'), PUSH, S::HostFirstAN),
                    rule(Is('_'), PUSH, S::HostFirstAN),
                    rule(Is('@'), PUSH, S::Email),
                    rule(AsciiLetter, PUSH, S::Host),
                    rule(Alpha, NEXT, S::NumWord),
                    rule(Mark, NEXT, S::NumWord),
                    rule(Is('/'), PUSH, S::FileFirst),
                    token(Any, BINGO, S::Base, Token::UnsignedInt),
                ]
            }
        }
        S::SignedIntFirst => const { &[rule(End, POP, S::Same), rule(Digit, CLEAR, S::SignedInt), rule(Any, POP, S::Same)] },
        S::SignedInt => {
            const {
                &[
                    token(End, BINGO, S::Base, Token::SignedInt),
                    rule(Digit, NEXT, S::Same),
                    rule(Is('.'), PUSH, S::DecimalFirst),
                    rule(Is('e'), PUSH, S::MantissaFirst),
                    rule(Is('E'), PUSH, S::MantissaFirst),
                    token(Any, BINGO, S::Base, Token::SignedInt),
                ]
            }
        }
        S::Space => {
            const {
                &[
                    token(End, BINGO, S::Base, Token::Space),
                    token(Is('<'), BINGO, S::Base, Token::Space),
                    rule(Ignored, NEXT, S::Same),
                    token(Is('-'), BINGO, S::Base, Token::Space),
                    token(Is('+'), BINGO, S::Base, Token::Space),
                    token(Is('&'), BINGO, S::Base, Token::Space),
                    token(Is('/'), BINGO, S::Base, Token::Space),
                    rule(NotAlNum, NEXT, S::Space),
                    token(Any, BINGO, S::Base, Token::Space),
                ]
            }
        }
        S::UDecimalFirst => const { &[rule(End, POP, S::Same), rule(Digit, CLEAR, S::UDecimal), rule(Any, POP, S::Same)] },
        S::UDecimal => {
            const {
                &[
                    token(End, BINGO, S::Base, Token::Decimal),
                    rule(Digit, NEXT, S::UDecimal),
                    rule(Is('.'), PUSH, S::VersionFirst),
                    rule(Is('e'), PUSH, S::MantissaFirst),
                    rule(Is('E'), PUSH, S::MantissaFirst),
                    token(Any, BINGO, S::Base, Token::Decimal),
                ]
            }
        }
        S::DecimalFirst => const { &[rule(End, POP, S::Same), rule(Digit, CLEAR, S::Decimal), rule(Any, POP, S::Same)] },
        S::Decimal => {
            const {
                &[
                    token(End, BINGO, S::Base, Token::Decimal),
                    rule(Digit, NEXT, S::Decimal),
                    rule(Is('.'), PUSH, S::VerVersion),
                    rule(Is('e'), PUSH, S::MantissaFirst),
                    rule(Is('E'), PUSH, S::MantissaFirst),
                    token(Any, BINGO, S::Base, Token::Decimal),
                ]
            }
        }
        S::VerVersion => {
            const { &[rule(End, POP, S::Same), rule(Digit, RERUN, S::SignedVerVersion).with(Special::VerVersion), rule(Any, POP, S::Same)] }
        }
        S::SignedVerVersion => {
            const { &[rule(End, POP, S::Same), token(Digit, BINGO | CLRALL, S::UnsignedInt, Token::Space), rule(Any, NEXT, S::Same)] }
        }
        S::VersionFirst => const { &[rule(End, POP, S::Same), rule(Digit, CLEAR, S::Version), rule(Any, POP, S::Same)] },
        S::Version => {
            const {
                &[
                    token(End, BINGO, S::Base, Token::Version),
                    rule(Digit, NEXT, S::Version),
                    rule(Is('.'), PUSH, S::VersionFirst),
                    token(Any, BINGO, S::Base, Token::Version),
                ]
            }
        }
        S::MantissaFirst => {
            const {
                &[
                    rule(End, POP, S::Same),
                    rule(Digit, CLEAR, S::Mantissa),
                    rule(Is('+'), NEXT, S::MantissaSign),
                    rule(Is('-'), NEXT, S::MantissaSign),
                    rule(Any, POP, S::Same),
                ]
            }
        }
        S::MantissaSign => const { &[rule(End, POP, S::Same), rule(Digit, CLEAR, S::Mantissa), rule(Any, POP, S::Same)] },
        S::Mantissa => {
            const {
                &[
                    token(End, BINGO, S::Base, Token::Scientific),
                    rule(Digit, NEXT, S::Mantissa),
                    token(Any, BINGO, S::Base, Token::Scientific),
                ]
            }
        }
        S::XmlEntityFirst => {
            const {
                &[
                    rule(End, POP, S::Same),
                    rule(Is('#'), NEXT, S::XmlEntityNumFirst),
                    rule(AsciiLetter, NEXT, S::XmlEntity),
                    rule(Is(':'), NEXT, S::XmlEntity),
                    rule(Is('_'), NEXT, S::XmlEntity),
                    rule(Any, POP, S::Same),
                ]
            }
        }
        S::XmlEntity => {
            const {
                &[
                    rule(End, POP, S::Same),
                    rule(AlNum, NEXT, S::XmlEntity),
                    rule(Is(':'), NEXT, S::XmlEntity),
                    rule(Is('_'), NEXT, S::XmlEntity),
                    rule(Is('.'), NEXT, S::XmlEntity),
                    rule(Is('-'), NEXT, S::XmlEntity),
                    rule(Is(';'), NEXT, S::XmlEntityEnd),
                    rule(Any, POP, S::Same),
                ]
            }
        }
        S::XmlEntityNumFirst => {
            const {
                &[
                    rule(End, POP, S::Same),
                    rule(Is('x'), NEXT, S::XmlEntityHexNumFirst),
                    rule(Is('X'), NEXT, S::XmlEntityHexNumFirst),
                    rule(Digit, NEXT, S::XmlEntityNum),
                    rule(Any, POP, S::Same),
                ]
            }
        }
        S::XmlEntityHexNumFirst => const { &[rule(End, POP, S::Same), rule(HexDigit, NEXT, S::XmlEntityHexNum), rule(Any, POP, S::Same)] },
        S::XmlEntityNum => {
            const {
                &[
                    rule(End, POP, S::Same),
                    rule(Digit, NEXT, S::XmlEntityNum),
                    rule(Is(';'), NEXT, S::XmlEntityEnd),
                    rule(Any, POP, S::Same),
                ]
            }
        }
        S::XmlEntityHexNum => {
            const {
                &[
                    rule(End, POP, S::Same),
                    rule(HexDigit, NEXT, S::XmlEntityHexNum),
                    rule(Is(';'), NEXT, S::XmlEntityEnd),
                    rule(Any, POP, S::Same),
                ]
            }
        }
        S::XmlEntityEnd => const { &[token(Any, BINGO | CLEAR, S::Base, Token::Entity)] },
        S::TagFirst => {
            const {
                &[
                    rule(End, POP, S::Same),
                    rule(Is('/'), PUSH, S::TagCloseFirst),
                    rule(Is('!'), PUSH, S::CommentFirst),
                    rule(Is('?'), PUSH, S::XmlBegin),
                    rule(AsciiLetter, PUSH, S::TagName),
                    rule(Is(':'), PUSH, S::TagName),
                    rule(Is('_'), PUSH, S::TagName),
                    rule(Any, POP, S::Same),
                ]
            }
        }
        S::XmlBegin => const { &[rule(End, POP, S::Same), rule(Is('x'), NEXT, S::Tag), rule(Any, POP, S::Same)] },
        S::TagCloseFirst => const { &[rule(End, POP, S::Same), rule(AsciiLetter, NEXT, S::TagName), rule(Any, POP, S::Same)] },
        S::TagName => {
            const {
                &[
                    rule(End, POP, S::Same),
                    rule(Is('/'), NEXT, S::TagBeginEnd),
                    rule(Is('>'), NEXT, S::TagEnd).with(Special::Tags),
                    rule(Space, NEXT, S::Tag).with(Special::Tags),
                    rule(AlNum, NEXT, S::Same),
                    rule(Is(':'), NEXT, S::Same),
                    rule(Is('_'), NEXT, S::Same),
                    rule(Is('.'), NEXT, S::Same),
                    rule(Is('-'), NEXT, S::Same),
                    rule(Any, POP, S::Same),
                ]
            }
        }
        S::TagBeginEnd => const { &[rule(End, POP, S::Same), rule(Is('>'), NEXT, S::TagEnd), rule(Any, POP, S::Same)] },
        S::Tag => {
            const {
                &[
                    rule(End, POP, S::Same),
                    rule(Is('>'), NEXT, S::TagEnd).with(Special::Tags),
                    rule(Is('\''), NEXT, S::TagEscapeK),
                    rule(Is('"'), NEXT, S::TagEscapeKK),
                    rule(AsciiLetter, NEXT, S::Same),
                    rule(Digit, NEXT, S::Same),
                    rule(Is('='), NEXT, S::Same),
                    rule(Is('-'), NEXT, S::Same),
                    rule(Is('_'), NEXT, S::Same),
                    rule(Is('#'), NEXT, S::Same),
                    rule(Is('/'), NEXT, S::Same),
                    rule(Is(':'), NEXT, S::Same),
                    rule(Is('.'), NEXT, S::Same),
                    rule(Is('&'), NEXT, S::Same),
                    rule(Is('?'), NEXT, S::Same),
                    rule(Is('%'), NEXT, S::Same),
                    rule(Is('~'), NEXT, S::Same),
                    rule(Space, NEXT, S::Same).with(Special::Tags),
                    rule(Any, POP, S::Same),
                ]
            }
        }
        S::TagEscapeK => {
            const {
                &[
                    rule(End, POP, S::Same),
                    rule(Is('\\'), PUSH, S::TagBackslashed),
                    rule(Is('\''), NEXT, S::Tag),
                    rule(Any, NEXT, S::TagEscapeK),
                ]
            }
        }
        S::TagEscapeKK => {
            const {
                &[
                    rule(End, POP, S::Same),
                    rule(Is('\\'), PUSH, S::TagBackslashed),
                    rule(Is('"'), NEXT, S::Tag),
                    rule(Any, NEXT, S::TagEscapeKK),
                ]
            }
        }
        S::TagBackslashed => const { &[rule(End, POP, S::Same), rule(Any, MERGE, S::Same)] },
        S::TagEnd => const { &[token(Any, BINGO | CLRALL, S::Base, Token::Tag)] },
        S::CommentFirst => {
            const {
                &[
                    rule(End, POP, S::Same),
                    rule(Is('-'), NEXT, S::CommentLast),
                    rule(Is('D'), NEXT, S::Tag),
                    rule(Is('d'), NEXT, S::Tag),
                    rule(Any, POP, S::Same),
                ]
            }
        }
        S::CommentLast => const { &[rule(End, POP, S::Same), rule(Is('-'), NEXT, S::Comment), rule(Any, POP, S::Same)] },
        S::Comment => const { &[rule(End, POP, S::Same), rule(Is('-'), NEXT, S::CloseCommentFirst), rule(Any, NEXT, S::Same)] },
        S::CloseCommentFirst => const { &[rule(End, POP, S::Same), rule(Is('-'), NEXT, S::CloseCommentLast), rule(Any, NEXT, S::Comment)] },
        S::CloseCommentLast => {
            const { &[rule(End, POP, S::Same), rule(Is('-'), NEXT, S::Same), rule(Is('>'), NEXT, S::CommentEnd), rule(Any, NEXT, S::Comment)] }
        }
        S::CommentEnd => const { &[token(Any, BINGO | CLRALL, S::Base, Token::Tag)] },
        S::HostFirstDomain => {
            const {
                &[
                    rule(End, POP, S::Same),
                    rule(AsciiLetter, NEXT, S::HostDomainSecond),
                    rule(Digit, NEXT, S::Host),
                    rule(Any, POP, S::Same),
                ]
            }
        }
        S::HostDomainSecond => {
            const {
                &[
                    rule(End, POP, S::Same),
                    rule(AsciiLetter, NEXT, S::HostDomain),
                    rule(Digit, PUSH, S::Host),
                    rule(Is('-'), PUSH, S::HostFirstAN),
                    rule(Is('_'), PUSH, S::HostFirstAN),
                    rule(Is('.'), PUSH, S::HostFirstDomain),
                    rule(Is('@'), PUSH, S::Email),
                    rule(Any, POP, S::Same),
                ]
            }
        }
        S::HostDomain => {
            const {
                &[
                    token(End, BINGO | CLRALL, S::Base, Token::Host),
                    rule(AsciiLetter, NEXT, S::HostDomain),
                    rule(Digit, PUSH, S::Host),
                    rule(Is(':'), PUSH, S::PortFirst),
                    rule(Is('-'), PUSH, S::HostFirstAN),
                    rule(Is('_'), PUSH, S::HostFirstAN),
                    rule(Is('.'), PUSH, S::HostFirstDomain),
                    rule(Is('@'), PUSH, S::Email),
                    rule(Digit, POP, S::Same),
                    token(StopHost, BINGO | CLRALL, S::UrlPathStart, Token::Host),
                    rule(Is('/'), PUSH, S::Furl),
                    token(Any, BINGO | CLRALL, S::Base, Token::Host),
                ]
            }
        }
        S::PortFirst => const { &[rule(End, POP, S::Same), rule(Digit, NEXT, S::Port), rule(Any, POP, S::Same)] },
        S::Port => {
            const {
                &[
                    token(End, BINGO | CLRALL, S::Base, Token::Host),
                    rule(Digit, NEXT, S::Port),
                    token(StopHost, BINGO | CLRALL, S::UrlPathStart, Token::Host),
                    rule(Is('/'), PUSH, S::Furl),
                    token(Any, BINGO | CLRALL, S::Base, Token::Host),
                ]
            }
        }
        S::HostFirstAN => {
            const { &[rule(End, POP, S::Same), rule(Digit, NEXT, S::Host), rule(AsciiLetter, NEXT, S::Host), rule(Any, POP, S::Same)] }
        }
        S::Host => {
            const {
                &[
                    rule(End, POP, S::Same),
                    rule(Digit, NEXT, S::Host),
                    rule(AsciiLetter, NEXT, S::Host),
                    rule(Is('@'), PUSH, S::Email),
                    rule(Is('.'), PUSH, S::HostFirstDomain),
                    rule(Is('-'), PUSH, S::HostFirstAN),
                    rule(Is('_'), PUSH, S::HostFirstAN),
                    rule(Any, POP, S::Same),
                ]
            }
        }
        S::Email => const { &[rule(StopHost, POP, S::Same), token(Host, BINGO | CLRALL, S::Base, Token::Email), rule(Any, POP, S::Same)] },
        S::FileFirst => {
            const {
                &[
                    rule(End, POP, S::Same),
                    rule(AsciiLetter, NEXT, S::File),
                    rule(Digit, NEXT, S::File),
                    rule(Is('.'), NEXT, S::PathFirst),
                    rule(Is('_'), NEXT, S::File),
                    rule(Is('~'), PUSH, S::FileTwiddle),
                    rule(Any, POP, S::Same),
                ]
            }
        }
        S::FileTwiddle => {
            const {
                &[
                    rule(End, POP, S::Same),
                    rule(AsciiLetter, NEXT, S::File),
                    rule(Digit, NEXT, S::File),
                    rule(Is('_'), NEXT, S::File),
                    rule(Is('/'), NEXT, S::FileFirst),
                    rule(Any, POP, S::Same),
                ]
            }
        }
        S::PathFirst => {
            const {
                &[
                    rule(End, POP, S::Same),
                    rule(AsciiLetter, NEXT, S::File),
                    rule(Digit, NEXT, S::File),
                    rule(Is('_'), NEXT, S::File),
                    rule(Is('.'), NEXT, S::PathSecond),
                    rule(Is('/'), NEXT, S::FileFirst),
                    rule(Any, POP, S::Same),
                ]
            }
        }
        S::PathFirstFirst => {
            const { &[rule(End, POP, S::Same), rule(Is('.'), NEXT, S::PathSecond), rule(Is('/'), NEXT, S::FileFirst), rule(Any, POP, S::Same)] }
        }
        S::PathSecond => {
            const {
                &[
                    token(End, BINGO | CLEAR, S::Base, Token::File),
                    rule(Is('/'), PUSH, S::FileFirst),
                    token(Is('/'), BINGO | CLEAR, S::Base, Token::File),
                    token(Space, BINGO | CLEAR, S::Base, Token::File),
                    rule(Any, POP, S::Same),
                ]
            }
        }
        S::File => {
            const {
                &[
                    token(End, BINGO, S::Base, Token::File),
                    rule(AsciiLetter, NEXT, S::File),
                    rule(Digit, NEXT, S::File),
                    rule(Is('.'), PUSH, S::FileNext),
                    rule(Is('_'), NEXT, S::File),
                    rule(Is('-'), NEXT, S::File),
                    rule(Is('/'), PUSH, S::FileFirst),
                    token(Any, BINGO, S::Base, Token::File),
                ]
            }
        }
        S::FileNext => {
            const {
                &[
                    rule(End, POP, S::Same),
                    rule(AsciiLetter, CLEAR, S::File),
                    rule(Digit, CLEAR, S::File),
                    rule(Is('_'), CLEAR, S::File),
                    rule(Any, POP, S::Same),
                ]
            }
        }
        S::UrlPathFirst => const { &[rule(End, POP, S::Same), rule(UrlChar, NEXT, S::UrlPath), rule(Any, POP, S::Same)] },
        S::UrlPathStart => const { &[rule(Any, NEXT, S::UrlPath)] },
        S::UrlPath => {
            const { &[token(End, BINGO, S::Base, Token::UrlPath), rule(UrlChar, NEXT, S::UrlPath), token(Any, BINGO, S::Base, Token::UrlPath)] }
        }
        S::Furl => {
            const { &[rule(End, POP, S::Same), token(UrlPath, BINGO | CLRALL, S::Base, Token::Url).with(Special::Furl), rule(Any, POP, S::Same)] }
        }
        S::ProtocolFirst => const { &[rule(End, POP, S::Same), rule(Is('/'), NEXT, S::ProtocolSecond), rule(Any, POP, S::Same)] },
        S::ProtocolSecond => const { &[rule(End, POP, S::Same), rule(Is('/'), NEXT, S::ProtocolEnd), rule(Any, POP, S::Same)] },
        S::ProtocolEnd => const { &[token(Any, BINGO | CLRALL, S::Base, Token::Protocol)] },
        S::HyphenAsciiWordFirst => {
            const {
                &[
                    rule(End, POP, S::Same),
                    rule(AsciiLetter, NEXT, S::HyphenAsciiWord),
                    rule(Alpha, NEXT, S::HyphenWord),
                    rule(Digit, NEXT, S::HyphenDigitLookahead),
                    rule(Any, POP, S::Same),
                ]
            }
        }
        S::HyphenAsciiWord => {
            const {
                &[
                    token(End, BINGO | CLRALL, S::ParseHyphen, Token::AsciiHyphenWord).with(Special::Hyphen),
                    rule(AsciiLetter, NEXT, S::HyphenAsciiWord),
                    rule(Alpha, NEXT, S::HyphenWord),
                    rule(Mark, NEXT, S::HyphenWord),
                    rule(Digit, NEXT, S::HyphenNumWord),
                    rule(Is('-'), PUSH, S::HyphenAsciiWordFirst),
                    token(Any, BINGO | CLRALL, S::ParseHyphen, Token::AsciiHyphenWord).with(Special::Hyphen),
                ]
            }
        }
        S::HyphenWordFirst => {
            const {
                &[
                    rule(End, POP, S::Same),
                    rule(Alpha, NEXT, S::HyphenWord),
                    rule(Digit, NEXT, S::HyphenDigitLookahead),
                    rule(Any, POP, S::Same),
                ]
            }
        }
        S::HyphenWord => {
            const {
                &[
                    token(End, BINGO | CLRALL, S::ParseHyphen, Token::HyphenWord).with(Special::Hyphen),
                    rule(Alpha, NEXT, S::HyphenWord),
                    rule(Mark, NEXT, S::HyphenWord),
                    rule(Digit, NEXT, S::HyphenNumWord),
                    rule(Is('-'), PUSH, S::HyphenWordFirst),
                    token(Any, BINGO | CLRALL, S::ParseHyphen, Token::HyphenWord).with(Special::Hyphen),
                ]
            }
        }
        S::HyphenNumWordFirst => {
            const {
                &[
                    rule(End, POP, S::Same),
                    rule(Alpha, NEXT, S::HyphenNumWord),
                    rule(Digit, NEXT, S::HyphenDigitLookahead),
                    rule(Any, POP, S::Same),
                ]
            }
        }
        S::HyphenNumWord => {
            const {
                &[
                    token(End, BINGO | CLRALL, S::ParseHyphen, Token::NumHyphenWord).with(Special::Hyphen),
                    rule(AlNum, NEXT, S::HyphenNumWord),
                    rule(Mark, NEXT, S::HyphenNumWord),
                    rule(Is('-'), PUSH, S::HyphenNumWordFirst),
                    token(Any, BINGO | CLRALL, S::ParseHyphen, Token::NumHyphenWord).with(Special::Hyphen),
                ]
            }
        }
        S::HyphenDigitLookahead => {
            const {
                &[
                    rule(End, POP, S::Same),
                    rule(Digit, NEXT, S::HyphenDigitLookahead),
                    rule(Alpha, NEXT, S::HyphenNumWord),
                    rule(Mark, NEXT, S::HyphenNumWord),
                    rule(Any, POP, S::Same),
                ]
            }
        }
        S::ParseHyphen => {
            const {
                &[
                    rule(End, RERUN, S::Base),
                    rule(AsciiLetter, NEXT, S::HyphenAsciiWordPart),
                    rule(Alpha, NEXT, S::HyphenWordPart),
                    rule(Digit, PUSH, S::HyphenUnsignedInt),
                    rule(Is('-'), PUSH, S::ParseHyphenHyphen),
                    rule(Any, RERUN, S::Base),
                ]
            }
        }
        S::ParseHyphenHyphen => {
            const {
                &[
                    rule(End, POP, S::Same),
                    token(AlNum, BINGO | CLEAR, S::ParseHyphen, Token::Space),
                    token(Mark, BINGO | CLEAR, S::ParseHyphen, Token::Space),
                    rule(Any, POP, S::Same),
                ]
            }
        }
        S::HyphenWordPart => {
            const {
                &[
                    token(End, BINGO, S::Base, Token::HyphenPart),
                    rule(Alpha, NEXT, S::HyphenWordPart),
                    rule(Mark, NEXT, S::HyphenWordPart),
                    rule(Digit, NEXT, S::HyphenNumWordPart),
                    token(Any, BINGO, S::ParseHyphen, Token::HyphenPart),
                ]
            }
        }
        S::HyphenAsciiWordPart => {
            const {
                &[
                    token(End, BINGO, S::Base, Token::AsciiHyphenPart),
                    rule(AsciiLetter, NEXT, S::HyphenAsciiWordPart),
                    rule(Alpha, NEXT, S::HyphenWordPart),
                    rule(Mark, NEXT, S::HyphenWordPart),
                    rule(Digit, NEXT, S::HyphenNumWordPart),
                    token(Any, BINGO, S::ParseHyphen, Token::AsciiHyphenPart),
                ]
            }
        }
        S::HyphenNumWordPart => {
            const {
                &[
                    token(End, BINGO, S::Base, Token::NumHyphenPart),
                    rule(AlNum, NEXT, S::HyphenNumWordPart),
                    rule(Mark, NEXT, S::HyphenNumWordPart),
                    token(Any, BINGO, S::ParseHyphen, Token::NumHyphenPart),
                ]
            }
        }
        S::HyphenUnsignedInt => {
            const {
                &[
                    rule(End, POP, S::Same),
                    rule(Digit, NEXT, S::Same),
                    rule(Alpha, CLEAR, S::HyphenNumWordPart),
                    rule(Mark, CLEAR, S::HyphenNumWordPart),
                    rule(Any, POP, S::Same),
                ]
            }
        }
    }
}

/// Characters of no width, or special signs of several languages, that are not letters
/// (`p_isspecial`). Letters between two such ranges may be in one: rules test for them first.
const MARKS: &[(u32, u32)] = &[
    (0xad, 0xad),
    (0x300, 0x36f),
    (0x483, 0x489),
    (0x591, 0x5af),
    (0x600, 0x605),
    (0x61c, 0x61c),
    (0x658, 0x658),
    (0x6dd, 0x6dd),
    (0x6df, 0x6e0),
    (0x6ea, 0x6ec),
    (0x70f, 0x74a),
    (0x7eb, 0x7f3),
    (0x7fd, 0x7fd),
    (0x818, 0x82d),
    (0x859, 0x85b),
    (0x890, 0x954),
    (0x9bc, 0x9bc),
    (0x9cd, 0x9cd),
    (0x9fe, 0xa00),
    (0xa3c, 0xa3c),
    (0xa43, 0xa50),
    (0xabc, 0xac6),
    (0xacd, 0xacd),
    (0xafd, 0xb00),
    (0xb3c, 0xb3c),
    (0xb4d, 0xb55),
    (0xbcd, 0xbcd),
    (0xc3c, 0xc3c),
    (0xc49, 0xc54),
    (0xcbc, 0xcbc),
    (0xccd, 0xccd),
    (0xd3b, 0xd3c),
    (0xd4d, 0xd4d),
    (0xdca, 0xdca),
    (0xdd5, 0xdd5),
    (0xe47, 0xe4e),
    (0xeba, 0xeba),
    (0xec8, 0xece),
    (0xf18, 0xf19),
    (0xf35, 0xf35),
    (0xf37, 0xf37),
    (0xf39, 0xf39),
    (0xf3e, 0xf3f),
    (0xf84, 0xf84),
    (0xf86, 0xf98),
    (0xfc6, 0xfc6),
    (0x1037, 0x103a),
    (0x135d, 0x135f),
    (0x1714, 0x1714),
    (0x17b4, 0x17d3),
    (0x17dd, 0x17dd),
    (0x180b, 0x180f),
    (0x1939, 0x193b),
    (0x1a5f, 0x1a7f),
    (0x1ab0, 0x1b44),
    (0x1b6b, 0x1b73),
    (0x1baa, 0x1be6),
    (0x1c37, 0x1c37),
    (0x1cd0, 0x1cd2),
    (0x1cd4, 0x1ce0),
    (0x1ce2, 0x1cf4),
    (0x1cf8, 0x1cf9),
    (0x1dc0, 0x1dff),
    (0x200b, 0x200f),
    (0x202a, 0x202e),
    (0x2060, 0x206f),
    (0x20d0, 0x20f0),
    (0x2cef, 0x2cf1),
    (0x2d7f, 0x2d7f),
    (0x302a, 0x302d),
    (0x3099, 0x309a),
    (0xa66f, 0xa672),
    (0xa67c, 0xa67d),
    (0xa6f0, 0xa6f1),
    (0xa806, 0xa806),
    (0xa82c, 0xa82c),
    (0xa8c4, 0xa8c4),
    (0xa8e0, 0xa8f1),
    (0xa92b, 0xa92d),
    (0xa953, 0xa953),
    (0xa9b3, 0xa9b3),
    (0xaabf, 0xaac1),
    (0xaaf6, 0xaaf6),
    (0xabed, 0xabed),
    (0xfe00, 0xfe0f),
    (0xfe20, 0xfe2f),
    (0xfeff, 0xfeff),
    (0xfff9, 0xfffb),
    (0x101fd, 0x101fd),
    (0x102e0, 0x102e0),
    (0x10a04, 0x10a0b),
    (0x10a38, 0x10a3f),
    (0x10ae5, 0x10ae6),
    (0x10d69, 0x10d6d),
    (0x10efc, 0x10eff),
    (0x10f46, 0x10f50),
    (0x10f82, 0x10f85),
    (0x11046, 0x11046),
    (0x11070, 0x11070),
    (0x1107f, 0x110ba),
    (0x110bd, 0x110bd),
    (0x110c3, 0x110cd),
    (0x11133, 0x11134),
    (0x11173, 0x11173),
    (0x111c9, 0x111cc),
    (0x11236, 0x11236),
    (0x112e9, 0x112ea),
    (0x1133b, 0x1133c),
    (0x11366, 0x11374),
    (0x113bb, 0x113c0),
    (0x113ce, 0x113ce),
    (0x113d0, 0x113d0),
    (0x113d2, 0x113d2),
    (0x113e1, 0x113e2),
    (0x11442, 0x11446),
    (0x1145e, 0x1145e),
    (0x114c2, 0x114c3),
    (0x115bf, 0x115c0),
    (0x1163f, 0x1163f),
    (0x116b7, 0x116b7),
    (0x1172b, 0x1172b),
    (0x11839, 0x1183a),
    (0x1193e, 0x11943),
    (0x119d8, 0x119e0),
    (0x11a33, 0x11a34),
    (0x11a47, 0x11a47),
    (0x11a98, 0x11a99),
    (0x11c37, 0x11c3f),
    (0x11d37, 0x11d45),
    (0x11d97, 0x11d97),
    (0x11f42, 0x11f42),
    (0x11f5a, 0x11f5a),
    (0x13430, 0x13455),
    (0x1611e, 0x16129),
    (0x1612d, 0x1612f),
    (0x16af0, 0x16af4),
    (0x16b30, 0x16b36),
    (0x16fe4, 0x16fe4),
    (0x1bc9d, 0x1bc9d),
    (0x1bca0, 0x1bca3),
    (0x1cf00, 0x1cf46),
    (0x1d167, 0x1d169),
    (0x1d173, 0x1d182),
    (0x1d185, 0x1d18b),
    (0x1d1aa, 0x1d1ad),
    (0x1d242, 0x1d244),
    (0x1da00, 0x1da36),
    (0x1da3b, 0x1da6c),
    (0x1da75, 0x1da75),
    (0x1da84, 0x1da84),
    (0x1da9b, 0x1daaf),
    (0x1e007, 0x1e025),
    (0x1e130, 0x1e136),
    (0x1e2ae, 0x1e2ae),
    (0x1e2ec, 0x1e2ef),
    (0x1e4ec, 0x1e4ef),
    (0x1e5ee, 0x1e5ef),
    (0x1e8d0, 0x1e8d6),
    (0x1e944, 0x1e94a),
    (0xe0001, 0xe01ef),
];

/// glibc's `iswalpha`: letters, and digits other than the ASCII ones.
fn is_alpha(c: char) -> bool {
    // The one use of `\d` that std has no equal for: decimal digits, not `½` or `²`.
    static DIGIT: std::sync::LazyLock<Option<regex::Regex>> = std::sync::LazyLock::new(|| regex::Regex::new(r"\A\d").ok());
    if c.is_ascii() {
        return c.is_ascii_alphabetic();
    }
    // Combining letters.
    if ('\u{363}'..='\u{36f}').contains(&c) {
        return false;
    }
    c.is_alphabetic() || (c.is_numeric() && DIGIT.as_ref().is_some_and(|d| d.is_match(c.encode_utf8(&mut [0; 4]))))
}

fn is_alnum(c: char) -> bool {
    c.is_ascii_digit() || is_alpha(c)
}

fn is_mark(c: char) -> bool {
    let c = u32::from(c);
    MARKS
        .binary_search_by(|(from, to)| {
            if c < *from {
                std::cmp::Ordering::Greater
            } else if c > *to {
                std::cmp::Ordering::Less
            } else {
                std::cmp::Ordering::Equal
            }
        })
        .is_ok()
}

/// A state, and how far the parser was in it.
#[derive(Clone, Copy)]
struct Position {
    state: S,
    at: usize,
    /// The length of the token so far.
    len: usize,
    /// Whether there is a character at `at`.
    char: bool,
    /// The rule that pushed the state above this one.
    pushed_at: Option<usize>,
}

struct Automaton<'a> {
    chars: &'a [char],
    /// The current state, last, and the pushed ones.
    stack: Vec<Position>,
    ignore: bool,
    want_host: bool,
    /// The start of the token being read.
    start: usize,
}

impl<'a> Automaton<'a> {
    fn new(chars: &'a [char]) -> Automaton<'a> {
        let first = Position { state: S::Base, at: 0, len: 0, char: false, pushed_at: None };
        Automaton { chars, stack: vec![first], ignore: false, want_host: false, start: 0 }
    }

    fn top(&mut self) -> &mut Position {
        let last = self.stack.len() - 1;
        &mut self.stack[last]
    }

    /// Reads a token of the wanted kind at the current position.
    fn sub_token(&mut self, wanted: Token) -> bool {
        let at = self.top().at;
        let mut inner = Automaton::new(&self.chars[at..]);
        if wanted == Token::Host {
            inner.want_host = true;
        } else {
            inner.stack.push(Position { state: S::UrlPathFirst, ..inner.stack[0] });
        }
        let Some((_, range)) = inner.next().filter(|(t, _)| *t == wanted) else { return false };
        let char = inner.top().char;
        let top = self.top();
        top.at += range.len();
        top.len += range.len();
        top.char = char;
        true
    }

    fn test(&mut self, test: Test) -> bool {
        let Position { at, char, .. } = *self.top();
        let c = self.chars.get(at).copied().filter(|_| char);
        let is = |f: fn(char) -> bool| c.is_some_and(f);
        match test {
            Test::Any => true,
            Test::End => c.is_none(),
            Test::Is(wanted) => c == Some(wanted),
            Test::Alpha => is(is_alpha),
            Test::AlNum => is(is_alnum),
            Test::NotAlNum => !is(is_alnum),
            Test::Digit => is(|c| c.is_ascii_digit()),
            Test::HexDigit => is(|c| c.is_ascii_hexdigit()),
            Test::Space => is(|c| c.is_whitespace() && !matches!(c, '\u{a0}' | '\u{2007}' | '\u{202f}')),
            Test::AsciiLetter => is(|c| c.is_ascii_alphabetic()),
            Test::Mark => is(is_mark),
            // Not the characters RFC 3986 disallows.
            Test::UrlChar => is(|c| c.is_ascii_graphic() && !matches!(c, '"' | '<' | '>' | '\\' | '^' | '`' | '{' | '|' | '}')),
            Test::Ignored => self.ignore,
            Test::StopHost => std::mem::take(&mut self.want_host),
            Test::Host => self.sub_token(Token::Host),
            Test::UrlPath => self.sub_token(Token::UrlPath),
        }
    }

    fn special(&mut self, special: Special) {
        let start = self.start;
        let top = self.top();
        match special {
            Special::None => return,
            Special::Tags => {
                let len = top.len;
                let tag: String = self.chars[start..].iter().take(len.min(9)).map(char::to_ascii_lowercase).collect();
                match tag.as_str() {
                    "<script" | "<style" => self.ignore = true,
                    "</script" | "</style" => self.ignore = false,
                    _ => {}
                }
                return;
            }
            Special::Furl | Special::Hyphen => top.at -= top.len,
            Special::VerVersion => {
                top.at -= top.len;
                top.len = 0;
            }
        }
        if matches!(special, Special::Furl) {
            self.want_host = true;
        }
    }

    /// The next token and where it is, in characters (`TParserGet`).
    fn next(&mut self) -> Option<(Token, Range<usize>)> {
        let end = self.chars.len();
        self.start = self.top().at;
        if self.start >= end {
            return None;
        }
        self.top().pushed_at = None;
        while self.top().at <= end {
            let top = self.top();
            top.char = top.at < end;
            let rules = rules(top.state);
            // After a pop, go on with the next test.
            let from = top.pushed_at.take().map_or(0, |i| i + 1);
            let index = (from..rules.len()).find(|i| self.test(rules[*i].test))?;
            let rule = &rules[index];
            self.special(rule.special);
            let found = rule.token.map(|t| {
                let len = std::mem::take(&mut self.top().len);
                (t, self.start..self.start + len)
            });
            let current = *self.top();
            let depth = self.stack.len();
            if rule.flags & POP != 0 {
                self.stack.pop();
            } else if rule.flags & PUSH != 0 {
                self.top().pushed_at = Some(index);
                self.stack.push(Position { pushed_at: None, ..current });
            } else if rule.flags & CLEAR != 0 {
                self.stack.remove(depth.checked_sub(2)?);
            } else if rule.flags & CLRALL != 0 {
                self.stack = vec![current];
            } else if rule.flags & MERGE != 0 {
                self.stack.pop();
                let top = self.stack.last_mut()?;
                *top = Position { state: top.state, pushed_at: top.pushed_at, ..current };
            }
            let top = self.stack.last_mut()?;
            if rule.to != S::Same {
                top.state = rule.to;
            }
            if rule.flags & BINGO != 0 {
                return found;
            }
            if top.at >= end && rule.flags & RERUN == 0 {
                return None;
            }
            if rule.flags & (RERUN | POP) == 0 && top.char {
                top.at += 1;
                top.len += 1;
            }
        }
        None
    }
}

/// The tokens of a document, with their text.
pub fn tokens(text: &str) -> Vec<(Token, &str)> {
    let chars: Vec<char> = text.chars().collect();
    let offsets: Vec<usize> = text.char_indices().map(|(i, _)| i).chain([text.len()]).collect();
    let mut parser = Automaton::new(&chars);
    std::iter::from_fn(|| parser.next()).map(|(t, r)| (t, &text[offsets[r.start]..offsets[r.end]])).collect()
}
