//! Keeps answers at a size a model can take: the API's own caps (512 KiB of
//! a file or a diff) are far above it. Every cut leaves a mark in the answer.

use serde_json::{Value, json};

/// Lines of a file or a patch in one answer when the call names no amount.
pub const DEFAULT_LINES: u32 = 400;
/// The most lines one answer holds, whatever the call asks for.
pub const MAX_LINES: u32 = 2000;
/// The most bytes of a file or a patch in one answer: a minified file fits
/// any line limit.
const MAX_TEXT_BYTES: usize = 64 * 1024;
/// The most bytes of one string in a list, such as a commit subject.
const MAX_FIELD_BYTES: usize = 2000;
/// The most files one diff answer lists.
const MAX_FILES: usize = 100;

/// Whole lines of a text, or the start of one line longer than the cap.
struct Window<'a> {
    text: &'a str,
    count: u64,
    /// The text goes on after this window.
    more: bool,
    /// The window's only line is cut inside.
    split: bool,
}

/// The lines of `text` from `start` (1-based), at most `max_lines` of them
/// and [`MAX_TEXT_BYTES`].
fn window(text: &str, start: u64, max_lines: u64) -> Window<'_> {
    let mut from = None;
    let mut offset = 0;
    let mut count = 0;
    let cut = |from: Option<usize>, to, count, more| Window {
        text: from.and_then(|from| text.get(from..to)).unwrap_or_default(),
        count,
        more,
        split: false,
    };
    for (number, line) in (1u64..).zip(text.split_inclusive('\n')) {
        let begin = offset;
        offset += line.len();
        if number < start {
            continue;
        }
        let first = *from.get_or_insert(begin);
        if count == max_lines {
            return cut(from, begin, count, true);
        }
        if offset - first > MAX_TEXT_BYTES {
            if count > 0 {
                return cut(from, begin, count, true);
            }
            return Window {
                text: prefix(line, MAX_TEXT_BYTES),
                count: 1,
                more: offset < text.len(),
                split: true,
            };
        }
        count += 1;
    }
    cut(from, offset, count, false)
}

/// The longest start of `text` of at most `max` bytes that ends on a
/// character boundary.
fn prefix(text: &str, max: usize) -> &str {
    text.get(..text.floor_char_boundary(max)).unwrap_or(text)
}

/// Cuts the `content` of a blob answer that was asked for up to line
/// `asked_end`, when the caller wanted up to `wanted_end` (`None` for the
/// whole file), and makes `truncated` true whenever there is more to read:
/// the server only knows it was asked for less. `next_start` is the line to
/// go on from.
pub fn blob(body: &mut Value, asked_end: u64, wanted_end: Option<u64>) {
    let (Some(content), Some(first)) = (body["content"].as_str(), body["start_line"].as_u64()) else {
        if body["truncated"] == true {
            body["note"] = json!("the rest of this file is past what the server reads of a file");
        }
        return;
    };
    let server_cut = body["truncated"] == true;
    let kept = window(content, 1, u64::from(MAX_LINES));
    let last = first + kept.count.saturating_sub(1);
    let total = body["lines"].as_u64();
    let in_file = total.is_none_or(|total| last < total);
    let short_of_wanted = wanted_end.is_none_or(|end| end > asked_end) && last >= asked_end && in_file;
    let split = kept.split || (server_cut && !kept.more && !content.ends_with('\n'));
    let text = kept.text.to_string();
    let truncated = server_cut || kept.more || split || short_of_wanted;

    body["content"] = json!(text);
    body["end_line"] = json!(last);
    body["truncated"] = json!(truncated);
    if truncated {
        let mut notes = Vec::new();
        if split {
            notes.push(format!("line {last} is too long and was cut; its rest can't be read"));
        }
        if in_file {
            let next = last + 1;
            body["next_start"] = json!(next);
            notes.push(format!("the file goes on; call again with start={next}"));
        }
        body["note"] = json!(notes.join("; "));
    }
}

/// Cuts the `patch` of a diff answer to at most `max_lines` from the patch
/// line `start`, and its `files` to [`MAX_FILES`]. `next_start` is the patch
/// line to go on from; what the server itself left out can only be reached
/// with a narrower path. `false` when `start` is past the end of the patch.
pub fn diff(body: &mut Value, start: u64, max_lines: u32) -> bool {
    let patch = body["patch"].as_str().unwrap_or_default();
    let kept = window(patch, start, u64::from(max_lines));
    if kept.count == 0 && start > 1 {
        return false;
    }
    let server_cut = body["truncated"] == true;
    let next = start + kept.count;
    let (more, split) = (kept.more, kept.split);
    let text = kept.text.to_string();
    let files = body["files"].as_array().map_or(0, Vec::len);

    let mut notes = Vec::new();
    if split {
        notes.push(format!("patch line {} is too long and was cut", next - 1));
    }
    if more {
        body["next_start"] = json!(next);
        notes.push(format!(
            "the patch goes on; call again with start={next} and rev set to `revision`, or with a narrower path"
        ));
    }
    if server_cut {
        notes.push("the server cut this diff at its size cap; a narrower path shows what is missing".to_string());
    }
    if files > MAX_FILES {
        notes.push(format!("`files` lists {MAX_FILES} of {files}"));
    }
    body["patch"] = json!(text);
    body["truncated"] = json!(!notes.is_empty());
    if !notes.is_empty() {
        body["note"] = json!(notes.join("; "));
    }
    if let Some(list) = body["files"].as_array_mut() {
        list.truncate(MAX_FILES);
    }
    true
}

/// Cuts every string over [`MAX_FIELD_BYTES`] in `value`, ending it in
/// `[truncated]`.
pub fn fields(value: &mut Value) {
    match value {
        Value::String(text) if text.len() > MAX_FIELD_BYTES => {
            *text = format!("{}... [truncated]", prefix(text, MAX_FIELD_BYTES));
        }
        Value::Array(items) => items.iter_mut().for_each(fields),
        Value::Object(entries) => entries.values_mut().for_each(fields),
        Value::Null | Value::Bool(_) | Value::Number(_) | Value::String(_) => {}
    }
}
