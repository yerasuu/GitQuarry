//! The OpenAPI 3.1 document of [`super::routes`], built as JSON rather than
//! derived, so describing an endpoint takes no dependency and no attribute
//! on its handler.

use super::{Access, Body, Content, Kind, Op, Param, Route, schemas};
use crate::api::PREFIX;
use crate::api::error::ErrorCode;
use crate::api::idempotency::{KEY_TTL, MAX_KEY_LEN};
use serde::Serialize;
use serde_json::{Map, Value, json};
use std::collections::BTreeSet;

const DESCRIPTION: &str = "\
GitQuarry's JSON API: repos, their code, merge requests and releases, issues, packages, users, groups and tokens, for agents \
and scripts.

Every request carries `Authorization: Bearer <token>`, an API access token minted on `/_account/pat` or, on the \
server, with `gitquarry token create`. \
A token holds permissions, each on one resource at one level (`contents:read`, `merge_requests:write`, `merge:write`, \
`issues:write`, `repo:create`, ...), and names the repos it reaches, or whole namespaces of them, each \
with a ceiling. On a repo a request acts with the lower of that ceiling and the token owner's own \
permission, and each operation says the permission it needs of the token and of its owner. A repo the token can't read \
answers `not_found`, never `forbidden`, so a token can't probe which repos exist. Nor can it probe confidential \
issues: one it isn't shown answers as a number never filed. Being shown them takes `confidential_issues` besides \
`issues`, at the level of the operation, and a developer's permission and ceiling for those the owner takes no part in. `GET /_api/v1/whoami` \
says what the token holds, and lists its repos and what it may do on each.

`profile` and `tokens` are about the owner's own account and tokens, `groups:read` about the groups they are in, and \
`groups:write` changes one or its members. `admin_users`, \
`admin_groups` and `admin_tokens`, each with `:read` and `:write`, reach every user, group or token, each one \
nothing of the other two, and `admin_audit:read` reads the instance's audit log, only while the owner is an instance \
admin: no token of anybody else is given one. A user, group or token the token can't see answers `not_found`.

Up to 0.8.0 a token had `scopes` instead (`repo:read`, `repo:write`, ...). Those tokens keep working and answer the \
permissions their scopes stand for; `PATCH /_api/v1/tokens/{token_uid}` still takes the old names, with a `Warning` header, and asks for `packages_in` with those that give packages the token doesn't have.

No token gives power: not who is an instance admin, nor a role above `developer` in a group, nor members of a \
group its owner doesn't own. Nor does one open a repo: it may make it private or archive it, never the other way \
round. And none deletes a user or a group. Those are `forbidden`, with a hint naming the web page that does them once whoever \
asks has confirmed who they are.

A resource answer starts with `uid`, `url`, `created_at`, `updated_at`, `permission` and `can`, then \
its own fields. `can` lists what this token may do on it right now (`read`, `write`, `admin`), from the \
same tiers the endpoints check, so it never promises what an endpoint then refuses. A repo is addressed \
by its `uid`; `GET /_api/v1/repos?full_name=namespace/name` finds a name's uid.

Lists answer `{items, next_cursor}`: pass `next_cursor` back as `cursor` until it is `null`. Every method \
but `GET` takes `?dry_run=true` (check everything, write nothing) and `Idempotency-Key` (a retry with the \
same key and request replays the first answer with `Idempotent-Replayed: true`). A `GET` of one resource \
answers an `ETag`; `If-Match` with it makes a write apply only to that version (`precondition_failed` \
otherwise). Every answer to a valid token carries its `RateLimit-*` budget and `X-GitQuarry-Token-Version`, which changes when what the token may do does.

Every failure is `{code, message, hint}` with a `code` from the closed `ErrorCode` list, each always with \
the same HTTP status.";

/// Every endpoint may answer these.
const EVERY: [ErrorCode; 8] = [
    ErrorCode::Unauthenticated,
    ErrorCode::InvalidToken,
    ErrorCode::Forbidden,
    ErrorCode::NotFound,
    ErrorCode::InvalidParameter,
    ErrorCode::ResponseTooLarge,
    ErrorCode::RateLimited,
    ErrorCode::Internal,
];

/// What every write may answer besides [`EVERY`].
const WRITES: [ErrorCode; 4] = [
    ErrorCode::RequestTooLarge,
    ErrorCode::IdempotencyKeyReused,
    ErrorCode::IdempotencyKeyInUse,
    ErrorCode::EditConflict,
];

const TOKEN_VERSION: &str = "X-GitQuarry-Token-Version";

const RATE_LIMIT_HEADERS: [&str; 4] = [
    "RateLimit-Limit",
    "RateLimit-Remaining",
    "RateLimit-Reset",
    "RateLimit-Policy",
];

/// The document describing `routes`.
pub(super) fn document(routes: &[Route]) -> Value {
    let schemas = schemas::all();
    let mut paths = Map::new();
    let mut tags = BTreeSet::new();
    for route in routes {
        let item = route
            .ops
            .iter()
            .map(|op| (op.method.key().to_string(), operation(route, op, &schemas)))
            .collect();
        paths.insert(format!("{PREFIX}{}", route.path), Value::Object(item));
        tags.insert(tag(route));
    }
    let tags: Vec<Value> = tags.into_iter().map(|name| json!({ "name": name })).collect();
    json!({
        "openapi": "3.1.0",
        "info": {
            "title": "GitQuarry API",
            "version": env!("CARGO_PKG_VERSION"),
            "description": DESCRIPTION,
            "license": { "name": "AGPL-3.0-or-later", "identifier": "AGPL-3.0-or-later" },
        },
        "security": [{ "bearer": [] }],
        "tags": tags,
        "paths": paths,
        "components": components(schemas),
    })
}

fn tag(route: &Route) -> &'static str {
    route.name.split_once('.').map_or(route.name, |(tag, _)| tag)
}

/// The wire name serde gives `value`.
fn wire<T: Serialize>(value: T) -> Value {
    serde_json::to_value(value).unwrap_or(Value::Null)
}

fn operation(route: &Route, op: &Op, schemas: &Map<String, Value>) -> Value {
    let (held, permission) = match op.access {
        Access::Token | Access::AddsCreated | Access::WebOnly => (Value::Null, Value::Null),
        Access::Held(name) | Access::AnyTracker(name) | Access::Packages(name) => (json!(name), Value::Null),
        Access::Repo(name, permission) | Access::Tracker(name, permission) => (json!(name), wire(permission)),
    };
    let needs = match (&held, &permission) {
        (Value::String(held), _) if matches!(op.access, Access::Packages(_)) => format!(
            "Needs the `{held}` permission, and a token owner who is at least a maintainer of the namespace. A \
             namespace the owner can't read answers `not_found`, as a package that doesn't exist does."
        ),
        (Value::String(held), Value::String(permission)) => format!(
            "Needs the `{held}` permission and `{permission}` on the repo: the lower of the token's ceiling there \
             and its owner's permission. A repo the token can't read is `not_found`; one it reads but can't do \
             this on, `forbidden`."
        ),
        (Value::String(held), _) => format!("Needs the `{held}` permission."),
        _ if matches!(op.access, Access::WebOnly) => {
            "No token may do this, whatever it holds: it always answers `forbidden`.".to_string()
        }
        _ if matches!(op.access, Access::AddsCreated) => {
            "Needs a token whose `adds_created` is true, an option of one with `repo:create` or `fork:write`."
                .to_string()
        }
        _ => "Any API token, whatever its permissions.".to_string(),
    };
    let mut parameters: Vec<Value> = route
        .path
        .split('/')
        .filter_map(|segment| segment.strip_prefix('{')?.strip_suffix('}'))
        .map(|capture| path_parameter(route.path, capture))
        .collect();
    parameters.extend(op.query.iter().map(query_parameter));
    if op.writes() {
        parameters.push(parameter_ref("DryRun"));
        parameters.push(parameter_ref("IdempotencyKey"));
    }
    if op.if_match {
        parameters.push(parameter_ref("IfMatch"));
    }
    let security: Vec<&Value> = std::iter::once(&held).filter(|s| s.is_string()).collect();
    let mut operation = Map::new();
    operation.insert("operationId".into(), json!(op.id));
    operation.insert("summary".into(), json!(op.summary));
    operation.insert("description".into(), json!(format!("{}\n\n{needs}", op.description)));
    operation.insert("tags".into(), json!([tag(route)]));
    operation.insert("security".into(), json!([{ "bearer": security }]));
    operation.insert("x-gitquarry-scope".into(), held);
    operation.insert("x-gitquarry-permission".into(), permission);
    operation.insert("parameters".into(), Value::Array(parameters));
    if let Some(body) = request_body(op.body, schemas) {
        operation.insert("requestBody".into(), body);
    }
    operation.insert("responses".into(), responses(op));
    Value::Object(operation)
}

fn parameter_ref(name: &str) -> Value {
    json!({ "$ref": format!("#/components/parameters/{name}") })
}

/// The parameter `capture` of the route at `path` stands for. `{number}`
/// is a merge request's or an issue's, by the collection it sits under.
fn path_parameter(path: &str, capture: &str) -> Value {
    match capture {
        "uid" => parameter_ref("RepoUid"),
        "number" if path.contains("/issues/") => parameter_ref("IssueNumber"),
        "number" if path.contains("/milestones/") => parameter_ref("MilestoneNumber"),
        "number" => parameter_ref("MergeRequestNumber"),
        "comment_id" => parameter_ref("IssueCommentId"),
        "question_id" => parameter_ref("IssueQuestionId"),
        "time_id" => parameter_ref("IssueTimeId"),
        "column" => parameter_ref("BoardColumn"),
        "card_id" => parameter_ref("BoardCardId"),
        "tag" if path.contains("/tags/") => parameter_ref("TagName"),
        "tag" => parameter_ref("ReleaseTag"),
        "branch" => parameter_ref("BranchName"),
        "name" => parameter_ref("AssetName"),
        "user_uid" => parameter_ref("UserUid"),
        "group_uid" => parameter_ref("GroupUid"),
        "token_uid" => parameter_ref("TokenUid"),
        "namespace" => parameter_ref("PackageNamespace"),
        "format" => parameter_ref("PackageFormat"),
        "package" => parameter_ref("PackageName"),
        "version" => parameter_ref("PackageVersion"),
        other => json!({ "name": other, "in": "path", "required": true, "schema": { "type": "string" } }),
    }
}

fn query_parameter(param: &Param) -> Value {
    let schema = match param.kind {
        Kind::Text => json!({ "type": "string" }),
        Kind::Rev => json!({ "type": "string", "minLength": 1, "maxLength": 255 }),
        Kind::TreePath => json!({ "type": "string" }),
        Kind::Count => json!({ "type": "integer", "minimum": 1 }),
        Kind::Bytes => json!({ "type": "integer", "minimum": 0 }),
        Kind::Flag => json!({ "type": "boolean", "default": false }),
        Kind::Time => json!({ "type": "string", "format": "date-time" }),
        Kind::OneOf(values) => json!({ "type": "string", "enum": values }),
        Kind::Uid => schemas::reference("Uid"),
        Kind::Limit => schemas::limit(),
        Kind::Cursor => json!({ "type": "string" }),
    };
    json!({
        "name": param.name,
        "in": "query",
        "required": param.required,
        "description": param.about,
        "schema": schema,
    })
}

fn binary() -> Value {
    json!({ "application/octet-stream": { "schema": { "type": "string", "contentMediaType": "application/octet-stream" } } })
}

fn json_content(schema: &str) -> Value {
    json!({ "application/json": { "schema": schemas::reference(schema) } })
}

fn request_body(body: Body, schemas: &Map<String, Value>) -> Option<Value> {
    match body {
        Body::None => None,
        Body::Json(name) => {
            let required = schemas
                .get(name)
                .and_then(|schema| schema.get("required"))
                .and_then(Value::as_array)
                .is_some_and(|required| !required.is_empty());
            Some(json!({ "required": required, "content": json_content(name) }))
        }
        Body::Empty => Some(json!({ "required": false, "content": json_content("Empty") })),
        Body::Binary => Some(json!({
            "required": false,
            "description": "The file, as is. A dry run sends none.",
            "content": binary(),
        })),
    }
}

fn header_ref(name: &str) -> Value {
    json!({ "$ref": format!("#/components/headers/{name}") })
}

fn responses(op: &Op) -> Value {
    let content = match op.answer.content {
        Content::Json(schema) => json_content(schema),
        Content::Binary => binary(),
    };
    let mut headers: Map<String, Value> = RATE_LIMIT_HEADERS
        .iter()
        .map(|name| (name.to_string(), header_ref(name)))
        .collect();
    headers.insert(TOKEN_VERSION.into(), header_ref(TOKEN_VERSION));
    if op.answer.etag {
        headers.insert("ETag".into(), header_ref("ETag"));
    }
    if op.warns {
        headers.insert("Warning".into(), header_ref("Warning"));
    }
    if op.writes() {
        headers.insert("Idempotent-Replayed".into(), header_ref("Idempotent-Replayed"));
    }
    let mut responses = Map::new();
    if op.answer.created {
        let preview = op.answer.preview.map_or_else(|| content.clone(), json_content);
        let mut created = headers.clone();
        created.insert("Location".into(), header_ref("Location"));
        responses.insert(
            "201".into(),
            json!({ "description": "Created; `Location` is its URL.", "headers": created, "content": content }),
        );
        responses.insert(
            "200".into(),
            json!({ "description": "A dry run: what the request would make. Nothing is written.", "headers": headers, "content": preview }),
        );
    } else if !matches!(op.access, Access::WebOnly) {
        responses.insert(
            "200".into(),
            json!({ "description": "OK", "headers": headers, "content": content }),
        );
    }
    if let Some(schema) = op.answer.moved {
        let mut moved = headers;
        moved.insert("Location".into(), header_ref("Location"));
        responses.insert(
            "301".into(),
            json!({ "description": "The repo had that name before a move; `Location` is the same request with the one it has now.", "headers": moved, "content": json_content(schema) }),
        );
    }
    let mut codes: Vec<ErrorCode> = EVERY.to_vec();
    if op.writes() {
        codes.extend(WRITES);
    } else if op.reads {
        codes.push(ErrorCode::RequestTooLarge);
    }
    if op.if_match {
        codes.push(ErrorCode::PreconditionFailed);
    }
    if matches!(op.access, Access::Tracker(..) | Access::AnyTracker(_)) {
        codes.push(ErrorCode::TrackerUnavailable);
    }
    if matches!(op.access, Access::Packages(_)) {
        codes.extend([ErrorCode::ArtifactsUnavailable, ErrorCode::ArtifactsUnreachable]);
    }
    let statuses: BTreeSet<u16> = codes.iter().map(|code| code.status().as_u16()).collect();
    for status in statuses {
        responses.insert(status.to_string(), json!({ "$ref": "#/components/responses/Error" }));
    }
    Value::Object(responses)
}

fn components(schemas: Map<String, Value>) -> Value {
    let codes: Vec<String> = ErrorCode::ALL
        .iter()
        .map(|code| {
            format!(
                "- `{}` ({}): {}",
                code.as_str(),
                code.status().as_u16(),
                code.description()
            )
        })
        .collect();
    let rate_limit_headers: Map<String, Value> = RATE_LIMIT_HEADERS
        .iter()
        .map(|name| (name.to_string(), header_ref(name)))
        .chain([
            (TOKEN_VERSION.to_string(), header_ref(TOKEN_VERSION)),
            ("Retry-After".to_string(), header_ref("Retry-After")),
            ("WWW-Authenticate".to_string(), header_ref("WWW-Authenticate")),
        ])
        .collect();
    json!({
        "securitySchemes": {
            "bearer": {
                "type": "http",
                "scheme": "bearer",
                "bearerFormat": "gqpat_ followed by 40 lowercase hex digits",
                "description": "An API access token from `/_account/pat` or `gitquarry token create`. \
                    A git token, a session cookie or a federation token is refused. Each operation's \
                    security lists the permission the token needs, and `x-gitquarry-permission` the one its owner and its ceiling need on the repo.",
            },
        },
        "parameters": {
            "RepoUid": {
                "name": "uid",
                "in": "path",
                "required": true,
                "description": "The repo's uid. One the token can't see, malformed ones included, answers the same `not_found`.",
                "schema": schemas::reference("Uid"),
            },
            "MergeRequestNumber": {
                "name": "number",
                "in": "path",
                "required": true,
                "description": "The merge request's number, in plain decimal; anything else answers as a missing one.",
                "schema": { "type": "integer", "minimum": 1 },
            },
            "IssueNumber": {
                "name": "number",
                "in": "path",
                "required": true,
                "description": "The issue's number, in plain decimal; anything else answers as a missing one.",
                "schema": { "type": "integer", "minimum": 1 },
            },
            "MilestoneNumber": {
                "name": "number",
                "in": "path",
                "required": true,
                "description": "The milestone's number, in plain decimal; anything else answers as a missing one.",
                "schema": { "type": "integer", "minimum": 1 },
            },
            "BoardColumn": {
                "name": "column",
                "in": "path",
                "required": true,
                "description": "The column's `index` on the board, in plain decimal from 0; anything else answers as a missing one.",
                "schema": { "type": "integer", "minimum": 0 },
            },
            "BoardCardId": {
                "name": "card_id",
                "in": "path",
                "required": true,
                "description": "The card's `id` as the board answers it, in plain decimal; anything else answers as a missing one.",
                "schema": { "type": "integer", "minimum": 0 },
            },
            "IssueCommentId": {
                "name": "comment_id",
                "in": "path",
                "required": true,
                "description": "The comment's `id` as listing the comments answers it; anything else answers as a missing one.",
                "schema": { "type": "string", "pattern": "^[0-9]{32}-[0-9a-f]{8}$" },
            },
            "IssueQuestionId": {
                "name": "question_id",
                "in": "path",
                "required": true,
                "description": "The question's `id` as listing the questions answers it; anything else answers as a missing one.",
                "schema": { "type": "string", "pattern": "^[0-9]{32}-[0-9a-f]{8}$" },
            },
            "IssueTimeId": {
                "name": "time_id",
                "in": "path",
                "required": true,
                "description": "The entry's `id` as listing the time of the issue answers it; anything else, and an entry the token may not read, answers as a missing one.",
                "schema": { "type": "string", "pattern": "^[0-9]{32}-[0-9a-f]{8}$" },
            },
            "ReleaseTag": {
                "name": "tag",
                "in": "path",
                "required": true,
                "description": "The release's tag as one path segment: a `/` in it is sent as `%2F` (`v1/rc1` is `v1%2Frc1`).",
                "schema": { "type": "string", "minLength": 1, "maxLength": 255 },
            },
            "AssetName": {
                "name": "name",
                "in": "path",
                "required": true,
                "description": "The asset's file name as one path segment, percent-encoded.",
                "schema": { "type": "string", "minLength": 1, "maxLength": 255 },
            },
            "PackageNamespace": {
                "name": "namespace",
                "in": "path",
                "required": true,
                "description": "The username or group the package belongs to, as one path segment: `team/api` is `team%2Fapi`.",
                "schema": { "type": "string", "minLength": 1, "maxLength": 255 },
            },
            "PackageFormat": {
                "name": "format",
                "in": "path",
                "required": true,
                "schema": { "type": "string", "enum": ["npm", "raw"] },
            },
            "PackageName": {
                "name": "package",
                "in": "path",
                "required": true,
                "description": "The package's name as one path segment: `@scope/name` is `@scope%2Fname`.",
                "schema": { "type": "string", "minLength": 1, "maxLength": 214 },
            },
            "PackageVersion": {
                "name": "version",
                "in": "path",
                "required": true,
                "schema": { "type": "string", "minLength": 1, "maxLength": 128 },
            },
            "BranchName": {
                "name": "branch",
                "in": "path",
                "required": true,
                "description": "The branch's name, without `refs/heads/`, as one path segment: a `/` in it is sent as `%2F`.",
                "schema": { "type": "string", "minLength": 1, "maxLength": 255 },
            },
            "TagName": {
                "name": "tag",
                "in": "path",
                "required": true,
                "description": "The tag's name, without `refs/tags/`, as one path segment: a `/` in it is sent as `%2F`.",
                "schema": { "type": "string", "minLength": 1, "maxLength": 255 },
            },
            "UserUid": {
                "name": "user_uid",
                "in": "path",
                "required": true,
                "description": "The user's uid; a malformed or unknown one answers `not_found`.",
                "schema": schemas::reference("Uid"),
            },
            "GroupUid": {
                "name": "group_uid",
                "in": "path",
                "required": true,
                "description": "The group's uid. One the token can't see, malformed ones included, answers the same `not_found`.",
                "schema": schemas::reference("Uid"),
            },
            "TokenUid": {
                "name": "token_uid",
                "in": "path",
                "required": true,
                "description": "The token's uid. One the token can't see, malformed ones included, answers the same `not_found`.",
                "schema": schemas::reference("Uid"),
            },
            "DryRun": {
                "name": "dry_run",
                "in": "query",
                "required": false,
                "description": "`true`: check everything the write would, with the same permissions, and answer what it would do; nothing is written and no `Idempotency-Key` is taken. Only `true` or `false`.",
                "schema": { "type": "boolean", "default": false },
            },
            "IdempotencyKey": {
                "name": "Idempotency-Key",
                "in": "header",
                "required": false,
                "description": format!(
                    "Makes a retry safe: a repeat with the same method, path, query and body gets the first answer \
                     back with `Idempotent-Replayed: true` and nothing runs again; the same key with another request \
                     is `idempotency_key_reused`, and while the first still runs `idempotency_key_in_use`. Keys \
                     belong to one token and expire {} hours after their first request; a 5xx answer is not kept.",
                    KEY_TTL.as_secs() / 3600
                ),
                "schema": { "type": "string", "minLength": 1, "maxLength": MAX_KEY_LEN },
            },
            "IfMatch": {
                "name": "If-Match",
                "in": "header",
                "required": false,
                "description": "The `ETag` a `GET` of the resource answered, quotes included, or `*`: the write applies only to that version, else `precondition_failed` with nothing written.",
                "schema": { "type": "string" },
            },
        },
        "headers": {
            "RateLimit-Limit": { "description": "Requests the token may make per window.", "schema": { "type": "integer" } },
            "RateLimit-Remaining": { "description": "Requests left in this window.", "schema": { "type": "integer" } },
            "RateLimit-Reset": { "description": "Seconds until the window ends.", "schema": { "type": "integer" } },
            "RateLimit-Policy": { "description": "`<limit>;w=60`.", "schema": { "type": "string" } },
            (TOKEN_VERSION): {
                "description": "An opaque value that changes when what the token may do does: its permissions, repos, places and paths, or whether its owner is an instance admin. Compare it only for equality. Absent from answers without a valid token, a `401` included.",
                "schema": { "type": "string" },
            },
            "Retry-After": { "description": "On a `429`: seconds to wait.", "schema": { "type": "integer" } },
            "WWW-Authenticate": { "description": "On a `401`: the Bearer challenge.", "schema": { "type": "string" } },
            "ETag": { "description": "The resource's strong entity tag, for `If-Match`.", "schema": { "type": "string" } },
            "Warning": { "description": "`299`: the request used names that go away in a later release. Not on a replayed answer.", "schema": { "type": "string" } },
            "Location": { "description": "The path of the new resource, or of the request to send instead.", "schema": { "type": "string" } },
            "Idempotent-Replayed": {
                "description": "`true` on an answer replayed from the first request with this `Idempotency-Key`.",
                "schema": { "type": "string", "const": "true" },
            },
        },
        "responses": {
            "Error": {
                "description": format!(
                    "A failure. `code` is one of a closed list, each with one status whatever the endpoint:\n\n{}",
                    codes.join("\n")
                ),
                "headers": rate_limit_headers,
                "content": json_content("Error"),
            },
        },
        "schemas": schemas,
    })
}
