use super::{CURSOR, LIMIT};
use crate::api::routes::Access::Held;
use crate::api::routes::Kind::{OneOf, Text, Uid};
use crate::api::routes::{Answer, Op, Param, Route};
use crate::api::search;

const SEARCH_QUERY: &[Param] = &[
    Param::required(
        "type",
        OneOf(&["repos", "merges", "commits", "code"]),
        "What to find: repos by name, display name, description or topic; merge requests by title, \
         description or number (`12` or `#12`); commits by subject, from each repo's search index (a repo \
         not pushed to since it was built has none); `code`, lines of text in the one repo `repo` names, \
         answered as `GET /_api/v1/repos/{uid}/search`, whose `rev`, `path` and `ignore_case` it then takes.",
    ),
    Param::required(
        "q",
        Text,
        "The text to find, as a fixed string ignoring ASCII case; at most 255 bytes, not starting with `-`, \
         no control characters.",
    ),
    Param::optional(
        "status",
        OneOf(&["open", "closed", "all"]),
        "For `merges`: `closed` finds closed and merged ones; `open` when absent.",
    ),
    Param::optional(
        "namespace",
        Text,
        "Only the repos directly under this username or group path.",
    ),
    Param::optional(
        "repo",
        Uid,
        "Only this repo; required for `code`. One the token can't read is `not_found`.",
    ),
    LIMIT,
    CURSOR,
];

pub(super) fn search_routes() -> Vec<Route> {
    vec![Route::new(
        "/search",
        "search",
        vec![
            Op::get("search", search::search, Answer::json("SearchResults"))
                .doc(
                    "Search across the token's repos",
                    "One page of the hits of `q` in the repos the token names and may read, in repo uid order \
                     and newest first within a repo. A repo the token can't read adds nothing; one where it is \
                     confined to paths adds no merge requests or commits. `merges` needs \
                     `merge_requests:read` instead. One request examines at most 25 \
                     repos: past them the page ends with `budget_exhausted` and a `next_cursor`, so a page can \
                     hold fewer than `limit` items and still have one.",
                )
                .needs(Held("contents:read"))
                .query(SEARCH_QUERY),
        ],
    )]
}
