use crate::api::refs;
use crate::api::routes::Access::Repo;
use crate::api::routes::{Answer, Body, Op, Route};
use crate::auth::entities::Permission::Developer;

const CREATE_BRANCH: &str = "At `target`, a branch, tag or commit the repo has. It lands as a git push does: a \
protected name takes one of those who may push to it and a token whose ceiling is owner, the owner's quota \
applies, and it sends a `push` webhook event. `already_exists` when there is one, never moved. A token confined to \
paths in the repo can't, since a branch spans the tree.";

const CREATE_TAG: &str = "A lightweight tag at `target`, a branch, tag or commit the repo has. It lands as a git \
push does: a protected name takes one of those who may push it and a token whose ceiling is owner, the owner's \
quota applies, and it sends a `push` webhook event. `already_exists` when there is one, never moved. A token \
confined to paths in the repo can't, since a tag spans the tree.";

const DELETE_BRANCH: &str = "Only the name goes, and with it the way to the commits nothing else reaches; the \
answer has the `sha` to create it again at. Never the default branch nor a protected one, whoever asks: those are \
`forbidden`. With `sha`, only while the branch is still there; one that moves meanwhile is `stale_head` either \
way. It sends a `push` webhook event. A token confined to paths in the repo can't.";

const DELETE_TAG: &str = "Answers the tag as it was. Never a protected tag nor one with a release, whoever asks: \
those are `forbidden`, and the release is deleted first. With `sha`, only while the tag is still there; one that \
moves meanwhile is `stale_head` either way. It sends a `push` webhook event. A token confined to paths in the \
repo can't.";

pub(super) fn ref_routes() -> Vec<Route> {
    let write = Repo("refs:write", Developer);
    vec![
        Route::new(
            "/repos/{uid}/branches",
            "repo.branches",
            vec![
                Op::post("create_branch", refs::create_branch, Answer::json("Ref").created())
                    .doc("Create a branch", CREATE_BRANCH)
                    .needs(write)
                    .body(Body::Json("RefCreate")),
            ],
        ),
        Route::new(
            "/repos/{uid}/branches/{branch}",
            "repo.branches",
            vec![
                Op::delete("delete_branch", refs::delete_branch, Answer::json("Ref"))
                    .doc("Delete a branch", DELETE_BRANCH)
                    .needs(write)
                    .body(Body::Json("RefDelete")),
            ],
        ),
        Route::new(
            "/repos/{uid}/tags",
            "repo.tags",
            vec![
                Op::post("create_tag", refs::create_tag, Answer::json("Ref").created())
                    .doc("Create a tag", CREATE_TAG)
                    .needs(write)
                    .body(Body::Json("RefCreate")),
            ],
        ),
        Route::new(
            "/repos/{uid}/tags/{tag}",
            "repo.tags",
            vec![
                Op::delete("delete_tag", refs::delete_tag, Answer::json("Ref"))
                    .doc("Delete a tag", DELETE_TAG)
                    .needs(write)
                    .body(Body::Json("RefDelete")),
            ],
        ),
    ]
}
