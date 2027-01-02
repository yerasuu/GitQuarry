//! The routes, one file per resource family; [`routes`] is their order in
//! the index and the document.

mod account;
mod merges;
mod packages;
mod refs;
mod releases;
mod repos;
mod search;
mod tokens;
mod tracker;

use super::Kind::{Cursor, Limit, Rev};
use super::{Answer, Op, Param, Route, discovery};
use crate::api::{batch, whoami};

const LIMIT: Param = Param::optional("limit", Limit, "Items per page.");
const CURSOR: Param = Param::optional(
    "cursor",
    Cursor,
    "The `next_cursor` of the previous page, unchanged; absent or empty for the first page.",
);
const REV: Param = Param::optional(
    "rev",
    Rev,
    "The branch, tag or commit sha to read at; the default branch when absent. The answer's `revision` \
     is the commit it resolved to: send it back as `rev` to read the same thing again.",
);

const PAGE_QUERY: &[Param] = &[LIMIT, CURSOR];

pub(in crate::api) fn routes() -> Vec<Route> {
    let mut routes = discovery_routes();
    routes.extend(repos::repo_routes());
    routes.extend(repos::rules_routes());
    routes.extend(repos::member_routes());
    routes.extend(repos::webhook_routes());
    routes.extend(repos::code_routes());
    routes.extend(refs::ref_routes());
    routes.extend(merges::merge_routes());
    routes.extend(releases::release_routes());
    routes.extend(tracker::tracker_routes());
    routes.extend(tracker::notification_routes());
    routes.extend(tracker::settings_routes());
    routes.extend(packages::package_routes());
    routes.extend(search::search_routes());
    routes.extend(tokens::token_routes());
    routes.extend(account::token_uid_routes());
    routes.extend(account::user_routes());
    routes.extend(account::group_routes());
    routes.extend(tokens::audit_routes());
    routes
}

fn discovery_routes() -> Vec<Route> {
    vec![
        Route::new(
            "",
            "api.index",
            vec![Op::get("get_index", discovery::index, Answer::json("Index")).doc(
                "The API's index",
                "The API's version, the URL of its OpenAPI document and every resource with its URL \
                     template and methods.",
            )],
        ),
        Route::new(
            "/openapi.json",
            "api.openapi",
            vec![Op::get("get_openapi", discovery::openapi, Answer::json("OpenApi")).doc(
                "This OpenAPI document",
                "Every `/_api/v1` endpoint with its parameters, bodies, answers, permissions and error codes.",
            )],
        ),
        Route::new(
            "/whoami",
            "whoami",
            vec![
                Op::get("whoami", whoami::handler, Answer::json("Whoami"))
                    .doc(
                        "The token, its owner and its repos",
                        "The token's owner, the token, and one page of the repos it names with what it may do \
                         on each right now.",
                    )
                    .query(PAGE_QUERY),
            ],
        ),
        Route::new(
            batch::PATH,
            "api.batch",
            vec![
                Op::post("batch", batch::handler, Answer::json("Batch"))
                    .doc(
                        "Several reads in one request",
                        "Up to 20 `GET`s of JSON endpoints, each a `path` under `/_api/v1/` with only the query \
                         parameters its endpoint documents, run in order as this token. Each entry of \
                         `responses`, in the order of `requests`, holds the status, the `ETag` and `RateLimit-*` \
                         headers and the body that `GET` would have answered on its own; one failing read never \
                         fails the others. A path that names no route, a route without `GET`, a file download, \
                         a batch or an undocumented parameter gets its own error entry and is not run. The \
                         batch counts once against the token's rate and each read it runs once more. An entry \
                         that would take the whole answer past `[api] max_response_bytes` is answered \
                         `response_too_large` instead. The body is at most 64 KiB, and an `id` at most 64 bytes, \
                         unique in the batch.",
                    )
                    .reads(),
            ],
        ),
    ]
}
