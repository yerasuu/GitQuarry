//! Every `/_api/v1` endpoint, as one table ([`table::routes`]) the router
//! registers from, so nothing answers that the table doesn't list.

mod table;

use crate::app::AppContext;
use axum::handler::Handler;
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
}

/// One path template under [`super::PREFIX`] and the methods it takes.
pub(super) struct Route {
    pub(super) path: &'static str,
    pub(super) ops: Vec<Op>,
}

impl Route {
    fn new(path: &'static str, ops: Vec<Op>) -> Route {
        Route { path, ops }
    }

    /// The methods of this route as one axum [`MethodRouter`], without a
    /// fallback.
    pub(super) fn methods(self) -> MethodRouter<Arc<AppContext>> {
        self.ops
            .into_iter()
            .fold(MethodRouter::new(), |methods, op| methods.merge(op.handler))
    }
}

/// One method of a [`Route`] and the handler that answers it.
pub(super) struct Op {
    handler: MethodRouter<Arc<AppContext>>,
}

impl Op {
    fn new<H, T>(method: Method, handler: H) -> Op
    where
        H: Handler<T, Arc<AppContext>>,
        T: 'static,
    {
        Op {
            handler: on(method.filter(), handler),
        }
    }

    fn get<H: Handler<T, Arc<AppContext>>, T: 'static>(handler: H) -> Op {
        Op::new(Method::Get, handler)
    }

    fn post<H: Handler<T, Arc<AppContext>>, T: 'static>(handler: H) -> Op {
        Op::new(Method::Post, handler)
    }

    fn patch<H: Handler<T, Arc<AppContext>>, T: 'static>(handler: H) -> Op {
        Op::new(Method::Patch, handler)
    }

    fn delete<H: Handler<T, Arc<AppContext>>, T: 'static>(handler: H) -> Op {
        Op::new(Method::Delete, handler)
    }
}
