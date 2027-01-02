//! `gq` run as a subprocess against a real in-process GitQuarry API: each
//! test starts its own server over a fresh bucket and drives the shipped
//! binary through its command line only. The server runs on Linux only;
//! tests/standalone is what also runs on macOS and Windows.

#![cfg(target_os = "linux")]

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
mod notifications;
mod proxy;
mod question;
mod refs;
mod release;
mod repo;
mod repo_member;
mod rules;
mod search;
mod server;
mod time;
mod token;
mod tracker_settings;
mod user;
mod web_login;
mod webhook;
