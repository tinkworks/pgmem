//! Text order under a linguistic collation (`COLLATE unicode`, `"de-x-icu"`, `"en_US"`).
//!
//! The database's own order is bytewise (`C.UTF-8`), so [`pgmem_types::compare_values`] needs no
//! collation. Where an expression has a linguistic one, the binder wraps what is compared in
//! [`Linguistic::key`]: a `bytea` whose byte order is the collation's order. The keys of two
//! strings are equal only when the strings are, as PostgreSQL's deterministic collations break
//! ties bytewise; so `=`, DISTINCT, GROUP BY, hashing and unique indexes need no key.

use super::imported;
use crate::bind::collate::Collation;
use crate::eval::EvalCtx;
use crate::plan::{Expr, Func};
use icu_collator::options::{AlternateHandling, CollatorOptions, MaxVariable, Strength};
use icu_collator::{Collator, CollatorBorrowed};
use icu_locale_core::Locale;
use pgmem_catalog::Oid;
use pgmem_types::{SqlResult, Type, Value};
use std::sync::{LazyLock, OnceLock, PoisonError, RwLock};

/// `pg_collation.oid` of `unicode`, the root locale of ICU.
const UNICODE: Oid = 963;
/// A `COLLATE` name that is accepted, not listed in `pg_collation` and compared bytewise.
pub(crate) const UNLISTED: Oid = Oid::MAX;
/// The libc locales a machine may have beyond those of [`imported`] have no fixed OID, and pgmem
/// does not list them: the one named `n`th in this process gets `FIRST_NAMED + n`.
const FIRST_NAMED: Oid = Oid::MAX - 0xFFFF;

struct Rules {
    collator: CollatorBorrowed<'static>,
    /// glibc compares punctuation and symbols after everything else.
    libc: bool,
}

static NAMED: RwLock<Vec<(String, Rules)>> = RwLock::new(Vec::new());
static ROOT: LazyLock<Option<Rules>> = LazyLock::new(|| rules("und-x-icu"));
/// The rules of each of [`imported::all`], made when first used.
static IMPORTED: LazyLock<Vec<OnceLock<Option<Rules>>>> = LazyLock::new(|| imported::all().iter().map(|_| OnceLock::new()).collect());

/// The rules of a collation `initdb` imports from ICU (`de-x-icu`, `zh-Hant-TW-x-icu`) or
/// from libc (`de_DE`, `de_DE.utf8`, `de_DE.utf8@euro`). None for any other name.
fn rules(name: &str) -> Option<Rules> {
    let mut options = CollatorOptions::default();
    let (tag, libc) = match name.strip_suffix("-x-icu") {
        Some(tag) => (tag.to_owned(), false),
        None => {
            options.strength = Some(Strength::Tertiary);
            options.alternate_handling = Some(AlternateHandling::Shifted);
            options.max_variable = Some(MaxVariable::Symbol);
            let base = name.split(['.', '@']).next()?;
            let (language, region) = base.split_once('_')?;
            let lower = (2..=3).contains(&language.len()) && language.bytes().all(|b| b.is_ascii_lowercase());
            if !lower || region.len() != 2 || !region.bytes().all(|b| b.is_ascii_uppercase()) {
                return None;
            }
            (format!("{language}-{region}"), true)
        }
    };
    let locale: Locale = tag.parse().ok()?;
    Some(Rules { collator: Collator::try_new((&locale).into(), options).ok()?, libc })
}

/// The number expressions carry for a `COLLATE` name that `pg_collation` does not list.
pub(crate) fn unlisted_oid(name: &str) -> Oid {
    let numbered = |n: usize| Oid::try_from(n).ok().and_then(|n| FIRST_NAMED.checked_add(n)).filter(|oid| *oid < UNLISTED);
    let position = |named: &[(String, Rules)]| named.iter().position(|(n, _)| n == name);
    if let Some(n) = position(&NAMED.read().unwrap_or_else(PoisonError::into_inner)) {
        return numbered(n).unwrap_or(UNLISTED);
    }
    let Some(rules) = rules(name) else { return UNLISTED };
    let mut named = NAMED.write().unwrap_or_else(PoisonError::into_inner);
    // Another session may have named it since.
    let n = position(&named).unwrap_or(named.len());
    let Some(oid) = numbered(n) else { return UNLISTED };
    if n == named.len() {
        named.push((name.to_owned(), rules));
    }
    oid
}

/// Whether [`unlisted_oid`] made up the OID.
pub(crate) fn is_unlisted(oid: Oid) -> bool {
    oid >= FIRST_NAMED
}

/// The linguistic collation some text is compared with.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Linguistic {
    oid: Oid,
    /// `character(n)`: trailing spaces do not count.
    padded: bool,
}

impl Linguistic {
    /// None when values of type `ty` with this collation compare as [`pgmem_types::compare_values`]
    /// does.
    pub(crate) fn of(collation: Collation, ty: &Type) -> Option<Linguistic> {
        let (Collation::Implicit(oid) | Collation::Explicit(oid)) = collation else { return None };
        let linguistic = oid == UNICODE
            || (FIRST_NAMED..UNLISTED).contains(&oid)
            || imported::by_oid(oid).is_some_and(imported::Imported::is_linguistic);
        if !linguistic || !crate::bind::ddl::collatable(ty) {
            return None;
        }
        let base = ty.base();
        let padded = base == Type::Bpchar || base.element().is_some_and(|e| e.base() == Type::Bpchar);
        Some(Linguistic { oid, padded })
    }

    /// `v` as a value that compares in the collation's order; an array element by element.
    pub(crate) fn key(self, v: &Value) -> Value {
        match v {
            Value::Text(s) => Value::Bytea(self.text_key(s)),
            // `citextcmp` compares the lower-cased strings.
            Value::CiText(s) => Value::Bytea(self.text_key(&s.to_lowercase())),
            Value::Array(items) => Value::Array(items.iter().map(|i| self.key(i)).collect()),
            Value::BoundedArray(lower, items) => Value::BoundedArray(lower.clone(), items.iter().map(|i| self.key(i)).collect()),
            Value::ArrayElement(array) => Value::ArrayElement(Box::new(self.key(array))),
            other => other.clone(),
        }
    }

    fn text_key(self, s: &str) -> Vec<u8> {
        let s = if self.padded { s.trim_end_matches(' ') } else { s };
        if self.oid == UNICODE {
            return ROOT.as_ref().map_or_else(|| s.as_bytes().to_vec(), |r| r.key(s));
        }
        if let Some(i) = imported::position(self.oid) {
            let rules = IMPORTED.get(i).and_then(|r| r.get_or_init(|| rules(imported::all().get(i)?.name)).as_ref());
            return rules.map_or_else(|| s.as_bytes().to_vec(), |r| r.key(s));
        }
        let named = NAMED.read().unwrap_or_else(PoisonError::into_inner);
        let rules = self.oid.checked_sub(FIRST_NAMED).and_then(|n| named.get(usize::try_from(n).ok()?));
        rules.map_or_else(|| s.as_bytes().to_vec(), |(_, r)| r.key(s))
    }

    /// The bound `e` as an expression that compares in the collation's order. Whatever also
    /// needs the value of `e` takes [`Self::args`] instead: `e` may be volatile.
    pub(crate) fn wrap(self, e: Expr) -> Expr {
        let func = Func { name: "__pgmem_collation_key", f: collation_key, strict: true, immutable: Some(true) };
        let [oid, padded] = self.args();
        Expr::Call { func, args: vec![e, oid, padded] }
    }

    /// The collation as arguments of a function that computes the keys itself.
    pub(crate) fn args(self) -> [Expr; 2] {
        [Expr::Const(Value::Oid(self.oid)), Expr::Const(Value::Bool(self.padded))]
    }

    /// The collation [`Self::args`] passed.
    pub(crate) fn from_args(args: &[Value]) -> Option<Linguistic> {
        match args {
            [Value::Oid(oid), Value::Bool(padded)] => Some(Linguistic { oid: *oid, padded: *padded }),
            _ => None,
        }
    }
}

/// [`Linguistic::wrap`] when there is a collation to apply.
pub(crate) fn keyed(e: Expr, collation: Option<Linguistic>) -> Expr {
    match collation {
        Some(c) => c.wrap(e),
        None => e,
    }
}

fn collation_key(args: &[Value], _: &EvalCtx) -> SqlResult<Value> {
    let [v, collation @ ..] = args else { return Ok(Value::Null) };
    Ok(Linguistic::from_args(collation).map_or(Value::Null, |c| c.key(v)))
}

impl Rules {
    /// The collator's sort key, which has no zero byte, then what breaks its ties.
    fn key(&self, s: &str) -> Vec<u8> {
        let mut out = Vec::with_capacity(s.len().saturating_mul(4));
        let Ok(_) = self.collator.write_sort_key_to(s, &mut out);
        out.push(0);
        if self.libc {
            // The last level of glibc's `iso14651_t1`: the ignored characters by position, before
            // the others, which are equal by now.
            let level = |c: char| if c.is_ascii_punctuation() && c != '$' || c == ' ' { u32::from(c) } else { u32::MAX };
            out.extend(s.chars().flat_map(|c| level(c).to_be_bytes()));
            out.extend([0; 4]);
        }
        out.extend(s.as_bytes());
        out
    }
}

#[cfg(test)]
mod tests {
    use super::{Linguistic, UNLISTED, rules, unlisted_oid};
    use crate::bind::collate::Collation;
    use pgmem_types::{Type, Value};

    fn sorted(name: &str, items: &str) -> String {
        let rules = rules(name).expect("a linguistic collation");
        let mut items: Vec<&str> = items.split('|').collect();
        items.sort_by_cached_key(|s| rules.key(s));
        items.join("|")
    }

    // The expected orders are PostgreSQL 18.7's, with ICU and glibc 2.39.
    #[test]
    fn order_by_locale() {
        assert_eq!(sorted("und-x-icu", "B|b|A|a|é|e|f|a b|ab|a-b"), "a|A|a b|a-b|ab|b|B|e|é|f");
        assert_eq!(
            sorted("en_US", "co-op|coop|CO-OP|a b|A b|a c|a_b|a-b|a.b|ab|aB|ac"),
            "a b|a-b|a.b|a_b|ab|aB|A b|a c|ac|co-op|coop|CO-OP"
        );
        assert_eq!(sorted("de-x-icu", "z|ö|o|p"), "o|ö|p|z");
        assert_eq!(sorted("sv-x-icu", "z|ö|o|p"), "o|p|z|ö");
    }

    #[test]
    fn keys_hold_one_level_separator() {
        for name in ["und-x-icu", "ja-x-icu", "en_US"] {
            let rules = rules(name).expect("a linguistic collation");
            for c in ('\u{1}'..='\u{ffff}').chain(['😀', '\u{10ffff}']) {
                let mut key = Vec::new();
                let Ok(_) = rules.collator.write_sort_key_to(&format!("a{c}b"), &mut key);
                assert!(!key.contains(&0), "{name} {c:?}");
            }
        }
    }

    #[test]
    fn names() {
        assert_eq!(unlisted_oid("en_US"), unlisted_oid("en_US"));
        assert_ne!(unlisted_oid("en_US"), unlisted_oid("en_US.utf8"));
        for bytewise in ["C.utf8", "C.UTF-8", "nosuch", "en", "EN_us"] {
            assert_eq!(unlisted_oid(bytewise), UNLISTED, "{bytewise}");
        }
    }

    #[test]
    fn only_text_with_a_linguistic_collation_has_keys() {
        let unicode = Collation::Implicit(963);
        assert!(Linguistic::of(unicode, &Type::Int4).is_none());
        assert!(Linguistic::of(Collation::Implicit(950), &Type::Text).is_none());
        assert!(Linguistic::of(Collation::Conflict, &Type::Text).is_none());
        let bpchar = Linguistic::of(unicode, &Type::Bpchar).expect("linguistic");
        assert_eq!(bpchar.key(&Value::Text("a ".into())), bpchar.key(&Value::Text("a".into())));
        let text = Linguistic::of(unicode, &Type::Text).expect("linguistic");
        assert_ne!(text.key(&Value::Text("a ".into())), text.key(&Value::Text("a".into())));
    }
}
