use super::{CURSOR, LIMIT};
use crate::api::routes::Access::{AddsCreated, Held};
use crate::api::routes::Kind::{Text, Time};
use crate::api::routes::{Answer, Body, Op, Param, Route};
use crate::api::{audit, instance_audit, token_lifetime, tokens};

const AUDIT_QUERY: &[Param] = &[
    Param::optional("since", Time, "Only the events at or after this time."),
    Param::optional("action", Text, "Only the events of this action, such as `repo.create`."),
    LIMIT,
    CURSOR,
];

pub(super) fn token_routes() -> Vec<Route> {
    vec![
        Route::new(
            "/tokens/self",
            "token",
            vec![
                Op::delete("revoke_token", token_lifetime::revoke, Answer::json("TokenRevoked")).doc(
                    "Revoke this token",
                    "Its next request gets the `invalid_token` an unknown secret gets.",
                ),
            ],
        ),
        Route::new(
            "/tokens/self/repos",
            "token.repos",
            vec![
                Op::post("add_token_repos", tokens::add_repos, Answer::json("TokenRepos"))
                    .doc(
                        "Add repos this token made to its scope",
                        "Repos this token created or forked, by uid, each at `ceiling` capped by the owner's \
                         permission there; 32 per request, 256 per token. A repo already named is left as it \
                         is. All or nothing: one refused repo refuses the request.",
                    )
                    .needs(AddsCreated)
                    .body(Body::Json("TokenReposAdd")),
            ],
        ),
        Route::new(
            "/tokens/self/audit",
            "token.audit",
            vec![
                Op::get("list_token_audit", audit::list, Answer::json("AuditPage"))
                    .doc(
                        "List this token's own writes",
                        "Newest first. Events about a repo the token may no longer read are left out, so a \
                         page can hold fewer than `limit` items and still have a `next_cursor`.",
                    )
                    .query(AUDIT_QUERY),
            ],
        ),
        Route::new(
            "/tokens/self/renew",
            "token.renew",
            vec![
                Op::post("renew_token", token_lifetime::renew, Answer::json("TokenRenewed"))
                    .doc(
                        "Renew this token",
                        "Sets its expiry to `days` from now, within the maximum of what it can do and never \
                         past its creation plus that maximum: `[api] max_admin_token_lifetime_days` with \
                         `admin:*`, `max_sensitive_token_lifetime_days` with `repo:admin`, `repo:create` or `groups:write`, \
                         `max_token_lifetime_days` otherwise. An expired token can't renew itself.",
                    )
                    .body(Body::Json("TokenRenew")),
            ],
        ),
    ]
}

pub(super) fn audit_routes() -> Vec<Route> {
    vec![Route::new(
        "/audit",
        "audit",
        vec![
            Op::get("list_audit", instance_audit::list, Answer::json("InstanceAuditPage"))
                .doc(
                    "List what was done on the instance",
                    "The audit log `/_audit` shows, whole and newest first, for an instance admin. It names private \
                     repos too, but gives no access to them. Never a secret: what looks like one in what somebody \
                     typed is `(hidden)`. With `action`, a page can hold fewer than `limit` items and still have a \
                     `next_cursor`.",
                )
                .needs(Held("admin_audit:read"))
                .query(AUDIT_QUERY),
        ],
    )]
}
