//! `aclitem`: one entry of an access control list, `grantee=privileges/grantor` (`acl.c`).
//! Roles are names here; the executor checks that they exist.

use crate::{SqlError, SqlResult, code};

/// Privilege letters in `aclitem` output order (Postgres' ACL bit order).
pub const LETTERS: &str = "arwdDxtXUCTcsAm";

/// The privileges `aclexplode` and `makeaclitem` name, by letter.
pub const NAMES: &[(char, &str)] = &[
    ('a', "INSERT"),
    ('r', "SELECT"),
    ('w', "UPDATE"),
    ('d', "DELETE"),
    ('D', "TRUNCATE"),
    ('x', "REFERENCES"),
    ('t', "TRIGGER"),
    ('X', "EXECUTE"),
    ('U', "USAGE"),
    ('C', "CREATE"),
    ('T', "TEMPORARY"),
    ('c', "CONNECT"),
    ('s', "SET"),
    ('A', "ALTER SYSTEM"),
    ('m', "MAINTAIN"),
];

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AclItem {
    /// "" is PUBLIC.
    pub grantee: String,
    /// None when the input named none: the bootstrap superuser.
    pub grantor: Option<String>,
    pub privileges: Vec<char>,
    /// The privileges held WITH GRANT OPTION.
    pub grantable: Vec<char>,
}

fn invalid(message: impl Into<String>) -> SqlError {
    SqlError::new(code::INVALID_TEXT_REPRESENTATION, message)
}

/// A role name as `aclitem` output writes it (`putid`): quoted unless alphanumeric or `_`.
pub fn quote_role(name: &str) -> String {
    if name.chars().all(|c| c.is_ascii_alphanumeric() || c == '_') {
        return name.to_owned();
    }
    format!("\"{}\"", name.replace('"', "\"\""))
}

/// Reads one role name or key word (`getid`), skipping the white space around it.
fn read_id(s: &str) -> (String, &str) {
    let mut rest = s.trim_start_matches(|c: char| c.is_ascii_whitespace());
    let mut out = String::new();
    let mut quoted = false;
    while let Some(c) = rest.chars().next() {
        if !quoted && c != '"' && c != '_' && c.is_ascii() && !c.is_ascii_alphanumeric() {
            break;
        }
        rest = &rest[c.len_utf8()..];
        if c != '"' {
            out.push(c);
        } else if quoted && rest.starts_with('"') {
            out.push('"');
            rest = &rest[1..];
        } else {
            quoted = !quoted;
        }
    }
    (out, rest.trim_start_matches(|c: char| c.is_ascii_whitespace()))
}

impl AclItem {
    /// `aclitemin`: `[group | user] name=letters[/grantor]`.
    pub fn parse(s: &str) -> SqlResult<AclItem> {
        let (mut grantee, mut rest) = read_id(s);
        if !rest.starts_with('=') {
            if grantee != "group" && grantee != "user" {
                return Err(
                    invalid(format!("unrecognized key word: \"{grantee}\"")).with_hint("ACL key word must be \"group\" or \"user\".")
                );
            }
            (grantee, rest) = read_id(rest);
            if grantee.is_empty() {
                return Err(invalid("missing name").with_hint("A name must follow the \"group\" or \"user\" key word."));
            }
        }
        rest = rest.strip_prefix('=').ok_or_else(|| invalid("missing \"=\" sign"))?;
        let (mut privileges, mut grantable): (Vec<char>, Vec<char>) = (Vec::new(), Vec::new());
        let mut last = None;
        while let Some(c) = rest.chars().next().filter(|c| c.is_ascii_alphabetic() || *c == '*') {
            rest = &rest[1..];
            if c == '*' {
                grantable.extend(last);
                continue;
            }
            if !LETTERS.contains(c) {
                return Err(invalid(format!("invalid mode character: must be one of \"{LETTERS}\"")));
            }
            privileges.push(c);
            last = Some(c);
        }
        let mut grantor = None;
        if let Some(after) = rest.strip_prefix('/') {
            let (name, after) = read_id(after);
            if name.is_empty() {
                return Err(invalid("a name must follow the \"/\" sign"));
            }
            grantor = Some(name);
            rest = after;
        }
        if !rest.trim_start_matches(|c: char| c.is_ascii_whitespace()).is_empty() {
            return Err(invalid("extra garbage at the end of the ACL specification"));
        }
        Ok(AclItem { grantee, grantor, privileges, grantable })
    }
}

/// `aclitemout`: letters in ACL bit order, `*` after a grantable one.
impl std::fmt::Display for AclItem {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}=", quote_role(&self.grantee))?;
        for c in LETTERS.chars().filter(|c| self.privileges.contains(c)) {
            write!(f, "{c}{}", if self.grantable.contains(&c) { "*" } else { "" })?;
        }
        match &self.grantor {
            Some(g) => write!(f, "/{}", quote_role(g)),
            None => Ok(()),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn canonical(s: &str) -> String {
        AclItem::parse(s).map_or_else(|e| e.message, |i| i.to_string())
    }

    #[test]
    fn items_print_canonically() {
        for (input, want) in [
            ("=r/postgres", "=r/postgres"),
            ("bob=wr*a/postgres", "bob=ar*w/postgres"),
            ("group bob=r/postgres", "bob=r/postgres"),
            ("\"q\"\"x\"=/a", "\"q\"\"x\"=/a"),
            ("\"a b\"=r/é", "\"a b\"=r/\"é\""),
        ] {
            assert_eq!(canonical(input), want, "{input}");
        }
    }

    #[test]
    fn invalid_items_fail_as_aclitemin_does() {
        for (input, want) in [
            ("", "unrecognized key word: \"\""),
            ("bob", "unrecognized key word: \"bob\""),
            ("user /a", "missing name"),
            ("user bob", "missing \"=\" sign"),
            ("bob=q/a", "invalid mode character: must be one of \"arwdDxtXUCTcsAm\""),
            ("bob=r/", "a name must follow the \"/\" sign"),
            ("bob= r/a", "extra garbage at the end of the ACL specification"),
            ("bob=r/a x", "extra garbage at the end of the ACL specification"),
        ] {
            assert_eq!(canonical(input), want, "{input}");
        }
    }
}
