//! The routes, one file per resource family; [`routes`] is their order in
//! the index and the document.

mod merges;
mod releases;
mod repos;
mod search;
mod tokens;

use super::Kind::{Cursor, Limit, Rev};
use super::{Answer, Op, Param, Route, discovery};
use crate::api::whoami;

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
    routes.extend(repos::code_routes());
    routes.extend(merges::merge_routes());
    routes.extend(releases::release_routes());
    routes.extend(search::search_routes());
    routes.extend(tokens::token_routes());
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
                "Every `/_api/v1` endpoint with its parameters, bodies, answers, scopes and error codes.",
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
    ]
}
