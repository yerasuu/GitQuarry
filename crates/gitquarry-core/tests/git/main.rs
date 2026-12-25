//! git over ssh and HTTP, browsing and mirrors.

mod git;
mod git_browse;
mod git_browse_archive;
mod git_browse_blame;
mod git_browse_last_touched;
mod git_browse_log;
mod git_browse_merge_commit;
mod git_browse_refs;
mod git_browse_signature;
mod git_browse_submodules;
mod git_browse_tree;
mod git_cancelled;
mod git_codeowners;
mod git_http;
mod git_http_moved;
mod git_lfs;
mod git_signing;
mod git_ssh;
mod git_ssh_auth;
mod git_ssh_kex;
mod maintenance_repack;
mod mirror;
mod mirror_gc;
mod mirror_recent;
mod mirror_stale_locks;
mod object_format;
