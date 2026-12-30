//! Everything `gq` writes to the terminal goes through here: results on
//! stdout, human notes, progress and errors on stderr. Keeping it in one
//! place is what keeps stdout a single parseable document under `--json`.

use crate::error::{Error, Result};
use serde_json::Value;
use std::borrow::Cow;
use std::fmt::Write as _;
use std::io::{BufRead, IsTerminal, Write};

/// How results are printed: `--json` prints each command's one JSON
/// document, anything else prints text for a person.
#[derive(Debug, Clone, Copy)]
pub struct Output {
    pub json: bool,
    pub verbose: bool,
}

impl Output {
    /// Prints `body` as is under `--json`, else what `human` makes of it.
    pub fn show(&self, body: &Value, human: impl FnOnce(&Value) -> String) {
        if self.json {
            json(body);
        } else {
            text(&human(body));
        }
    }

    /// A line for a person, on stderr; never part of the result.
    pub fn note(&self, line: &str) {
        if !self.json {
            note(line);
        }
    }

    /// A line `--verbose` asks for, on stderr.
    pub fn trace(&self, line: &str) {
        if self.verbose {
            note(line);
        }
    }

    /// The failure on stderr, and under `--json` its document on stdout.
    pub fn error(&self, error: &Error) {
        if self.json {
            json(&error.to_json());
        }
        note(&format!("gq: {error}"));
    }

    /// A diff answer: under `--json` as it is, else its patch, byte for byte so
    /// it can be applied, with what the patch leaves out in notes.
    pub fn diff(&self, body: &Value) -> Result<()> {
        if self.json {
            json(body);
            return Ok(());
        }
        raw(body["patch"].as_str().unwrap_or_default().as_bytes())?;
        let binary: Vec<&str> = body["files"]
            .as_array()
            .map(Vec::as_slice)
            .unwrap_or_default()
            .iter()
            .filter(|f| f["binary"].as_bool() == Some(true))
            .filter_map(|f| f["path"].as_str())
            .collect();
        if !binary.is_empty() {
            self.note(&format!("binary files changed: {}", binary.join(", ")));
        }
        if body["truncated"].as_bool() == Some(true) {
            self.note("the diff was cut at the server's size cap; pass a narrower path to see the rest");
        }
        Ok(())
    }

    /// Under a list printed for a person, what is missing from it and how to
    /// get the next page.
    pub fn more(&self, body: &Value) {
        if let Some(count) = body.get("unreadable").and_then(Value::as_u64).filter(|n| *n > 0) {
            self.note(&format!(
                "incomplete: the server left out {count} it can't read because the stored record is damaged; its log names them"
            ));
        }
        if let Some(cursor) = body.get("next_cursor").and_then(Value::as_str) {
            self.note(&format!("more results: pass --cursor {cursor} (or --all)"));
        }
    }
}

pub fn json(body: &Value) {
    // The command's result document: the CLI's output, not a diagnostic.
    println!("{body}");
}

/// `s` with every control character but `\n` and `\t` spelled as `\xNN`
/// (`\u{NNNN}` for C1), since a commit subject, MR title or search line is
/// attacker-chosen and a raw ESC or OSC sequence would act on the reader's
/// terminal. Only the human output goes through this; `--json` keeps the
/// server's bytes, its own escaping already makes them inert.
fn defang(s: &str) -> Cow<'_, str> {
    let hostile = |c: char| c.is_control() && c != '\n' && c != '\t';
    if !s.contains(hostile) {
        return Cow::Borrowed(s);
    }
    let mut out = String::with_capacity(s.len());
    for c in s.chars() {
        if !hostile(c) {
            out.push(c);
        } else if c.is_ascii() {
            let _ = write!(out, "\\x{:02x}", u32::from(c));
        } else {
            let _ = write!(out, "\\u{{{:x}}}", u32::from(c));
        }
    }
    Cow::Owned(out)
}

/// `body` on stdout, ending in exactly one newline unless empty. Control
/// characters other than `\n` and `\t` are shown escaped, never sent.
pub fn text(body: &str) {
    if body.is_empty() {
        return;
    }
    let body = defang(body);
    let mut out = std::io::stdout().lock();
    let _ = out.write_all(body.as_bytes());
    if !body.ends_with('\n') {
        let _ = out.write_all(b"\n");
    }
}

/// Bytes on stdout exactly as given (`gq api`, `cat` of a raw body).
pub fn raw(body: &[u8]) -> Result<()> {
    let mut out = std::io::stdout().lock();
    out.write_all(body)?;
    out.flush()?;
    Ok(())
}

pub fn note(line: &str) {
    // Human-facing CLI output on stderr, kept off the result stream.
    eprintln!("{line}");
}

pub fn completion(shell: clap_complete::Shell, command: &mut clap::Command) {
    clap_complete::generate(shell, command, "gq", &mut std::io::stdout());
}

/// Asks `question` on stderr and reads a y/N answer from the terminal.
/// Refuses (`usage`, exit 2) when stdin or stderr is not a terminal, so a
/// script or an agent never hangs on a prompt it can't see.
pub fn confirm(question: &str) -> Result<()> {
    if !std::io::stdin().is_terminal() || !std::io::stderr().is_terminal() {
        return Err(Error::usage(format!("{question}: refusing without confirmation"))
            .with_hint("pass --yes to confirm when not running in a terminal"));
    }
    // The prompt itself, on stderr so stdout stays the result.
    eprint!("{question}? [y/N] ");
    let _ = std::io::stderr().flush();
    let mut answer = String::new();
    std::io::stdin().lock().read_line(&mut answer)?;
    if matches!(answer.trim(), "y" | "Y" | "yes" | "Yes" | "YES") {
        Ok(())
    } else {
        Err(Error::aborted())
    }
}

/// `rows` as left-aligned columns under `header`, two spaces apart; the
/// last column is never padded.
pub fn table(header: &[&str], rows: &[Vec<String>]) -> String {
    let mut widths: Vec<usize> = header.iter().map(|h| h.chars().count()).collect();
    for row in rows {
        for (width, cell) in widths.iter_mut().zip(row) {
            *width = (*width).max(cell.chars().count());
        }
    }
    let mut out = String::new();
    let mut line = |cells: &mut dyn Iterator<Item = &str>| {
        let cells: Vec<&str> = cells.collect();
        let last = cells.len().saturating_sub(1);
        for (i, (cell, width)) in cells.iter().zip(&widths).enumerate() {
            if i == last {
                out.push_str(cell);
            } else {
                out.push_str(&format!("{cell:<width$}  "));
            }
        }
        out.push('\n');
    };
    line(&mut header.iter().copied());
    for row in rows {
        line(&mut row.iter().map(String::as_str));
    }
    out
}

/// `body[key]` for a person: a string as is, `null` or absent as `-`,
/// anything else as JSON.
pub fn field(body: &Value, key: &str) -> String {
    match body.get(key) {
        None | Some(Value::Null) => "-".to_string(),
        Some(Value::String(s)) => defang(s).into_owned(),
        Some(other) => other.to_string(),
    }
}

/// `body[key]` as a list of strings joined with `, `, `-` when empty.
pub fn list(body: &Value, key: &str) -> String {
    let joined = body
        .get(key)
        .and_then(Value::as_array)
        .map(|items| items.iter().filter_map(Value::as_str).collect::<Vec<_>>().join(", "))
        .unwrap_or_default();
    if joined.is_empty() { "-".to_string() } else { joined }
}

/// What `token` may do, as in `contents:write, issues:read`; `-` for a git token.
pub fn permissions(token: &Value) -> String {
    let named = token["permissions"].as_object().into_iter().flatten();
    let named: Vec<String> = named
        .filter_map(|(resource, level)| Some(format!("{resource}:{}", level.as_str()?)))
        .collect();
    if named.is_empty() {
        return "-".to_string();
    }
    defang(&named.join(", ")).into_owned()
}

/// Where `token[key]` says a permission is held: `own`, or the uids it lists.
pub fn places(token: &Value, key: &str) -> String {
    match token[key].get("listed") {
        Some(_) => list(&token[key], "listed"),
        None => field(token, key),
    }
}

/// The groups and personal namespaces `token` names, as in `<uid>:developer`;
/// `-` for none.
pub fn namespaces(token: &Value) -> String {
    let named: Vec<String> = token["namespaces"]
        .as_array()
        .into_iter()
        .flatten()
        .map(|place| format!("{}:{}", field(place, "uid"), field(place, "ceiling")))
        .collect();
    if named.is_empty() {
        "-".to_string()
    } else {
        named.join(", ")
    }
}

/// Everywhere `token` reaches, in one line: how many repos it names, its
/// namespaces and where its other permissions are held; `-` for nowhere.
pub fn selection(token: &Value) -> String {
    let mut parts = Vec::new();
    match token["repos"].as_array().map_or(0, Vec::len) {
        0 => {}
        1 => parts.push("1 repo".to_string()),
        repos => parts.push(format!("{repos} repos")),
    }
    if token["namespaces"].as_array().is_some_and(|named| !named.is_empty()) {
        parts.push(format!("namespaces {}", namespaces(token)));
    }
    for (key, label) in [
        ("create_in", "creates in"),
        ("groups", "groups"),
        ("packages_in", "packages"),
    ] {
        if !token[key].is_null() {
            parts.push(format!("{label} {}", places(token, key)));
        }
    }
    if parts.is_empty() {
        "-".to_string()
    } else {
        parts.join("; ")
    }
}

/// The `items` array of a listing, empty when absent.
pub fn items(body: &Value) -> &[Value] {
    body.get("items").and_then(Value::as_array).map_or(&[], Vec::as_slice)
}

/// The first `n` characters of a sha.
pub fn short(sha: &str) -> String {
    sha.chars().take(10).collect()
}
