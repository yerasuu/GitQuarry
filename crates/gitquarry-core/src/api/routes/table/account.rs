use super::{CURSOR, LIMIT, PAGE_QUERY};
use crate::api::account;
use crate::api::routes::Access::{Held, Scope};
use crate::api::routes::Kind::Text;
use crate::api::routes::{Answer, Body, Op, Param, Route};
use crate::auth::entities::ApiScope::{AccountRead, AccountWrite, AdminWrite};

const USERS_QUERY: &[Param] = &[
    Param::optional(
        "username",
        Text,
        "Only the user of this username: how a client finds a user's uid. Any `account:read` token may ask.",
    ),
    LIMIT,
    CURSOR,
];
const GROUPS_QUERY: &[Param] = &[
    Param::optional(
        "name",
        Text,
        "Only the group of this path, such as `team/sub`: how a client finds a group's uid.",
    ),
    LIMIT,
    CURSOR,
];

pub(super) fn user_routes() -> Vec<Route> {
    vec![
        Route::new(
            "/users",
            "user",
            vec![
                Op::get("list_users", account::list_users, Answer::json("UserPage"))
                    .doc(
                        "List users, or find one by username",
                        "With `username`, a page holding that user or none, for any `account:read` token: a \
                         username is public. Without it, every user in username order, for an instance admin \
                         with `admin:read`.",
                    )
                    .needs(Scope(AccountRead))
                    .query(USERS_QUERY),
                Op::post("create_user", account::create_user, Answer::json("User").created())
                    .doc(
                        "Create a user",
                        "For an instance admin with `admin:write`, as `/_users` adds one. Nobody can \
                         sign in to the account until an admin gives it a password, a key or an email on \
                         `/_users`, or makes it an instance admin there: a token can't, and `email`, \
                         `pubkey` or `is_admin` here is `forbidden`.",
                    )
                    .needs(Scope(AdminWrite))
                    .body(Body::Json("UserCreate")),
            ],
        ),
        Route::new(
            "/users/{user_uid}",
            "user",
            vec![
                Op::get("get_user", account::view_user, Answer::json("User").etag())
                    .doc(
                        "View a user",
                        "`account` (email, roles, preferences; never a secret) is filled for the token \
                         owner's own account and for an instance admin with `admin:read`, `null` otherwise.",
                    )
                    .needs(Scope(AccountRead)),
                Op::patch("update_user", account::update_user, Answer::json("User").etag())
                    .doc(
                        "Edit a user",
                        "The owner's own preferences with `account:write`; `storage_quota_bytes` for an \
                         instance admin with `admin:write`. No token changes who is an instance admin: \
                         `is_admin` is `forbidden`, and an admin changes it on `/_users`.",
                    )
                    .needs(Scope(AccountWrite))
                    .body(Body::Json("UserUpdate"))
                    .if_match(),
                Op::delete("delete_user", account::delete_user, Answer::json("User"))
                    .doc(
                        "Delete a user",
                        "For an instance admin with `admin:write`, never their own account; answers it as it \
                         was. Their repos stay where they are.",
                    )
                    .needs(Scope(AdminWrite))
                    .if_match(),
            ],
        ),
        Route::new(
            "/users/{user_uid}/tokens",
            "user.tokens",
            vec![
                Op::get("list_user_tokens", account::list_user_tokens, Answer::json("TokenPage"))
                    .doc(
                        "List a user's tokens",
                        "The owner's own with `account:read`, anyone's for an instance admin with \
                         `admin:read`. Never a secret or a hash.",
                    )
                    .needs(Scope(AccountRead))
                    .query(PAGE_QUERY),
            ],
        ),
    ]
}

pub(super) fn group_routes() -> Vec<Route> {
    vec![
        Route::new(
            "/groups",
            "group",
            vec![
                Op::get("list_groups", account::list_groups, Answer::json("GroupPage"))
                    .doc(
                        "List the groups the token sees",
                        "The groups the owner belongs to and their subgroups, by path; every group for an \
                         instance admin with `admin:read`.",
                    )
                    .needs(Scope(AccountRead))
                    .query(GROUPS_QUERY),
                Op::post("create_group", account::create_group, Answer::json("Group").created())
                    .doc(
                        "Create a group",
                        "Its creator becomes its first `owner`. A subgroup of a `parent` the owner runs, with \
                         `groups:write`; a top-level group only for an instance admin with `admin:write`.",
                    )
                    .needs(Held("groups:write"))
                    .body(Body::Json("GroupCreate")),
            ],
        ),
        Route::new(
            "/groups/{group_uid}",
            "group",
            vec![
                Op::get("get_group", account::view_group, Answer::json("Group").etag())
                    .doc(
                        "View a group",
                        "The group, its own members and the owner's role in it. A group the token can't see \
                         is `not_found`.",
                    )
                    .needs(Scope(AccountRead)),
                Op::patch("update_group", account::update_group, Answer::json("Group").etag())
                    .doc(
                        "Edit a group",
                        "`description` for an `owner` of the group or an ancestor, with `groups:write`, \
                         or an instance admin with `admin:write`; `storage_quota_bytes` only for an instance admin with `admin:write`.",
                    )
                    .needs(Held("groups:write"))
                    .body(Body::Json("GroupUpdate"))
                    .if_match(),
                Op::delete("delete_group", account::delete_group, Answer::json("Group"))
                    .doc(
                        "Delete a group",
                        "For an instance admin with `admin:write`; answers it as it was. A group with \
                         subgroups is `invalid_state`. Its repos stay where they are.",
                    )
                    .needs(Scope(AdminWrite))
                    .if_match(),
            ],
        ),
        Route::new(
            "/groups/{group_uid}/members",
            "group.members",
            vec![
                Op::post("add_group_member", account::add_member, Answer::json("Group"))
                    .doc(
                        "Add a member, or set a member's role",
                        "For an `owner` of the group or an ancestor, with `groups:write`; `admin:write` \
                         doesn't do it. No token gives a role above `developer` or changes a member who has \
                         one: that is `forbidden`, and an owner or an instance admin does it on `/_groups`.",
                    )
                    .needs(Held("groups:write"))
                    .body(Body::Json("GroupMemberAdd")),
            ],
        ),
        Route::new(
            "/groups/{group_uid}/members/{user_uid}",
            "group.member",
            vec![
                Op::patch("update_group_member", account::update_member, Answer::json("Group"))
                    .doc(
                        "Change a member's role",
                        "As adding one; a user who isn't a member is `not_found`.",
                    )
                    .needs(Held("groups:write"))
                    .body(Body::Json("GroupMemberUpdate"))
                    .if_match(),
                Op::delete("remove_group_member", account::remove_member, Answer::json("Group"))
                    .doc(
                        "Remove a member",
                        "As changing one: a `maintainer` or an `owner` is `forbidden`, and so is a user whose \
                         default permission would then give them more than `developer`. Also a member whose \
                         user is gone.",
                    )
                    .needs(Held("groups:write"))
                    .if_match(),
            ],
        ),
    ]
}

pub(super) fn token_uid_routes() -> Vec<Route> {
    vec![
        Route::new(
            "/tokens",
            "token.list",
            vec![
                Op::get("list_tokens", account::list_tokens, Answer::json("TokenPage"))
                    .doc(
                        "List the owner's tokens",
                        "Git and API tokens alike, in uid order. Never a secret or a hash.",
                    )
                    .needs(Scope(AccountRead))
                    .query(PAGE_QUERY),
            ],
        ),
        Route::new(
            "/tokens/{token_uid}",
            "token.uid",
            vec![
                Op::get("get_token", account::view_token, Answer::json("Token").etag())
                    .doc(
                        "View a token",
                        "One of the owner's tokens; another user's is `not_found` but for an instance admin \
                         with `admin:read`.",
                    )
                    .needs(Scope(AccountRead)),
                Op::patch("update_token", account::edit_token, Answer::json("Token").etag())
                    .doc(
                        "Edit a token, keeping its secret",
                        "One of the owner's own, with `account:write`, and only if this token has every scope, repo, \
                         ceiling and path the other has, so never a git token. It gets more scopes, repos, paths, \
                         time or a higher ceiling only if this token also has all that it ends up with and expires \
                         no sooner, and then no token renews it past this one's expiry; no token gives itself more, and this one takes from itself with no scope. An \
                         instance admin with `admin:write` takes access or time from anyone's that this token \
                         covers. Anything else is `forbidden`, as is an expired token: the owner edits the rest on \
                         `/_account/pat`.",
                    )
                    .needs(Scope(AccountWrite))
                    .body(Body::Json("TokenUpdate"))
                    .if_match(),
                Op::delete("revoke_token_by_uid", account::revoke_token, Answer::json("Token"))
                    .doc(
                        "Revoke a token",
                        "One of the owner's own with `account:write`, anyone's for an instance admin with \
                         `admin:write`; answers it as it was.",
                    )
                    .needs(Scope(AccountWrite))
                    .if_match(),
            ],
        ),
        Route::new(
            "/tokens/{token_uid}/renew",
            "token.uid.renew",
            vec![
                Op::post("renew_token_by_uid", account::renew_token, Answer::json("TokenRenewed"))
                    .doc(
                        "Renew another of the owner's tokens",
                        "As `POST /tokens/self/renew`, with `account:write`, for a token whose scopes, repos, \
                         ceilings and paths are all within this one's; a wider one is `forbidden`. Never past this \
                         one's expiry: more `days` than that is `forbidden`, the default stops there, and from \
                         then on no token renews the other past it either, itself included.",
                    )
                    .needs(Scope(AccountWrite))
                    .body(Body::Json("TokenRenew")),
            ],
        ),
    ]
}
