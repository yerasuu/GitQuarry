//! Setup, startup and the running server.

mod bucket_writes;
mod child_env;
mod config_check;
mod graceful_shutdown;
mod healthcheck;
mod instance_lock;
mod loopback_calls;
mod pre_receive_hook;
mod serve_setup;
mod serve_startup;
mod setup;
mod uninitialized_bucket;
