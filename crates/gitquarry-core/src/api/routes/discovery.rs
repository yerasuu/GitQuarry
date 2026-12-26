//! `GET /_api/v1` and `GET /_api/v1/openapi.json`: what a client with a
//! token reads first to find everything else. Both need a token, as
//! `whoami` does, though neither reveals anything secret: the API stays
//! closed to anonymous clients.

use super::{openapi, routes};
use crate::api::PREFIX;
use crate::api::auth::ApiPrincipal;
use crate::api::limits::Streamed;
use crate::client_url;
use axum::Json;
use axum::http::HeaderMap;
use axum::response::{IntoResponse, Response};
use serde::Serialize;

#[derive(Serialize)]
struct Index {
    version: &'static str,
    openapi: String,
    resources: Vec<Entry>,
}

#[derive(Serialize)]
struct Entry {
    name: &'static str,
    url_template: String,
    methods: Vec<&'static str>,
    operations: Vec<Operation>,
}

#[derive(Serialize)]
struct Operation {
    method: &'static str,
    operation_id: &'static str,
    summary: &'static str,
}

/// `GET /_api/v1`: every route of the table, absolute from the request's
/// own `Host` as resource `url`s are, relative without one.
pub(super) async fn index(_principal: ApiPrincipal, headers: HeaderMap) -> Response {
    let base = format!("{}{PREFIX}", client_url::base_url(&headers).unwrap_or_default());
    let resources = routes()
        .into_iter()
        .map(|route| Entry {
            name: route.name,
            url_template: format!("{base}{}", route.path),
            methods: route.ops.iter().map(|op| op.method.as_str()).collect(),
            operations: route
                .ops
                .iter()
                .map(|op| Operation {
                    method: op.method.as_str(),
                    operation_id: op.id,
                    summary: op.summary,
                })
                .collect(),
        })
        .collect();
    Json(Index {
        version: env!("CARGO_PKG_VERSION"),
        openapi: format!("{base}/openapi.json"),
        resources,
    })
    .into_response()
}

/// `GET /_api/v1/openapi.json`. Exempt from `[api] max_response_bytes`: its
/// size is fixed by the build, not by anything a request asks for, and a
/// low cap must not hide the API's own description.
pub(super) async fn openapi(_principal: ApiPrincipal) -> Response {
    let mut response = Json(openapi::document(&routes())).into_response();
    response.extensions_mut().insert(Streamed);
    response
}
