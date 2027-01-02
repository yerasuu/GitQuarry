//! The JSON Schemas of every body `/_api/v1` takes and answers, as the
//! OpenAPI document's `components.schemas`. Each mirrors the `Serialize` or
//! `Deserialize` type its handler uses; `tests/api/api_openapi.rs` holds the
//! answers of live requests to them.

mod account;
mod code;
mod merges;
mod packages;
mod refs;
mod releases;
mod repos;
mod search;
mod tokens;
mod tracker;

use crate::api::cursor::{DEFAULT_LIMIT, MAX_LIMIT};
use crate::api::error::ErrorCode;
use crate::auth::domain::pat::MAX_PLACES_PER_TOKEN;
use crate::auth::entities::{ApiScope, Permission};
use crate::auth::token_permissions::CATALOGUE;
use serde_json::{Map, Value, json};
use std::collections::BTreeMap;

/// A `$ref` to the component schema `name`.
pub(super) fn reference(name: &str) -> Value {
    json!({ "$ref": format!("#/components/schemas/{name}") })
}

fn or_null(schema: Value) -> Value {
    json!({ "anyOf": [schema, { "type": "null" }] })
}

/// An answer's object: every property is always sent, `null` included.
fn object(properties: Value) -> Value {
    let required: Vec<&String> = properties.as_object().map(|p| p.keys().collect()).unwrap_or_default();
    json!({ "type": "object", "required": required, "properties": properties })
}

/// A request body: unknown fields are refused.
fn input(required: &[&str], properties: Value) -> Value {
    json!({
        "type": "object",
        "required": required,
        "properties": properties,
        "additionalProperties": false,
    })
}

/// `fields` after the shared resource envelope.
fn enveloped(fields: Value) -> Value {
    json!({ "allOf": [reference("Resource"), object(fields)] })
}

fn page(item: Value) -> Value {
    object(json!({
        "items": { "type": "array", "items": item },
        "next_cursor": next_cursor(),
    }))
}

fn next_cursor() -> Value {
    json!({ "type": ["string", "null"], "description": "Pass back as `cursor` for the next page; `null` on the last." })
}

/// How many stored records a listing had to leave out.
fn unreadable() -> Value {
    json!({
        "type": "integer",
        "minimum": 0,
        "description": "Stored records left out because they are damaged and can't be read, whatever the filters; the server's log names them. Above 0, the listing is incomplete.",
    })
}

/// [`page`] of a listing that can leave damaged records out.
fn partial_page(item: Value) -> Value {
    object(json!({
        "items": { "type": "array", "items": item },
        "next_cursor": next_cursor(),
        "unreadable": unreadable(),
    }))
}

fn text() -> Value {
    json!({ "type": "string" })
}

fn text_or_null() -> Value {
    json!({ "type": ["string", "null"] })
}

fn time() -> Value {
    json!({ "type": "string", "format": "date-time" })
}

fn time_or_null() -> Value {
    json!({ "type": ["string", "null"], "format": "date-time" })
}

fn flag() -> Value {
    json!({ "type": "boolean" })
}

fn count() -> Value {
    json!({ "type": "integer", "minimum": 0 })
}

fn texts() -> Value {
    json!({ "type": "array", "items": text() })
}

/// A role a token gives, in a group or on a repo.
fn given_role() -> Value {
    json!({ "type": "string", "enum": [Permission::Guest, Permission::Reporter, Permission::Developer] })
}

fn uid() -> Value {
    reference("Uid")
}

fn sha() -> Value {
    reference("Sha")
}

/// Every component schema, by name.
pub(super) fn all() -> Map<String, Value> {
    let mut schemas = Map::new();
    for (name, schema) in shared()
        .into_iter()
        .chain(discovery())
        .chain(repos::repos())
        .chain(repos::rules())
        .chain(repos::members())
        .chain(repos::webhooks())
        .chain(code::code())
        .chain(merges::merges())
        .chain(refs::refs())
        .chain(releases::releases())
        .chain(tracker::tracker())
        .chain(tracker::settings())
        .chain(packages::packages())
        .chain(search::search())
        .chain(tokens::tokens())
        .chain(account::account())
    {
        schemas.insert(name.to_string(), schema);
    }
    schemas
}

/// The uids of a token's places.
fn places() -> Value {
    json!({ "type": "array", "items": uid(), "minItems": 1, "maxItems": MAX_PLACES_PER_TOKEN })
}

/// Every resource a token has a permission on, with the levels there are.
fn token_permissions() -> Value {
    let mut resources: BTreeMap<&str, Vec<Value>> = BTreeMap::new();
    for entry in CATALOGUE {
        if let Some((resource, level)) = entry.name.split_once(':') {
            resources.entry(resource).or_default().push(json!({
                "const": level,
                "x-gitquarry-available": entry.available,
                "x-gitquarry-class": entry.risk,
                "x-gitquarry-role": entry.role,
            }));
        }
    }
    let properties: Map<String, Value> = resources
        .into_iter()
        .map(|(resource, levels)| (resource.to_string(), json!({ "oneOf": levels })))
        .collect();
    json!({
        "type": "object",
        "properties": properties,
        "additionalProperties": false,
        "description": "What a token may do: a level for each resource it has one on. `{\"contents\": \"write\"}` is the permission `contents:write`, the name every operation's `security` uses; `write` includes `read`. `x-gitquarry-role` is the least its owner has to be where it is used. No token can be given a level whose `x-gitquarry-available` is `false`; one that already has it keeps it until it is taken off.",
    })
}

/// What a token may do and where, as `whoami` and `/tokens` answer it.
fn grant() -> Map<String, Value> {
    let fields = json!({
        "permissions": or_null(reference("TokenPermissions")),
        "class": reference("TokenClass"),
        "create_in": reference("CreateIn"),
        "packages_in": reference("Within"),
        "groups": reference("Within"),
        "adds_created": { "type": "boolean", "description": "Whether the token may add to itself, with `POST /tokens/self/repos`, the repos it creates or forks." },
    });
    match fields {
        Value::Object(fields) => fields,
        _ => Map::new(),
    }
}

/// [`object`] with [`grant`]'s fields besides its own.
fn granted(mut own: Value) -> Value {
    if let Some(own) = own.as_object_mut() {
        own.extend(grant());
    }
    own
}

fn shared() -> Vec<(&'static str, Value)> {
    let permissions = [
        Permission::Guest,
        Permission::Reporter,
        Permission::Developer,
        Permission::Maintainer,
        Permission::Owner,
    ];
    let codes: Vec<&str> = ErrorCode::ALL.iter().map(|code| code.as_str()).collect();
    let code_meanings: Vec<Value> = ErrorCode::ALL
        .iter()
        .map(|code| {
            json!({
                "const": code.as_str(),
                "description": code.description(),
                "x-http-status": code.status().as_u16(),
            })
        })
        .collect();
    vec![
        (
            "Uid",
            json!({ "type": "string", "pattern": "^[0-9a-f]{32}$", "description": "32 lowercase hex digits; never changes once minted." }),
        ),
        (
            "Sha",
            json!({ "type": "string", "pattern": "^([0-9a-f]{40}|[0-9a-f]{64})$", "description": "A full commit or object id, SHA-1 or SHA-256." }),
        ),
        (
            "Permission",
            json!({ "type": "string", "enum": permissions, "description": "Tiers in increasing order; each allows what the lower ones do." }),
        ),
        (
            "Operation",
            json!({
                "type": "string",
                "enum": ["read", "write", "admin"],
                "description": "`read` needs reporter, `write` (push, merge requests, releases) developer, `admin` (settings) maintainer.",
            }),
        ),
        (
            "OlderScope",
            json!({ "type": "string", "enum": ApiScope::ALL, "deprecated": true, "description": "The names of releases up to 0.8.0, still taken where `TokenUpdate` has `scopes`; no answer has them." }),
        ),
        ("TokenPermissions", token_permissions()),
        (
            "TokenClass",
            json!({ "type": "string", "enum": ["normal", "sensitive", "administration"], "description": "How much a leak of the token would give away: the highest of its permissions' `x-gitquarry-class`. The most time it may be given follows from it." }),
        ),
        (
            "Within",
            json!({
                "oneOf": [
                    { "type": "null" },
                    { "type": "string", "enum": ["own"] },
                    object(json!({ "listed": places() })),
                ],
                "description": "Where the token holds a permission that isn't about repos, always as far as its owner reaches: nowhere (`null`), everywhere (`own`), or in the groups and namespaces with these uids and the groups inside (`listed`).",
            }),
        ),
        (
            "CreateIn",
            json!({
                "oneOf": [
                    { "type": "null" },
                    { "type": "string", "enum": ["instance", "own"] },
                    object(json!({ "listed": places() })),
                ],
                "description": "Where the token creates repos, always as far as its owner may: nowhere (`null`); in any namespace while they are an instance admin (`instance`); in their own and in every group they own (`own`); or in those of them with these uids, and the groups inside (`listed`).",
            }),
        ),
        (
            "Visibility",
            json!({ "type": "string", "enum": ["public", "limited", "private", "unlisted"] }),
        ),
        (
            "ErrorCode",
            json!({
                "type": "string",
                "enum": codes,
                "oneOf": code_meanings,
                "description": "The closed list of codes; each always comes with the HTTP status its `x-http-status` gives.",
            }),
        ),
        (
            "Error",
            object(json!({
                "code": reference("ErrorCode"),
                "message": { "type": "string", "description": "For a person or an agent to read; may be reworded." },
                "hint": { "type": "string", "description": "What to do next; may be reworded." },
            })),
        ),
        (
            "Resource",
            object(json!({
                "uid": {
                    "type": ["string", "integer", "null"],
                    "description": "The resource's uid; a merge request's number, a release's tag, a branch's or tag's name, a commit's sha. `null` only in a dry run of a create or a commit.",
                },
                "url": { "type": ["string", "null"], "format": "uri", "description": "Its absolute API URL, from the request's `Host`." },
                "created_at": time_or_null(),
                "updated_at": time_or_null(),
                "permission": {
                    "anyOf": [reference("Permission"), { "type": "null" }],
                    "description": "The lower of the token owner's permission on the repo and the token's ceiling there; `null` when the token names no repo it lives in.",
                },
                "can": {
                    "type": "array",
                    "items": reference("Operation"),
                    "description": "What this token may do on it now: each operation whose tier `permission` reaches.",
                },
            })),
        ),
        (
            "Empty",
            json!({ "type": "object", "maxProperties": 0, "description": "Empty, or `{}`." }),
        ),
    ]
}

fn discovery() -> Vec<(&'static str, Value)> {
    vec![
        (
            "Index",
            object(json!({
                "version": text(),
                "openapi": { "type": "string", "description": "The URL of this OpenAPI document." },
                "resources": {
                    "type": "array",
                    "items": object(json!({
                        "name": text(),
                        "url_template": { "type": "string", "description": "RFC 6570 level 1: `{uid}` and the rest are one path segment each." },
                        "methods": texts(),
                        "operations": {
                            "type": "array",
                            "items": object(json!({
                                "method": text(),
                                "operation_id": text(),
                                "summary": text(),
                            })),
                        },
                    })),
                },
            })),
        ),
        (
            "BatchRequest",
            input(
                &["requests"],
                json!({
                    "requests": {
                        "type": "array",
                        "minItems": 1,
                        "maxItems": crate::api::batch::MAX_REQUESTS,
                        "items": input(&["id", "path"], json!({
                            "id": {
                                "type": "string",
                                "minLength": 1,
                                "maxLength": crate::api::batch::MAX_ID_BYTES,
                                "description": "The caller's name for the read, unique in the batch; its entry carries it back.",
                            },
                            "path": {
                                "type": "string",
                                "maxLength": crate::api::batch::MAX_PATH_BYTES,
                                "description": "The `GET` path with its query, from `/_api/v1/`, as it would be sent on its own.",
                            },
                        })),
                    },
                }),
            ),
        ),
        (
            "Batch",
            object(json!({
                "responses": {
                    "type": "array",
                    "description": "One entry per request, in the order of `requests`.",
                    "items": object(json!({
                        "id": text(),
                        "status": { "type": "integer", "description": "The HTTP status the read answered." },
                        "headers": {
                            "type": "object",
                            "additionalProperties": text(),
                            "description": "The read's `etag`, `location`, `retry-after` and `ratelimit-*` headers, the ones it sent, by lowercase name.",
                        },
                        "body": { "description": "The read's JSON answer: its endpoint's schema on a 2xx or 3xx, an `Error` otherwise." },
                    })),
                },
            })),
        ),
        (
            "OpenApi",
            json!({ "type": "object", "description": "An OpenAPI 3.1 document." }),
        ),
        (
            "Whoami",
            object(json!({
                "user": object(json!({ "uid": uid(), "username": text(), "is_admin": flag() })),
                "token": object(granted(json!({
                    "uid": uid(),
                    "label": text(),
                    "created_at": time(),
                    "expires_at": time_or_null(),
                    "last_used_at": time_or_null(),
                    "namespaces": {
                        "type": "array",
                        "items": object(json!({
                            "uid": uid(),
                            "kind": { "type": "string", "enum": ["group", "user"] },
                            "namespace": { "type": ["string", "null"], "description": "`null` when it gives the token nothing: the group is gone, or the token's owner is no longer a member." },
                            "ceiling": reference("Permission"),
                        })),
                        "description": "Each group or personal namespace whose repos the token reaches, those to come and those of its subgroups included.",
                    },
                }))),
                "repos": page(object(json!({
                    "repo_uid": uid(),
                    "repo": { "type": ["string", "null"], "description": "`null` while the repo is soft-deleted, once it is gone, and when the token's owner can't read it." },
                    "ceiling": reference("Permission"),
                    "permission": or_null(reference("Permission")),
                    "tracker_permission": or_null(reference("Permission")),
                    "paths": { "type": ["array", "null"], "items": text(), "description": "`null` when the whole repo is open to the token." },
                }))),
            })),
        ),
    ]
}

/// The schema of `?limit=`: the instance's `[api] max_page_size` may lower
/// the maximum, never raise it.
pub(super) fn limit() -> Value {
    json!({ "type": "integer", "minimum": 1, "maximum": MAX_LIMIT, "default": DEFAULT_LIMIT })
}
