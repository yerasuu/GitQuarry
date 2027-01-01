//! The routes a crate registers, read from its source. A router doesn't tell its
//! own, and a test that lists them by hand would miss the next one.

use std::collections::BTreeSet;
use std::path::Path;

const REGISTRATIONS: [&str; 6] = [
    ".route(",
    ".route_service(",
    ".nest(",
    ".nest_service(",
    ".fallback(",
    ".fallback_service(",
];
const METHODS: [&str; 7] = ["get", "post", "put", "delete", "patch", "head", "any"];

/// What the sources under `src` register, as `GET /path` for each method of a
/// route. Anything else that answers requests, and a route whose path or methods
/// aren't written in place, is given as its source, such as `.route(&path)`: a
/// caller who compares the result with a list fails on those too.
pub fn registered_routes(src: &Path) -> BTreeSet<String> {
    let mut routes = BTreeSet::new();
    for file in sources(src) {
        let source = std::fs::read_to_string(&file).unwrap();
        let code: String = source
            .lines()
            .filter(|line| !line.trim_start().starts_with("//"))
            .flat_map(|line| [line, "\n"])
            .collect();
        for call in REGISTRATIONS {
            for (at, _) in code.match_indices(call) {
                let arguments = arguments(&code[at + call.len()..]);
                routes.extend(registered(call, &arguments));
            }
        }
    }
    routes
}

fn sources(dir: &Path) -> Vec<std::path::PathBuf> {
    let mut files = Vec::new();
    for entry in std::fs::read_dir(dir).unwrap() {
        let path = entry.unwrap().path();
        if path.is_dir() {
            files.extend(sources(&path));
        } else if path.extension().is_some_and(|extension| extension == "rs") {
            files.push(path);
        }
    }
    files
}

/// The arguments of a call, from right after its opening parenthesis.
fn arguments(code: &str) -> Vec<String> {
    let (mut depth, mut quoted, mut escaped) = (0, false, false);
    let mut arguments = vec![String::new()];
    for c in code.chars() {
        if quoted {
            (quoted, escaped) = (escaped || c != '"', !escaped && c == '\\');
        } else {
            match c {
                '"' => quoted = true,
                '(' | '{' | '[' => depth += 1,
                ')' if depth == 0 => break,
                ')' | '}' | ']' => depth -= 1,
                ',' if depth == 0 => {
                    arguments.push(String::new());
                    continue;
                }
                _ => {}
            }
        }
        arguments.last_mut().unwrap().push(c);
    }
    arguments
}

fn registered(call: &str, arguments: &[String]) -> Vec<String> {
    let first = arguments[0].trim();
    let path = first.strip_prefix('"').and_then(|path| path.strip_suffix('"'));
    let methods: Vec<&str> = METHODS
        .into_iter()
        .filter(|method| arguments.get(1).is_some_and(|handlers| calls(handlers, method)))
        .collect();
    match path {
        Some(path) if call == ".route(" && !methods.is_empty() => methods
            .iter()
            .map(|method| format!("{} {path}", method.to_ascii_uppercase()))
            .collect(),
        _ => vec![format!("{call}{first})")],
    }
}

/// Whether `code` calls the function `name`, and not one whose name ends like it.
fn calls(code: &str, name: &str) -> bool {
    code.match_indices(&format!("{name}("))
        .any(|(at, _)| !code[..at].ends_with(|c: char| c.is_ascii_alphanumeric() || c == '_'))
}
