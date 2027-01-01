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
/// The most files one diff answer lists, and the most strings of a list
/// inside an item, such as the paths a merge request conflicts in.
const MAX_FILES: usize = 100;
/// The most bytes of a merge request's description in one answer: half, so
/// that its comments and reviews always have room in the same answer.
const MAX_DESCRIPTION_BYTES: usize = MAX_TEXT_BYTES / 2;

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
/// and `max_bytes`.
fn window(text: &str, start: u64, max_lines: u64, max_bytes: usize) -> Window<'_> {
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
        if offset - first > max_bytes {
            if count > 0 {
                return cut(from, begin, count, true);
            }
            return Window {
                text: prefix(line, max_bytes),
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
    let kept = window(content, 1, u64::from(MAX_LINES), MAX_TEXT_BYTES);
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
/// with a narrower path. `again` ends the advice to call again with how to get
/// the rest of this same patch. `false` when `start` is past the end of the patch.
pub fn diff(body: &mut Value, start: u64, max_lines: u32, again: &str) -> bool {
    let patch = body["patch"].as_str().unwrap_or_default();
    let kept = window(patch, start, u64::from(max_lines), MAX_TEXT_BYTES);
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
            "the patch goes on; call again with a narrower path, or with start={next}{again}"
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

/// Cuts the `body` of an issue answer to at most `max_lines` from its line
/// `start`. `false` when `start` is past its end.
pub fn issue(answer: &mut Value, start: u64, max_lines: u32) -> bool {
    let body = answer.get_mut("body").map(Value::take);
    fields(answer);
    let mut notes = Vec::new();
    if !text(answer, "body", body, (start, max_lines, MAX_TEXT_BYTES), &mut notes) {
        return false;
    }
    mark(answer, &notes);
    true
}

/// The part of a merge request a call asks for. The starts are 1-based.
pub struct MergeRequestPart {
    /// Of the description's lines.
    pub start: u64,
    pub lines: u32,
    pub comments_start: u64,
    pub reviews_start: u64,
    /// Of comments, and as many reviews.
    pub limit: u32,
}

/// Cuts a merge request answer to `part`. `answer` holds every comment and
/// review, so they are paged here, by position: `comments_total` and
/// `reviews_total` count them, and `comments_next_start` and
/// `reviews_next_start` are where to go on. `false` when `part.start` is past
/// the end of the description.
pub fn merge_request(answer: &mut Value, part: &MergeRequestPart) -> bool {
    let description = answer.get_mut("description").map(Value::take);
    let mut comments = take_list(answer, "/comments");
    let mut reviews = take_list(answer, "/reviews/items");
    fields(answer);
    let mut notes = Vec::new();
    let window = (part.start, part.lines, MAX_DESCRIPTION_BYTES);
    if !text(answer, "description", description, window, &mut notes) {
        return false;
    }
    let used = answer["description"].as_str().map_or(0, str::len);
    for (name, items, start) in [
        ("comments", &mut comments, part.comments_start),
        ("reviews", &mut reviews, part.reviews_start),
    ] {
        let total = items.len();
        let skip = usize::try_from(start - 1).unwrap_or(usize::MAX).min(total);
        items.drain(..skip);
        items.truncate(usize::try_from(part.limit).unwrap_or(usize::MAX));
        answer[format!("{name}_total")] = json!(total);
        let last = skip + items.len();
        if last < total {
            let next = last + 1;
            answer[format!("{name}_next_start")] = json!(next);
            notes.push(format!("the {name} go on; call again with {name}_start={next}"));
        }
    }
    if thread([&mut comments, &mut reviews], MAX_TEXT_BYTES - used) {
        notes.push("long comments or reviews were cut; a smaller limit shows more of each".to_string());
    }
    answer["comments"] = json!(comments);
    answer["reviews"]["items"] = json!(reviews);
    mark(answer, &notes);
    true
}

/// Cuts a page of an issue's comments to [`MAX_TEXT_BYTES`] of text. One
/// comment alone always fits: the server takes none longer.
pub fn comments(page: &mut Value) {
    let Some(items) = page.get_mut("items").and_then(Value::as_array_mut) else {
        return;
    };
    let mut notes = Vec::new();
    if thread([items], MAX_TEXT_BYTES) {
        notes.push("long comments were cut; the same call with a smaller limit shows more of each".to_string());
    }
    mark(page, &notes);
}

/// Cuts a page of questions to [`MAX_TEXT_BYTES`] of text, questions and
/// answers alike.
pub fn questions(page: &mut Value) {
    let Some(items) = page.get_mut("items").and_then(Value::as_array_mut) else {
        return;
    };
    // Each answer joins the questions as a text of its own, for `thread` to
    // share the room among them all.
    let mut answers: Vec<Value> = items.iter_mut().map(|item| item["answer"].take()).collect();
    let mut notes = Vec::new();
    if thread([items, &mut answers], MAX_TEXT_BYTES) {
        notes.push("long texts were cut; the same call with a smaller limit shows more of each".to_string());
    }
    for (item, answer) in items.iter_mut().zip(answers) {
        item["answer"] = answer;
    }
    mark(page, &notes);
}

/// The array at `pointer`, left `null` in `answer`; empty if there is none.
fn take_list(answer: &mut Value, pointer: &str) -> Vec<Value> {
    match answer.pointer_mut(pointer).map(Value::take) {
        Some(Value::Array(items)) => items,
        _ => Vec::new(),
    }
}

/// Puts back in `answer[key]` the part of `full` that `(start, max_lines,
/// max_bytes)` asks for, with `next_start` when it goes on. `false` when
/// `start` is past its end.
fn text(
    answer: &mut Value,
    key: &str,
    full: Option<Value>,
    (start, max_lines, max_bytes): (u64, u32, usize),
    notes: &mut Vec<String>,
) -> bool {
    let full = full.as_ref().and_then(Value::as_str).unwrap_or_default();
    let kept = window(full, start, u64::from(max_lines), max_bytes);
    if kept.count == 0 && start > 1 {
        return false;
    }
    let next = start + kept.count;
    if kept.split {
        notes.push(format!("line {} of the {key} is too long and was cut", next - 1));
    }
    if kept.more {
        answer["next_start"] = json!(next);
        notes.push(format!("the {key} goes on; call again with start={next}"));
    }
    answer[key] = json!(kept.text);
    true
}

fn mark(answer: &mut Value, notes: &[String]) {
    answer["truncated"] = json!(!notes.is_empty());
    if !notes.is_empty() {
        answer["note"] = json!(notes.join("; "));
    }
}

/// Cuts the `body` of each comment or review in `lists` so that all fit in `budget`
/// bytes: the short ones stay whole and the long ones share the rest. Tells
/// whether it cut any.
fn thread<const N: usize>(lists: [&mut [Value]; N], budget: usize) -> bool {
    let mut bodies = Vec::new();
    for (key, value) in lists.into_iter().flatten().filter_map(Value::as_object_mut).flatten() {
        if key != "body" {
            fields(value);
        } else if let Value::String(body) = value {
            bodies.push(body);
        }
    }
    bodies.sort_unstable_by_key(|body| body.len());
    let mut left = budget;
    let mut cut = false;
    for (waiting, body) in (1..=bodies.len()).rev().zip(bodies) {
        let share = left / waiting;
        left -= body.len().min(share);
        cut |= shorten(body, share);
    }
    cut
}

/// Cuts `text` to `max` bytes and ends it in `[truncated]`, if it is longer.
fn shorten(text: &mut String, max: usize) -> bool {
    let long = text.len() > max;
    if long {
        *text = format!("{}... [truncated]", prefix(text, max));
    }
    long
}

/// Cuts every string over [`MAX_FIELD_BYTES`] in `value`, ending it in
/// `[truncated]`, and every list of over [`MAX_FILES`] strings, whose last
/// one is then `[truncated]`.
pub fn fields(value: &mut Value) {
    match value {
        Value::String(text) => {
            shorten(text, MAX_FIELD_BYTES);
        }
        Value::Array(items) => {
            if items.len() > MAX_FILES && items.iter().all(Value::is_string) {
                items.truncate(MAX_FILES);
                items.push(json!("[truncated]"));
            }
            items.iter_mut().for_each(fields);
        }
        Value::Object(entries) => entries.values_mut().for_each(fields),
        Value::Null | Value::Bool(_) | Value::Number(_) => {}
    }
}
