use super::{Op, Route};
use crate::api::{audit, code, merges, releases, repos, token_lifetime, tokens, whoami};

pub(in crate::api) fn routes() -> Vec<Route> {
    vec![
        Route::new("/whoami", vec![Op::get(whoami::handler)]),
        Route::new("/repos", vec![Op::get(repos::list), Op::post(repos::create)]),
        Route::new("/repos/{uid}", vec![Op::get(repos::view), Op::patch(repos::update)]),
        Route::new("/repos/{uid}/forks", vec![Op::post(repos::fork)]),
        Route::new("/repos/{uid}/tree", vec![Op::get(code::tree)]),
        Route::new("/repos/{uid}/blob", vec![Op::get(code::blob)]),
        Route::new("/repos/{uid}/commits", vec![Op::get(code::commits)]),
        Route::new("/repos/{uid}/diff", vec![Op::get(code::diff)]),
        Route::new("/repos/{uid}/search", vec![Op::get(code::search)]),
        Route::new(
            "/repos/{uid}/merges",
            vec![Op::get(merges::list), Op::post(merges::create)],
        ),
        Route::new(
            "/repos/{uid}/merges/{number}",
            vec![Op::get(merges::view), Op::patch(merges::edit)],
        ),
        Route::new("/repos/{uid}/merges/{number}/comments", vec![Op::post(merges::comment)]),
        Route::new("/repos/{uid}/merges/{number}/reviews", vec![Op::post(merges::review)]),
        Route::new("/repos/{uid}/merges/{number}/merge", vec![Op::post(merges::merge)]),
        Route::new("/repos/{uid}/merges/{number}/close", vec![Op::post(merges::close)]),
        Route::new("/repos/{uid}/merges/{number}/reopen", vec![Op::post(merges::reopen)]),
        Route::new("/repos/{uid}/merges/{number}/ready", vec![Op::post(merges::ready)]),
        Route::new("/repos/{uid}/merges/{number}/draft", vec![Op::post(merges::draft)]),
        Route::new(
            "/repos/{uid}/releases",
            vec![Op::get(releases::list), Op::post(releases::create)],
        ),
        Route::new(
            "/repos/{uid}/releases/{tag}",
            vec![
                Op::get(releases::view),
                Op::patch(releases::edit),
                Op::delete(releases::delete),
            ],
        ),
        Route::new("/repos/{uid}/releases/{tag}/assets", vec![Op::post(releases::upload)]),
        Route::new(
            "/repos/{uid}/releases/{tag}/assets/{name}",
            vec![Op::get(releases::download), Op::delete(releases::delete_asset)],
        ),
        Route::new("/tokens/self", vec![Op::delete(token_lifetime::revoke)]),
        Route::new("/tokens/self/repos", vec![Op::post(tokens::add_repos)]),
        Route::new("/tokens/self/audit", vec![Op::get(audit::list)]),
        Route::new("/tokens/self/renew", vec![Op::post(token_lifetime::renew)]),
    ]
}
