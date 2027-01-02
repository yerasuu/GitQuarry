//! Every `/_api/v1` endpoint, as one table ([`table::routes`]) that the
//! router registers from and that both `GET /_api/v1` ([`discovery::index`])
//! and `GET /_api/v1/openapi.json` ([`openapi::document`]) describe, so the
//! description can't list a route that doesn't answer or miss one that does.
//!
//! An entry holds the handler and what a client needs to call it: the token
//! permission and the one on the repo it asks for, its query parameters, its body and what
//! it answers. Parameters every endpoint of a kind shares are not listed per
//! entry but follow from the entry itself: the path's `{…}` captures, and on
//! every method but `GET` the `dry_run` and `Idempotency-Key` of
//! [`super::write`].

mod discovery;
mod openapi;
mod schemas;
mod table;

use super::write::after_body;
use crate::app::AppContext;
use crate::auth::entities::Permission;
use axum::extract::DefaultBodyLimit;
use axum::handler::Handler;
use axum::middleware::from_fn_with_state;
use axum::routing::{MethodFilter, MethodRouter, on};
use std::sync::Arc;

pub(super) use table::routes;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Method {
    Get,
    Post,
    Patch,
    Delete,
}

impl Method {
    fn filter(self) -> MethodFilter {
        match self {
            Method::Get => MethodFilter::GET,
            Method::Post => MethodFilter::POST,
            Method::Patch => MethodFilter::PATCH,
            Method::Delete => MethodFilter::DELETE,
        }
    }

    fn as_str(self) -> &'static str {
        match self {
            Method::Get => "GET",
            Method::Post => "POST",
            Method::Patch => "PATCH",
            Method::Delete => "DELETE",
        }
    }

    /// Every method but `GET` changes data, and so takes a
    /// [`super::write::WriteRequest`] or [`super::write::StreamedWrite`].
    fn writes(self) -> bool {
        self != Method::Get
    }

    /// The key of the OpenAPI path item that holds it.
    fn key(self) -> &'static str {
        match self {
            Method::Get => "get",
            Method::Post => "post",
            Method::Patch => "patch",
            Method::Delete => "delete",
        }
    }
}

/// One path template under [`super::PREFIX`] and the methods it takes.
pub(super) struct Route {
    pub(super) path: &'static str,
    /// What the index calls it, such as `repo.tree`; the part before the
    /// first `.` is the OpenAPI tag.
    name: &'static str,
    ops: Vec<Op>,
}

impl Route {
    fn new(path: &'static str, name: &'static str, ops: Vec<Op>) -> Route {
        Route { path, name, ops }
    }

    /// The methods of this route as one axum [`MethodRouter`], without a
    /// fallback.
    pub(super) fn methods(self, ctx: &Arc<AppContext>) -> MethodRouter<Arc<AppContext>> {
        self.ops
            .into_iter()
            .fold(MethodRouter::new(), |methods, op| methods.merge(op.layered(ctx)))
    }
}

/// What a request must hold to be let through, beyond a live API token.
#[derive(Debug, Clone, Copy)]
enum Access {
    /// Any API token, whatever its permissions.
    Token,
    /// The permission of this name in `token_permissions::CATALOGUE`, as the name
    /// in every other variant; no repo in the path caps it.
    Held(&'static str),
    /// A token that may name the repos it makes (`adds_created`).
    AddsCreated,
    /// That permission on the token, and the other on the repo in the path: the
    /// lower of the token's ceiling there and its owner's own permission.
    Repo(&'static str, Permission),
    /// [`Self::Repo`] with one on the tracker, answered through
    /// `gitquarry-tracker`, so it may also be `tracker_unavailable`.
    Tracker(&'static str, Permission),
    /// [`Self::Held`] with one on the tracker, for what is in no one repo; it may also
    /// be `tracker_unavailable`.
    AnyTracker(&'static str),
    /// That permission on the token, and maintainer of the package's namespace on
    /// its owner. Answered through `gitquarry-artifacts`, so it may also be
    /// `artifacts_unavailable` or `artifacts_unreachable`.
    Packages(&'static str),
    /// Nothing a token holds is enough: the operation answers `forbidden` with
    /// the web page that does it, where a missing route would leave a client
    /// guessing.
    WebOnly,
}

/// The JSON Schema type of a query parameter, with its constraints.
#[derive(Debug, Clone, Copy)]
enum Kind {
    Text,
    /// A branch, tag or commit sha; no range.
    Rev,
    /// A path from the repo root, `""` for the root.
    TreePath,
    /// A whole number from 1.
    Count,
    /// A whole number of bytes.
    Bytes,
    Flag,
    /// RFC 3339.
    Time,
    OneOf(&'static [&'static str]),
    /// A repo's uid.
    Uid,
    Limit,
    Cursor,
}

#[derive(Debug, Clone, Copy)]
struct Param {
    name: &'static str,
    kind: Kind,
    required: bool,
    about: &'static str,
}

impl Param {
    const fn optional(name: &'static str, kind: Kind, about: &'static str) -> Param {
        Param {
            name,
            kind,
            required: false,
            about,
        }
    }

    const fn required(name: &'static str, kind: Kind, about: &'static str) -> Param {
        Param {
            name,
            kind,
            required: true,
            about,
        }
    }
}

/// A request body.
#[derive(Debug, Clone, Copy)]
enum Body {
    None,
    /// A JSON object of the named component schema; unknown fields are
    /// refused, and an empty body is `{}`.
    Json(&'static str),
    /// Empty or `{}`.
    Empty,
    /// Raw bytes, streamed.
    Binary,
}

#[derive(Debug, Clone, Copy)]
enum Content {
    /// JSON of the named component schema.
    Json(&'static str),
    /// A file's bytes, with its own `Content-Type`.
    Binary,
}

/// What a successful request answers.
#[derive(Debug, Clone, Copy)]
struct Answer {
    content: Content,
    /// `201` with `Location` when applied, `200` for a dry run.
    created: bool,
    /// Carries the `ETag` that `If-Match` takes back.
    etag: bool,
    /// The schema of a dry run's answer, where it isn't `content`'s.
    preview: Option<&'static str>,
    /// The schema of the `301`'s body, where a name may be a former one.
    moved: Option<&'static str>,
}

impl Answer {
    const fn json(schema: &'static str) -> Answer {
        Answer {
            content: Content::Json(schema),
            created: false,
            etag: false,
            preview: None,
            moved: None,
        }
    }

    const BINARY: Answer = Answer {
        content: Content::Binary,
        created: false,
        etag: false,
        preview: None,
        moved: None,
    };

    const fn created(self) -> Answer {
        Answer { created: true, ..self }
    }

    const fn etag(self) -> Answer {
        Answer { etag: true, ..self }
    }

    const fn previewed_as(self, schema: &'static str) -> Answer {
        Answer {
            preview: Some(schema),
            ..self
        }
    }

    const fn moved_as(self, schema: &'static str) -> Answer {
        Answer {
            moved: Some(schema),
            ..self
        }
    }
}

/// One method of a [`Route`]: the handler that answers it and what the
/// OpenAPI document says of it.
struct Op {
    method: Method,
    handler: MethodRouter<Arc<AppContext>>,
    id: &'static str,
    summary: &'static str,
    description: &'static str,
    access: Access,
    query: &'static [Param],
    body: Body,
    answer: Answer,
    /// Takes `If-Match` ([`super::resource::IfMatch`]).
    if_match: bool,
    /// A `POST` that only reads, and so takes no `dry_run` or
    /// `Idempotency-Key`.
    reads: bool,
    /// Its answer may carry a `Warning`.
    warns: bool,
    /// A body cap in bytes other than axum's default one.
    body_limit: Option<usize>,
}

impl Op {
    fn new<H, T>(method: Method, id: &'static str, handler: H, answer: Answer) -> Op
    where
        H: Handler<T, Arc<AppContext>>,
        T: 'static,
    {
        Op {
            method,
            handler: on(method.filter(), handler),
            id,
            summary: "",
            description: "",
            access: Access::Token,
            query: &[],
            body: if method.writes() { Body::Empty } else { Body::None },
            answer,
            if_match: false,
            reads: false,
            warns: false,
            body_limit: None,
        }
    }

    fn get<H: Handler<T, Arc<AppContext>>, T: 'static>(id: &'static str, handler: H, answer: Answer) -> Op {
        Op::new(Method::Get, id, handler, answer)
    }

    fn post<H: Handler<T, Arc<AppContext>>, T: 'static>(id: &'static str, handler: H, answer: Answer) -> Op {
        Op::new(Method::Post, id, handler, answer)
    }

    fn patch<H: Handler<T, Arc<AppContext>>, T: 'static>(id: &'static str, handler: H, answer: Answer) -> Op {
        Op::new(Method::Patch, id, handler, answer)
    }

    fn delete<H: Handler<T, Arc<AppContext>>, T: 'static>(id: &'static str, handler: H, answer: Answer) -> Op {
        Op::new(Method::Delete, id, handler, answer)
    }

    /// A `DELETE` that no token may do ([`Access::WebOnly`]).
    fn refused_delete<H: Handler<T, Arc<AppContext>>, T: 'static>(id: &'static str, handler: H) -> Op {
        Op::new(Method::Delete, id, handler, Answer::json("Error")).needs(Access::WebOnly)
    }

    fn doc(self, summary: &'static str, description: &'static str) -> Op {
        Op {
            summary,
            description,
            ..self
        }
    }

    fn needs(self, access: Access) -> Op {
        Op { access, ..self }
    }

    fn query(self, query: &'static [Param]) -> Op {
        Op { query, ..self }
    }

    fn body(self, body: Body) -> Op {
        Op { body, ..self }
    }

    fn if_match(self) -> Op {
        Op { if_match: true, ..self }
    }

    fn warns(self) -> Op {
        Op { warns: true, ..self }
    }

    fn body_limit(self, bytes: usize) -> Op {
        Op {
            body_limit: Some(bytes),
            ..self
        }
    }

    /// The handler behind what its entry asks for.
    fn layered(self, ctx: &Arc<AppContext>) -> MethodRouter<Arc<AppContext>> {
        let waits = self.writes() && !matches!(self.body, Body::Binary);
        let handler = match waits {
            true => self.handler.layer(from_fn_with_state(Arc::clone(ctx), after_body)),
            false => self.handler,
        };
        // Outside the other, which reads the body under it.
        match self.body_limit {
            Some(bytes) => handler.layer(DefaultBodyLimit::max(bytes)),
            None => handler,
        }
    }

    fn reads(self) -> Op {
        Op {
            reads: true,
            body: Body::Json("BatchRequest"),
            ..self
        }
    }

    /// Takes `dry_run` and `Idempotency-Key`.
    fn writes(&self) -> bool {
        self.method.writes() && !self.reads
    }
}

/// What a `GET` of a path reaches, as [`target`] finds it.
pub(super) enum Target {
    /// No route has the path.
    Missing,
    /// The route takes no `GET`.
    NotRead,
    /// The `GET` answers a file, not JSON.
    Binary,
    /// The `GET` answers JSON and takes these query parameters.
    Json(Vec<&'static str>),
}

/// What a `GET` of `path` (under [`super::PREFIX`], without it and without
/// a query) reaches in `routes`. Matched one raw segment at a time as the
/// router matches it: a template's `{…}` takes any one non-empty segment,
/// and every other segment must be equal byte for byte, so a
/// percent-encoded spelling of a literal segment reaches no route here as
/// it reaches none there.
pub(super) fn target(routes: &[Route], path: &str) -> Target {
    let matches = |template: &str| {
        let mut wanted = template.split('/');
        let mut given = path.split('/');
        loop {
            match (wanted.next(), given.next()) {
                (None, None) => return true,
                (Some(w), Some(g)) if w.starts_with('{') && !g.is_empty() => {}
                (Some(w), Some(g)) if w == g => {}
                _ => return false,
            }
        }
    };
    let Some(route) = routes.iter().find(|route| matches(route.path)) else {
        return Target::Missing;
    };
    match route.ops.iter().find(|op| op.method == Method::Get) {
        None => Target::NotRead,
        Some(op) if matches!(op.answer.content, Content::Binary) => Target::Binary,
        Some(op) => Target::Json(op.query.iter().map(|param| param.name).collect()),
    }
}
