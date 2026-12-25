//! Cursor paging for every list command, the same on all of them.

use crate::cli::PageArgs;
use crate::client::{Client, append_query};
use crate::error::{Error, Result};
use crate::output::Output;
use reqwest::Url;
use serde_json::Value;

/// Where `--all` stops; the answer then keeps the `next_cursor` to resume
/// from, so nothing is lost, only left for another call.
const MAX_ALL_ITEMS: usize = 1000;

/// One page of the listing at `url`, or under `--all` every page up to
/// [`MAX_ALL_ITEMS`] as one: the first page's fields, every page's `items`,
/// the last page's `next_cursor` and `budget_exhausted`, and `truncated`
/// if any page was. `unreadable` is the highest any page gave: pages of one
/// repo repeat the same count, so adding them up would count records twice.
pub async fn list(client: &Client, url: &Url, page: &PageArgs, out: Output) -> Result<Value> {
    let mut body = client.get(page_url(url, page, page.cursor.as_deref())).await?;
    if !page.all {
        return Ok(body);
    }
    loop {
        let Some(cursor) = body.get("next_cursor").and_then(Value::as_str).map(str::to_string) else {
            return Ok(body);
        };
        let count = body.get("items").and_then(Value::as_array).map_or(0, Vec::len);
        if count >= MAX_ALL_ITEMS {
            out.note(&format!("stopped after {count} items; continue with --cursor {cursor}"));
            return Ok(body);
        }
        let next = client.get(page_url(url, page, Some(&cursor))).await?;
        if let (Some(items), Some(more)) = (
            body.get_mut("items").and_then(Value::as_array_mut),
            next.get("items").and_then(Value::as_array),
        ) {
            items.extend(more.iter().cloned());
        }
        if next.get("truncated").and_then(Value::as_bool) == Some(true) {
            body["truncated"] = Value::Bool(true);
        }
        if let Some(exhausted) = next.get("budget_exhausted") {
            body["budget_exhausted"] = exhausted.clone();
        }
        let unreadable = |page: &Value| page.get("unreadable").and_then(Value::as_u64).unwrap_or(0);
        if unreadable(&next) > unreadable(&body) {
            body["unreadable"] = next["unreadable"].clone();
        }
        body["next_cursor"] = next.get("next_cursor").cloned().unwrap_or(Value::Null);
    }
}

/// Puts every comment and review of the merge request at `url` in `mr`, its
/// view, which leaves out the ones that don't fit in one answer.
pub async fn whole_threads(client: &Client, url: &Url, mr: &mut Value) -> Result<()> {
    for (segment, pointer, total_key) in [
        ("comments", "/comments", "comments_total"),
        ("reviews", "/reviews/items", "reviews_total"),
    ] {
        let shown = mr.pointer(pointer).and_then(Value::as_array).map_or(0, Vec::len);
        // Missing from a server that never leaves any out.
        let total = mr[total_key].as_u64().unwrap_or(0);
        if usize::try_from(total).is_ok_and(|total| total <= shown) {
            continue;
        }
        let entries = every_item(client, &below(url, segment)?).await?;
        mr[total_key] = entries.len().into();
        if let Some(list) = mr.pointer_mut(pointer) {
            *list = entries.into();
        }
    }
    Ok(())
}

/// The `items` of every page of the listing at `url`, however many.
async fn every_item(client: &Client, url: &Url) -> Result<Vec<Value>> {
    let mut items = Vec::new();
    let mut cursor = None;
    loop {
        let mut page_url = url.clone();
        append_query(&mut page_url, &[("cursor", cursor.as_deref())]);
        let mut page = client.get(page_url).await?;
        if let Some(more) = page["items"].as_array_mut() {
            items.append(more);
        }
        cursor = page["next_cursor"].as_str().map(str::to_string);
        if cursor.is_none() {
            return Ok(items);
        }
    }
}

/// `url` with one more path segment.
pub fn below(url: &Url, segment: &str) -> Result<Url> {
    let mut below = url.clone();
    below
        .path_segments_mut()
        .map_err(|()| Error::config(format!("{url} can't take a path")))?
        .push(segment);
    Ok(below)
}

fn page_url(url: &Url, page: &PageArgs, cursor: Option<&str>) -> Url {
    let mut url = url.clone();
    let limit = page.limit.map(|n| n.to_string());
    append_query(&mut url, &[("limit", limit.as_deref()), ("cursor", cursor)]);
    url
}
