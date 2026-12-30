//! `gq` run as a subprocess against a real in-process GitQuarry API: each
//! test starts its own server over a fresh bucket and drives the shipped
//! binary through its command line only. The server
//! needs a Unix; tests/standalone.rs is what also runs on Windows.

#![cfg(unix)]

mod auth;
mod board;
mod code;
mod dry_run;
mod errors;
mod group;
mod issue;
mod mcp;
mod milestone;
mod mr;
mod proxy;
mod refs;
mod release;
mod repo;
mod rules;
mod search;
mod server;
mod token;
mod tracker_settings;
mod user;
mod web_login;
