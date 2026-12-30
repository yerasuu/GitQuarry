//! Validation of inputs coming from the network: repo path, rev, sha, path
//! inside the tree, log search query.
//!
//! Everything here is consumed by both the git:// server and the web UI:
//! both receive strings from a remote client and use them as (a) a
//! filesystem path under `mirrors_root`, (b) an S3 key prefix, and (c)
//! arguments to `git`. Without validation that's path traversal and argument
//! injection (`?ref=--output=...` would make `git show` write arbitrary
//! files), so it's validated once, at the edge, before touching disk or
//! spawning git.
//!
//! Per-repo mirror locking ([`crate::app::Locks`]) isn't here: it's
//! concurrency control, not input validation, even though it also takes a
//! repo name — see that module instead.

use anyhow::{Result, bail};
use std::borrow::Cow;

/// Defensive cap for names that end up on the filesystem or in an S3 url.
const MAX_PATH_LEN: usize = 512;
const MAX_REV_LEN: usize = 255;
/// A mirror stores a ref as a file and locks it as `<name>.lock`, which has
/// to fit in the 255 bytes a file name can have.
const MAX_REF_COMPONENT_LEN: usize = 255 - ".lock".len();

/// Turns the path requested by the client (`/projectA`, `team/projectB.git`,
/// `%2e%2e/etc`, ...) into a clean S3 prefix: no leading `/`, no `.`/`..`
/// segments (anti path-traversal), no `.git` suffix on the last segment
/// (usual convention of git clients), and each segment restricted to
/// `[A-Za-z0-9._~-]` — a repo name doubles as a URL path segment and an
/// `ssh://` clone-URL component, so anything needing escaping there (a
/// space first among them) is rejected up front instead of surfacing later
/// as a broken clone command or an inconsistently-encoded link.
pub fn sanitize_path(pathname: &str) -> Result<String> {
    if pathname.len() > MAX_PATH_LEN {
        bail!("repo path too long (max {MAX_PATH_LEN} bytes)");
    }
    let mut segments: Vec<&str> = Vec::new();
    for seg in pathname.split('/') {
        match seg {
            "" | "." => continue,
            ".." => bail!("invalid repo path (contains '..'): {pathname}"),
            s if s.starts_with('-') => {
                bail!("invalid repo path (segment starts with '-'): {pathname}")
            }
            // Same charset `url_encode` (gitquarry-webui) leaves unescaped: a
            // name outside it would round-trip through a link as %XX-encoded
            // while the raw clone-URL display (`ssh://host:port/<name>`,
            // `repo::summary::render_clone_urls`) shows it verbatim — a space
            // or other reserved char there breaks the copy-pasted command.
            s if !s
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.' | '~')) =>
            {
                bail!("invalid repo path (only letters, digits, '-', '_', '.', '~' allowed): {pathname}")
            }
            s => segments.push(s),
        }
    }
    let Some((last, head)) = segments.split_last() else {
        bail!("empty repo path: {pathname}");
    };
    let last = last.strip_suffix(".git").unwrap_or(last);
    if last.is_empty() {
        bail!("invalid repo path: {pathname}");
    }
    let mut out = head.join("/");
    if !out.is_empty() {
        out.push('/');
    }
    out.push_str(last);
    Ok(out)
}

/// Validates a rev/ref coming from the client before passing it as an
/// argument to `git`. Conservative charset: what git accepts in ref names
/// plus the usual revision suffixes (`^`, `~`, `@{...}`).
pub fn validate_rev(rev: &str) -> Result<()> {
    if rev.is_empty() || rev.len() > MAX_REV_LEN {
        bail!("empty or too-long rev");
    }
    if rev.starts_with('-') {
        bail!("invalid rev (can't start with '-'): {rev}");
    }
    if rev.contains("..") {
        bail!("invalid rev (ranges not supported): {rev}");
    }
    let ok = rev
        .chars()
        .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.' | '/' | '^' | '~' | '@' | '{' | '}'));
    if !ok {
        bail!("invalid rev (disallowed characters): {rev}");
    }
    Ok(())
}

/// Validates a tag name a client sends: [`validate_rev`]'s charset minus
/// the rev operators `^ ~ @{ }`, and the `git check-ref-format` rules that
/// charset still lets through (an empty, dot-led or `.lock` component, a
/// trailing `.` or `/`), and a component too long for a mirror. A name that passes is a valid `refs/tags/<name>`
/// and a valid segment of the `releases/<tag>/` storage prefix.
pub fn validate_tag_name(tag: &str) -> Result<()> {
    validate_ref_name(tag, "tag")
}

/// Refuses a tag that can't get a new release: with a part after the first
/// one called `meta.json`, its records would sit below the key of another
/// release's metadata (`releases/v1/meta.json` for `v1/meta.json`), which
/// MinIO leaves out of listings, hiding the release. Refused on every store,
/// so a bucket can still be copied to one like that.
pub fn validate_release_tag(tag: &str) -> Result<()> {
    if tag.split('/').skip(1).any(|part| part == "meta.json") {
        bail!("tag {tag} can't have a release: no part of it after a '/' can be 'meta.json'");
    }
    Ok(())
}

/// Validates a branch name a client sends, by [`validate_tag_name`]'s
/// rules: a name that passes is a valid `refs/heads/<name>`. `HEAD` is
/// refused too, since git reads it as the symbolic ref.
pub fn validate_branch_name(branch: &str) -> Result<()> {
    if branch == "HEAD" {
        bail!("invalid branch name: {branch}");
    }
    validate_ref_name(branch, "branch")
}

fn validate_ref_name(name: &str, kind: &str) -> Result<()> {
    validate_rev(name)?;
    if name.contains(['^', '~', '@', '{', '}']) {
        bail!("invalid {kind} name (disallowed characters): {name}");
    }
    if name.ends_with(['.', '/'])
        || name.split('/').any(|part| {
            part.is_empty() || part.starts_with('.') || part.ends_with(".lock") || part.len() > MAX_REF_COMPONENT_LEN
        })
    {
        bail!("invalid {kind} name: {name}");
    }
    Ok(())
}

pub fn validate_sha(sha: &str) -> Result<()> {
    if !matches!(sha.len(), 40 | 64) || !sha.chars().all(|c| c.is_ascii_hexdigit()) {
        bail!("invalid sha: {sha}");
    }
    Ok(())
}

/// Validates a Git LFS object id: sha256 hex, always 64 chars — narrower
/// than [`validate_sha`] (which also accepts a 40-char sha1, meaningless for
/// LFS oids) — before it's used as an S3 key segment.
pub fn validate_lfs_oid(oid: &str) -> Result<()> {
    validate_sha(oid)?;
    if oid.len() != 64 {
        bail!("invalid LFS oid (expected sha256): {oid}");
    }
    Ok(())
}

const MAX_ASSET_FILENAME_LEN: usize = 255;

/// Validates an uploaded release asset's client-supplied filename before it
/// becomes an S3 key segment and (at download time) a `Content-Disposition`
/// value. Unlike [`sanitize_path`], `/` is never treated as a separator
/// here — an asset name is always exactly one flat segment — so `/`/`\` are
/// rejected outright rather than split. Control chars (`\r`/`\n` in
/// particular, and `"`) are rejected here, at upload time, so building
/// `Content-Disposition: attachment; filename="<name>"` later can never
/// fail on a bad byte smuggled in earlier.
pub fn validate_asset_filename(name: &str) -> Result<String> {
    let name = name.trim();
    if name.is_empty() || name.len() > MAX_ASSET_FILENAME_LEN {
        bail!("empty or too-long filename (max {MAX_ASSET_FILENAME_LEN} bytes)");
    }
    if matches!(name, "." | "..") {
        bail!("invalid filename: {name}");
    }
    if name.contains(['/', '\\', '"']) || name.contains(|c: char| c.is_control()) {
        bail!("invalid filename (disallowed characters): {name}");
    }
    Ok(name.to_string())
}

const MAX_ISSUE_TITLE_LEN: usize = 256;

/// Validates an issue's title before it's stored — trimmed, non-empty,
/// length-capped, control characters rejected (same reasoning as
/// [`validate_asset_filename`]: a title later renders straight into HTML/
/// page-title text, so a stray `\r`/`\n` shouldn't be smuggled in even
/// though `maud`'s own escaping already handles the XSS side of it).
pub fn validate_issue_title(title: &str) -> Result<String> {
    let title = title.trim();
    if title.is_empty() || title.len() > MAX_ISSUE_TITLE_LEN {
        bail!("empty or too-long task title (max {MAX_ISSUE_TITLE_LEN} bytes)");
    }
    if title.contains(|c: char| c.is_control()) {
        bail!("invalid task title (control characters)");
    }
    Ok(title.to_string())
}

/// A tracker comment id as `gitquarry-tracker`'s `storage::thread::thread_key`
/// mints it: 32 decimal digits of nanoseconds, `-`, 8 lowercase hex digits.
/// The id becomes a path segment of the loopback call to the tracker, which
/// doesn't check it, so anything else is refused before it is sent.
pub fn validate_issue_comment_id(id: &str) -> Result<()> {
    let well_formed = id.split_once('-').is_some_and(|(nanos, suffix)| {
        nanos.len() == 32
            && nanos.bytes().all(|b| b.is_ascii_digit())
            && suffix.len() == 8
            && suffix.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
    });
    if !well_formed {
        bail!("invalid comment id");
    }
    Ok(())
}

const MAX_TEXT_BODY_LEN: usize = 64 * 1024;

/// Validates a Markdown body a client sends (a merge request's description,
/// a comment, a review): at most 64 KiB and no NUL, which nothing renders
/// and some stores truncate at. Emptiness is the caller's rule: an empty
/// description is fine, an empty comment is not.
pub fn validate_text_body(text: &str) -> Result<()> {
    if text.len() > MAX_TEXT_BODY_LEN {
        bail!("text too long (max {MAX_TEXT_BODY_LEN} bytes)");
    }
    if text.contains('\0') {
        bail!("invalid text (NUL character)");
    }
    Ok(())
}

/// `text` with CRLF and lone CR as LF. A browser submits every line break of
/// a textarea as CRLF, which would count twice against the limits and never
/// compare equal to what is stored.
#[must_use]
pub fn normalize_newlines(text: &str) -> Cow<'_, str> {
    if text.contains('\r') {
        Cow::Owned(text.replace("\r\n", "\n").replace('\r', "\n"))
    } else {
        Cow::Borrowed(text)
    }
}

/// `text` without the blank lines before it and the blanks after it, for a
/// comment: empty if there is nothing else. The indentation of its first line
/// stays, because in Markdown it can make a code block. Of the line breaks only
/// LF counts, so a browser's go through [`normalize_newlines`] first.
#[must_use]
pub fn trim_blank_lines(text: &str) -> &str {
    let text = text.trim_end();
    let indented = text.len() - text.trim_start().len();
    let line = text[..indented].rfind('\n').map_or(0, |at| at + 1);
    &text[line..]
}

/// Cuts `text` to the length [`validate_text_body`] accepts, for text nobody
/// typed into a form that could refuse it.
pub fn truncate_text_body(text: &mut String) {
    text.truncate(text.floor_char_boundary(MAX_TEXT_BODY_LEN));
}

const MAX_REPO_DISPLAY_NAME_LEN: usize = 256;

/// Validates a repo's free-text `display_name` before it's stored — unlike
/// [`sanitize_path`], no charset restriction: this is the cosmetic name
/// shown as the repo's page heading, not the URL (`domain::repo::slugify_repo_name`
/// derives that separately). Same shape as [`validate_issue_title`]: trimmed,
/// non-empty, length-capped, control characters rejected (it still renders
/// straight into HTML/page-title text).
pub fn validate_repo_display_name(name: &str) -> Result<String> {
    let name = name.trim();
    if name.is_empty() || name.len() > MAX_REPO_DISPLAY_NAME_LEN {
        bail!("empty or too-long name (max {MAX_REPO_DISPLAY_NAME_LEN} bytes)");
    }
    if name.contains(|c: char| c.is_control()) {
        bail!("invalid name (control characters)");
    }
    Ok(name.to_string())
}

const MAX_REPO_DESCRIPTION_LEN: usize = 1024;

/// Validates a repo's free-text description: trimmed, length-capped, control
/// characters rejected, same reasoning as [`validate_repo_display_name`].
/// `None` for an empty one, which is how a description is cleared.
pub fn validate_repo_description(description: &str) -> Result<Option<String>> {
    let description = description.trim();
    if description.len() > MAX_REPO_DESCRIPTION_LEN {
        bail!("description too long (max {MAX_REPO_DESCRIPTION_LEN} bytes)");
    }
    if description.contains(|c: char| c.is_control()) {
        bail!("invalid description (control characters)");
    }
    Ok((!description.is_empty()).then(|| description.to_string()))
}

/// Validates an issue-label color: `#` followed by exactly 6 hex digits.
/// Unlike `topics`' silent-normalize-or-drop leniency, this hard-rejects a
/// malformed value instead — a broken color isn't cosmetic, it breaks the
/// label pill's `style="background:..."` rendering outright.
pub fn validate_hex_color(color: &str) -> Result<()> {
    let ok = color.len() == 7 && color.starts_with('#') && color[1..].chars().all(|c| c.is_ascii_hexdigit());
    if !ok {
        bail!("invalid color (expected #rrggbb): {color}");
    }
    Ok(())
}

/// A workflow state id (`RepoConfig.workflow_states`): stored on every issue
/// in that state and sent back from a `<select>`, so it is kept to a short
/// lowercase slug. Never `Open`/`Closed`: those are the pre-workflow status
/// names, and lowercase-only keeps the two from ever being confused.
pub const MAX_WORKFLOW_STATE_ID_LEN: usize = 32;

pub fn validate_workflow_state_id(id: &str) -> Result<()> {
    let ok = !id.is_empty()
        && id.len() <= MAX_WORKFLOW_STATE_ID_LEN
        && id.starts_with(|c: char| c.is_ascii_lowercase() || c.is_ascii_digit())
        && id
            .chars()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-');
    if !ok {
        bail!("invalid workflow state id (a-z, 0-9, '-', max {MAX_WORKFLOW_STATE_ID_LEN}): {id}");
    }
    Ok(())
}

/// An issue priority or kind id (`RepoConfig.issue_priorities`/
/// `issue_kinds`): stored on every issue that has it and sent back from a
/// `<select>` and a `?priority=`/`?kind=` filter, so the same short
/// lowercase slug as a workflow state id. Never `none`: the list filter
/// reserves it for "unset".
pub const MAX_ISSUE_CHOICE_ID_LEN: usize = 32;

pub fn validate_issue_choice_id(id: &str) -> Result<()> {
    let ok = !id.is_empty()
        && id != "none"
        && id.len() <= MAX_ISSUE_CHOICE_ID_LEN
        && id.starts_with(|c: char| c.is_ascii_lowercase() || c.is_ascii_digit())
        && id
            .chars()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-');
    if !ok {
        bail!("invalid task priority or kind id (a-z, 0-9, '-', max {MAX_ISSUE_CHOICE_ID_LEN}, not none): {id}");
    }
    Ok(())
}

/// Empty = root.
pub fn validate_tree_path(path: &str) -> Result<()> {
    if path.is_empty() {
        return Ok(());
    }
    if path.len() > MAX_PATH_LEN {
        bail!("path too long (max {MAX_PATH_LEN} bytes)");
    }
    if path.starts_with('-') || path.starts_with('/') {
        bail!("invalid path: {path}");
    }
    if path.split('/').any(|seg| seg == ".." || seg.is_empty()) {
        bail!("invalid path (empty segment or '..'): {path}");
    }
    if path.contains(|c: char| c.is_control()) {
        bail!("invalid path (control characters)");
    }
    Ok(())
}

/// Validates a path a client writes a file at: a non-empty
/// [`validate_tree_path`] with no `.` segment, no backslash, and no segment that
/// a Windows or macOS checkout would read as `.git` (any case, trailing
/// dots or spaces, the `git~1` short name), so a commit can't plant a
/// repository's own metadata in a clone.
pub fn validate_write_path(path: &str) -> Result<()> {
    validate_tree_path(path)?;
    if path.is_empty() {
        bail!("empty path");
    }
    if path.contains('\\') {
        bail!("invalid path (backslash): {path}");
    }
    for segment in path.split('/') {
        let folded = segment.trim_end_matches(['.', ' ']).to_ascii_lowercase();
        if segment == "." || folded == ".git" || folded == "git~1" {
            bail!("invalid path (reserved segment {segment:?}): {path}");
        }
    }
    Ok(())
}

pub(crate) const MAX_EMAIL_LEN: usize = 254; // RFC 5321's own limit on a full address.

/// Validates a self-service secondary email
/// ([`crate::auth::entities::User::secondary_emails`]) before it becomes an
/// S3 index key segment. Deliberately not full RFC 5322 — just shape-safe
/// (one `@`, something on both sides, no control/whitespace chars) and
/// length-capped, same "conservative charset over a real parser" call this
/// module's other validators make. Case isn't normalized here: two entries
/// differing only by case claim two different index slots, same tolerance
/// `validate_mirror_label` has for its own free-text field — a commit
/// author email either matches byte-for-byte or it doesn't match at all
/// regardless.
pub fn validate_secondary_email(email: &str) -> Result<String> {
    let email = email.trim();
    if email.is_empty() || email.len() > MAX_EMAIL_LEN {
        bail!("empty or too-long email (max {MAX_EMAIL_LEN} bytes)");
    }
    if email.contains(|c: char| c.is_control() || c.is_whitespace()) {
        bail!("invalid email (control or whitespace characters)");
    }
    let Some((local, domain)) = email.split_once('@') else {
        bail!("invalid email (missing '@'): {email}");
    };
    if local.is_empty() || domain.is_empty() || domain.contains('@') || !domain.contains('.') {
        bail!("invalid email: {email}");
    }
    Ok(email.to_string())
}

/// Sniffs an uploaded avatar image's real format from its magic bytes —
/// never the client-supplied multipart `Content-Type` header, which is
/// attacker-controlled: trusting it would let something like an SVG (which
/// can embed `<script>`) slip through mislabeled as `image/png` and later
/// get served back with that same trusted-but-wrong header. Only the three
/// formats a browser avatar needs are accepted; returns the canonical MIME
/// type to store (`User::avatar_content_type`) and later serve back
/// verbatim.
pub fn sniff_avatar_content_type(bytes: &[u8]) -> Result<&'static str> {
    if bytes.starts_with(&[0x89, 0x50, 0x4e, 0x47, 0x0d, 0x0a, 0x1a, 0x0a]) {
        return Ok("image/png");
    }
    if bytes.starts_with(&[0xff, 0xd8, 0xff]) {
        return Ok("image/jpeg");
    }
    if bytes.len() >= 12 && &bytes[0..4] == b"RIFF" && &bytes[8..12] == b"WEBP" {
        return Ok("image/webp");
    }
    bail!("unsupported image format (only PNG/JPEG/WebP avatars are accepted)");
}

/// The `Content-Type` a raw file or a release asset is served with, from
/// its extension alone, never from bytes or a client's header. Source and
/// markup, HTML included, come back as `text/plain`.
pub fn guess_content_type(path: &str) -> &'static str {
    let ext = std::path::Path::new(path)
        .extension()
        .and_then(|e| e.to_str())
        .unwrap_or("")
        .to_ascii_lowercase();
    match ext.as_str() {
        "png" => "image/png",
        "jpg" | "jpeg" => "image/jpeg",
        "gif" => "image/gif",
        "svg" => "image/svg+xml",
        "webp" => "image/webp",
        "ico" => "image/x-icon",
        "pdf" => "application/pdf",
        "txt" | "md" | "markdown" | "rs" | "toml" | "yaml" | "yml" | "json" | "js" | "ts" | "css" | "html" | "htm"
        | "sh" | "py" | "go" | "c" | "h" | "cpp" | "hpp" => "text/plain; charset=utf-8",
        _ => "application/octet-stream",
    }
}

/// Short sha for display in the UI, without cutting a char in half.
pub fn short_sha(sha: &str) -> &str {
    // `get`, not a plain byte slice: every caller passes hex today, but a
    // byte index that lands mid-character panics, and a display helper is
    // the last place that should be able to take a request down. Falls back
    // to the whole string when 12 isn't a character boundary.
    sha.get(..sha.len().min(12)).unwrap_or(sha)
}

/// Validates a log search term before it's passed straight into
/// `--grep=<query>`. Fused into a single `--grep=...` token by the caller, so
/// a leading `-` can't smuggle in a separate flag either way — this just
/// keeps the same conservative charset as the rest of this module and turns
/// a bad query into a clean 400 instead of a confusing `git log` error.
pub fn validate_query(q: &str) -> Result<()> {
    if q.is_empty() || q.len() > MAX_REV_LEN {
        bail!("empty or too-long search query");
    }
    if q.starts_with('-') {
        bail!("invalid search query (can't start with '-'): {q}");
    }
    if q.contains(|c: char| c.is_control()) {
        bail!("invalid search query (control characters)");
    }
    Ok(())
}

const MAX_BACKUP_ID_LEN: usize = 64;

/// Validates a snapshot id before it becomes a key segment under
/// `.conf/backups/`. An id reaches this from an operator's command line
/// (`gitquarry backup --id`, `gitquarry restore <id>`), which is enough for
/// it to need checking: an id of `..` or `../repos` wouldn't produce an
/// oddly-named snapshot, it would write into live data's namespace. Same
/// one-flat-segment rule as [`validate_asset_filename`], plus no leading
/// `.` — `s3db`'s own collection listing treats a dot-prefixed first
/// component as its internal bookkeeping and would skip such a snapshot
/// entirely.
pub fn validate_backup_id(id: &str) -> Result<String> {
    let id = id.trim();
    if id.is_empty() || id.len() > MAX_BACKUP_ID_LEN {
        bail!("empty or too-long backup id (max {MAX_BACKUP_ID_LEN} bytes)");
    }
    if id.starts_with('.') {
        bail!("invalid backup id (can't start with '.'): {id}");
    }
    if !id
        .chars()
        .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.'))
    {
        bail!("invalid backup id (allowed: letters, digits, '-', '_', '.'): {id}");
    }
    Ok(id.to_string())
}

/// Validates a repo uid typed by an operator (`gitquarry restore --repo
/// <uid>`) before it becomes the `repos/<uid>/` key prefix every one of that
/// repo's objects is read and written under. Only the shape
/// [`Uid::new`](crate::storage::uid::Uid::new) mints is accepted: 32
/// lowercase hex digits. Anything looser could name a prefix that isn't one
/// repo — `""` is every repo, `a/b` reaches into another one's subtree.
pub fn validate_repo_uid(uid: &str) -> Result<crate::storage::uid::Uid> {
    let uid = uid.trim();
    if !is_minted_uid(uid) {
        bail!("invalid repo uid (expected 32 lowercase hex digits): {uid}");
    }
    Ok(crate::storage::uid::Uid::from(uid.to_string()))
}

/// Validates the user or group uid a `gitquarry-artifacts` request names as a
/// package's owner, before it becomes an index key lookup. Same shape as
/// [`validate_repo_uid`]; unlike it, nothing is trimmed, since the value
/// comes from a program that read it back from core and must match exactly.
pub fn validate_owner_uid(uid: &str) -> Result<()> {
    if !is_minted_uid(uid) {
        bail!("invalid owner uid (expected 32 lowercase hex digits)");
    }
    Ok(())
}

pub(crate) fn is_minted_uid(uid: &str) -> bool {
    uid.len() == 32 && uid.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

const MAX_NAMESPACE_LEN: usize = 255;

/// The decoded `<namespace>` segment of a `/_packages/<namespace>/...` or
/// `/_api/v1/packages/<namespace>/...` URL: a username, or a group name whose nesting `/` arrived as `%2F`. It is
/// looked up as a user and then as a group, both S3 key segments, so empty,
/// `.` and `..` segments, backslashes and control characters are refused.
pub fn validate_package_namespace(namespace: &str) -> Result<()> {
    if namespace.is_empty() || namespace.len() > MAX_NAMESPACE_LEN {
        bail!("empty or too-long namespace (max {MAX_NAMESPACE_LEN} bytes)");
    }
    if namespace.contains(|c: char| c.is_control() || c == '\\') {
        bail!("invalid namespace (control characters or '\\\\')");
    }
    if namespace.split('/').any(|seg| matches!(seg, "" | "." | "..")) {
        bail!("invalid namespace (empty, '.' or '..' segment)");
    }
    Ok(())
}
