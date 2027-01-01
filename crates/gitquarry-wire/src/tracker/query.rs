//! Issue search syntax (`is:open label:"good first" assignee:me sort:updated-desc text`).
//!
//! Parsing is pure and total: any input yields a query or a [`QueryError`]
//! carrying the byte offset, so the UI and AI callers can point at the fault.
//! Names stay symbolic (`me`, `none`); resolving them is the caller's job.

use std::fmt;
use std::str::FromStr;

/// Longest accepted query, in bytes; bounds work done on untrusted input.
pub const MAX_QUERY_BYTES: usize = 512;
/// Most terms (`key:value` pairs and free words) a query may hold.
pub const MAX_QUERY_TERMS: usize = 16;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StateFilter {
    Open,
    Closed,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum QuerySort {
    CreatedAsc,
    CreatedDesc,
    UpdatedDesc,
    CommentsDesc,
}

/// `assignee:` value. `Me` is the requesting user, known only to the caller.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AssigneeFilter {
    Me,
    None,
    User(String),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MilestoneFilter {
    None,
    Named(String),
}

/// A parsed query. `assignee:none` and `no:assignee` (likewise milestone)
/// are the same filter; `no:label` is `no_label`, which excludes `labels`.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct IssueQuery {
    pub state: Option<StateFilter>,
    /// `is:confidential`. Matches nothing, rather than being refused, for
    /// whoever may see none.
    pub confidential: bool,
    /// Every label must match.
    pub labels: Vec<String>,
    pub no_label: bool,
    pub assignee: Option<AssigneeFilter>,
    pub milestone: Option<MilestoneFilter>,
    pub author: Option<String>,
    pub sort: Option<QuerySort>,
    pub text: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum QueryErrorKind {
    TooLong,
    TooManyTerms,
    UnterminatedQuote,
    BadEscape,
    UnexpectedQuote,
    /// A closing quote followed by something other than whitespace.
    ExpectedSpace,
    UnknownKey(String),
    EmptyValue,
    BadValue {
        key: &'static str,
        value: String,
    },
    DuplicateKey(&'static str),
    /// Two filters that cannot both hold (`label:x no:label`).
    Conflict(&'static str),
}

/// A query fault with the byte offset where it was detected.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct QueryError {
    pub position: usize,
    pub kind: QueryErrorKind,
}

impl fmt::Display for QueryError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "at byte {}: ", self.position)?;
        match &self.kind {
            QueryErrorKind::TooLong => write!(f, "query longer than {MAX_QUERY_BYTES} bytes"),
            QueryErrorKind::TooManyTerms => write!(f, "more than {MAX_QUERY_TERMS} terms"),
            QueryErrorKind::UnterminatedQuote => f.write_str("unterminated quote"),
            QueryErrorKind::BadEscape => f.write_str("only \\\" and \\\\ may be escaped"),
            QueryErrorKind::UnexpectedQuote => f.write_str("quote inside a word; quote the whole value"),
            QueryErrorKind::ExpectedSpace => f.write_str("expected a space after the closing quote"),
            QueryErrorKind::UnknownKey(k) => write!(f, "unknown key `{k}`; quote the term to search it as text"),
            QueryErrorKind::EmptyValue => f.write_str("empty value"),
            QueryErrorKind::BadValue { key, value } => write!(f, "`{value}` is not a valid value for `{key}`"),
            QueryErrorKind::DuplicateKey(k) => write!(f, "`{k}` given more than once"),
            QueryErrorKind::Conflict(why) => f.write_str(why),
        }
    }
}

impl std::error::Error for QueryError {}

fn err<T>(position: usize, kind: QueryErrorKind) -> Result<T, QueryError> {
    Err(QueryError { position, kind })
}

/// Reads one word at `start`: a quoted string (escapes `\"`, `\\`) or a bare
/// run up to whitespace. Returns the text and whether it was quoted.
fn read_word(input: &str, start: usize) -> Result<(String, bool, usize), QueryError> {
    let rest = &input[start..];
    if rest.starts_with('"') {
        let mut out = String::new();
        let mut chars = rest.char_indices().skip(1);
        while let Some((i, c)) = chars.next() {
            match c {
                '"' => {
                    let end = start + i + 1;
                    if input[end..].chars().next().is_some_and(|n| !n.is_whitespace()) {
                        return err(end, QueryErrorKind::ExpectedSpace);
                    }
                    return Ok((out, true, end));
                }
                '\\' => match chars.next() {
                    Some((_, e @ ('"' | '\\'))) => out.push(e),
                    _ => return err(start + i, QueryErrorKind::BadEscape),
                },
                c => out.push(c),
            }
        }
        return err(start, QueryErrorKind::UnterminatedQuote);
    }
    let len = rest.find(char::is_whitespace).unwrap_or(rest.len());
    let word = &rest[..len];
    if let Some(q) = word.find('"') {
        return err(start + q, QueryErrorKind::UnexpectedQuote);
    }
    Ok((word.to_owned(), false, start + len))
}

fn set_once<T>(slot: &mut Option<T>, value: T, key: &'static str, pos: usize) -> Result<(), QueryError> {
    if slot.is_some() {
        return err(pos, QueryErrorKind::DuplicateKey(key));
    }
    *slot = Some(value);
    Ok(())
}

impl FromStr for IssueQuery {
    type Err = QueryError;

    fn from_str(input: &str) -> Result<Self, QueryError> {
        if input.len() > MAX_QUERY_BYTES {
            return err(MAX_QUERY_BYTES, QueryErrorKind::TooLong);
        }
        let mut q = IssueQuery::default();
        let mut no_assignee = false;
        let mut no_milestone = false;
        let mut terms = 0;
        let mut pos = 0;
        while pos < input.len() {
            let Some(off) = input[pos..].find(|c: char| !c.is_whitespace()) else {
                break;
            };
            let start = pos + off;
            terms += 1;
            if terms > MAX_QUERY_TERMS {
                return err(start, QueryErrorKind::TooManyTerms);
            }
            let rest = &input[start..];
            let key_len = if rest.starts_with('"') {
                None
            } else {
                rest.find(|c: char| c == ':' || c.is_whitespace())
            };
            let key = key_len.filter(|&n| rest[n..].starts_with(':')).map(|n| &rest[..n]);
            let Some(key) = key else {
                let (word, _, end) = read_word(input, start)?;
                if word.is_empty() {
                    return err(start, QueryErrorKind::EmptyValue);
                }
                q.text.push(word);
                pos = end;
                continue;
            };
            let vstart = start + key.len() + 1;
            let (value, _, end) = read_word(input, vstart)?;
            if value.is_empty() {
                return err(vstart, QueryErrorKind::EmptyValue);
            }
            let bad = |key: &'static str| QueryError {
                position: vstart,
                kind: QueryErrorKind::BadValue {
                    key,
                    value: value.clone(),
                },
            };
            match key {
                "is" if value == "confidential" => {
                    if q.confidential {
                        return err(start, QueryErrorKind::DuplicateKey("is:confidential"));
                    }
                    q.confidential = true;
                }
                "is" => {
                    let s = match value.as_str() {
                        "open" => StateFilter::Open,
                        "closed" => StateFilter::Closed,
                        _ => return Err(bad("is")),
                    };
                    set_once(&mut q.state, s, "is", start)?;
                }
                "label" => q.labels.push(value),
                "assignee" => {
                    let a = match value.as_str() {
                        "me" => AssigneeFilter::Me,
                        "none" => AssigneeFilter::None,
                        _ => AssigneeFilter::User(value),
                    };
                    set_once(&mut q.assignee, a, "assignee", start)?;
                }
                "milestone" => {
                    let m = if value == "none" {
                        MilestoneFilter::None
                    } else {
                        MilestoneFilter::Named(value)
                    };
                    set_once(&mut q.milestone, m, "milestone", start)?;
                }
                "author" => set_once(&mut q.author, value, "author", start)?,
                "no" => match value.as_str() {
                    "label" => q.no_label = true,
                    "assignee" => no_assignee = true,
                    "milestone" => no_milestone = true,
                    _ => return Err(bad("no")),
                },
                "sort" => {
                    let s = match value.as_str() {
                        "created-asc" => QuerySort::CreatedAsc,
                        "created-desc" => QuerySort::CreatedDesc,
                        "updated-desc" => QuerySort::UpdatedDesc,
                        "comments-desc" => QuerySort::CommentsDesc,
                        _ => return Err(bad("sort")),
                    };
                    set_once(&mut q.sort, s, "sort", start)?;
                }
                other => return err(start, QueryErrorKind::UnknownKey(other.to_owned())),
            }
            pos = end;
        }
        if q.no_label && !q.labels.is_empty() {
            return err(0, QueryErrorKind::Conflict("`no:label` conflicts with `label:`"));
        }
        if no_assignee {
            if q.assignee.is_some_and(|a| a != AssigneeFilter::None) {
                return err(0, QueryErrorKind::Conflict("`no:assignee` conflicts with `assignee:`"));
            }
            q.assignee = Some(AssigneeFilter::None);
        }
        if no_milestone {
            if q.milestone.is_some_and(|m| m != MilestoneFilter::None) {
                return err(
                    0,
                    QueryErrorKind::Conflict("`no:milestone` conflicts with `milestone:`"),
                );
            }
            q.milestone = Some(MilestoneFilter::None);
        }
        Ok(q)
    }
}

/// Writes `s` quoted when a bare form would not parse back to it.
fn word(f: &mut fmt::Formatter<'_>, s: &str, quote_colon: bool) -> fmt::Result {
    let plain = !s.is_empty()
        && !s.contains(|c: char| c.is_whitespace() || c == '"' || c == '\\')
        && !(quote_colon && s.contains(':'));
    if plain {
        return f.write_str(s);
    }
    f.write_str("\"")?;
    for c in s.chars() {
        if matches!(c, '"' | '\\') {
            f.write_str("\\")?;
        }
        write!(f, "{c}")?;
    }
    f.write_str("\"")
}

/// Canonical form: fixed key order, labels and text in input order, so two
/// equal queries print identically and `parse(print(q)) == q`.
impl fmt::Display for IssueQuery {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let mut parts: Vec<String> = Vec::new();
        let mut push = |key: &str, v: &str| {
            parts.push(format!("{key}:{}", Quoted(v, false)));
        };
        match self.state {
            Some(StateFilter::Open) => push("is", "open"),
            Some(StateFilter::Closed) => push("is", "closed"),
            None => {}
        }
        if self.confidential {
            push("is", "confidential");
        }
        for l in &self.labels {
            push("label", l);
        }
        match &self.assignee {
            Some(AssigneeFilter::Me) => push("assignee", "me"),
            Some(AssigneeFilter::None) => push("no", "assignee"),
            Some(AssigneeFilter::User(u)) => push("assignee", u),
            None => {}
        }
        match &self.milestone {
            Some(MilestoneFilter::None) => push("no", "milestone"),
            Some(MilestoneFilter::Named(m)) => push("milestone", m),
            None => {}
        }
        if self.no_label {
            push("no", "label");
        }
        if let Some(a) = &self.author {
            push("author", a);
        }
        if let Some(s) = self.sort {
            push(
                "sort",
                match s {
                    QuerySort::CreatedAsc => "created-asc",
                    QuerySort::CreatedDesc => "created-desc",
                    QuerySort::UpdatedDesc => "updated-desc",
                    QuerySort::CommentsDesc => "comments-desc",
                },
            );
        }
        for (i, p) in parts.iter().enumerate() {
            if i > 0 {
                f.write_str(" ")?;
            }
            f.write_str(p)?;
        }
        for (i, t) in self.text.iter().enumerate() {
            if i > 0 || !parts.is_empty() {
                f.write_str(" ")?;
            }
            word(f, t, true)?;
        }
        Ok(())
    }
}

struct Quoted<'a>(&'a str, bool);

impl fmt::Display for Quoted<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        word(f, self.0, self.1)
    }
}
