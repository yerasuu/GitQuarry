//! `ExternalMirror` field validation — moved verbatim out of
//! `gitquarry-core::validate` (zero other callers anywhere in the
//! workspace, per `docs/external-mirror-concept.md`'s audit).

use anyhow::{Result, bail};

const MAX_MIRROR_URL_LEN: usize = 512;
const MAX_MIRROR_TOKEN_LEN: usize = 512;
const MAX_MIRROR_LABEL_LEN: usize = 128;

/// Validates an [`crate::access::ExternalMirror`]'s `remote_url` — a plain
/// `https://host/owner/repo[.git]` (never carries a token, unlike the
/// credentialed URL built at sync time from it), only `http`/`https`
/// accepted since the sync path always builds an `https://` push/fetch URL
/// out of it.
pub fn validate_mirror_url(url: &str) -> Result<()> {
    if url.is_empty() || url.len() > MAX_MIRROR_URL_LEN {
        bail!("empty or too-long mirror URL (max {MAX_MIRROR_URL_LEN})");
    }
    let Some(rest) = url.strip_prefix("https://").or_else(|| url.strip_prefix("http://")) else {
        // Not echoed, nor in the userinfo refusal below: a URL typed wrong may
        // carry the credential pasted into it (`user:token@host/...`).
        bail!("invalid mirror URL (must start with http:// or https://)");
    };
    if url.contains(|c: char| c.is_control() || c.is_whitespace()) {
        bail!("invalid mirror URL (control or whitespace characters)");
    }
    // The forge clients' HTTP stack parses URLs per WHATWG, which reads `\`
    // as `/` and so ends the authority there; git and the host check below
    // don't. `http://169.254.169.254\.example.com/` would then pass a
    // `*.example.com` allowlist entry and reach the metadata endpoint.
    if url.contains('\\') {
        bail!("invalid mirror URL (backslash)");
    }
    let authority = rest.split(['/', '?', '#']).next().unwrap_or("");
    if authority.is_empty() {
        // `https:///path` — a URL with no host at all. Nothing can be
        // reached through it, and it would slip past the host allowlist
        // (`check_host_allowed`) by having no host to match.
        bail!("invalid mirror URL (no host): {url}");
    }
    // No userinfo. The sync path hands `git` the credential through its
    // environment (`git_remote::TOKEN_ENV`) and this URL verbatim, so a
    // `user:pass@` stored here would be a second, attacker-chosen
    // credential travelling to a host of the stored value's choosing.
    if authority.contains('@') {
        bail!("invalid mirror URL (credentials in the URL are not accepted)");
    }
    if mirror_host(url).is_none() {
        bail!("invalid mirror URL (the host must be a plain ASCII name or IP address): {url}");
    }
    if is_link_local(authority) {
        // Never a real forge, always the cloud instance-metadata endpoint.
        // Everything else (loopback, RFC1918) stays allowed on purpose:
        // mirroring to a forge on an internal network is a legitimate
        // deployment, so this rejects only the address with no legitimate
        // reading.
        bail!("invalid mirror URL (link-local address): {url}");
    }
    Ok(())
}

/// `true` if `authority` (`host[:port]`, possibly `[v6]:port`) names a
/// link-local address — IPv4 `169.254.0.0/16` or IPv6 `fe80::/10`.
/// Textual, not a DNS lookup: a hostname that *resolves* to one isn't
/// caught here, and can't be without re-resolving at connect time anyway.
fn is_link_local(authority: &str) -> bool {
    let host = match authority.strip_prefix('[') {
        Some(v6) => v6.split(']').next().unwrap_or(""),
        None => authority.rsplit_once(':').map_or(authority, |(h, _)| h),
    };
    if let Ok(v4) = host.parse::<std::net::Ipv4Addr>() {
        return v4.is_link_local();
    }
    if let Ok(v6) = host.parse::<std::net::Ipv6Addr>() {
        // `fe80::/10`, hand-rolled because `Ipv6Addr::is_unicast_link_local`
        // is still unstable. The mapped-v4 arm catches `::ffff:169.254.x.x`,
        // which resolves to the same metadata endpoint.
        let link_local_v6 = v6.segments()[0] & 0xffc0 == 0xfe80;
        return link_local_v6 || v6.to_ipv4_mapped().is_some_and(|v| v.is_link_local());
    }
    false
}

/// Validates an [`crate::access::ExternalMirror`]'s stored provider token
/// before it's saved — opaque, minted by the external forge, so there's
/// nothing about its shape to check beyond "not empty, not unbounded, no
/// control characters". Also rejects `@`/`:`/`/`: none of
/// GitHub/GitLab/Codeberg's own token formats contain these, and keeping
/// the value shaped like a bare secret means it stays safe to hand to
/// `git`'s credential helper (and to the forge clients' `Authorization`
/// header) without any escaping question ever arising.
pub fn validate_mirror_token(token: &str) -> Result<()> {
    if token.trim().is_empty() || token.len() > MAX_MIRROR_TOKEN_LEN {
        bail!("empty or too-long mirror token (max {MAX_MIRROR_TOKEN_LEN})");
    }
    if token.contains(|c: char| c.is_control()) {
        bail!("invalid mirror token (control characters)");
    }
    if token.contains(['@', ':', '/']) {
        bail!("invalid mirror token (can't contain '@', ':' or '/')");
    }
    Ok(())
}

/// Validates an [`crate::access::ExternalMirror`]'s display label.
pub fn validate_mirror_label(label: &str) -> Result<()> {
    if label.len() > MAX_MIRROR_LABEL_LEN {
        bail!("too-long mirror label (max {MAX_MIRROR_LABEL_LEN})");
    }
    if label.contains(|c: char| c.is_control()) {
        bail!("invalid mirror label (control characters)");
    }
    Ok(())
}

const MAX_MIRROR_TAG_PATTERNS: usize = 64;

/// Validates an [`crate::access::ExternalMirror`]'s `tag_patterns`: each one a
/// short tag name or glob under [`validate_publish_ref_pattern`]'s rules, so a
/// full `refs/...` name, which would never match a short tag name, is refused
/// rather than silently filtering out every tag.
pub fn validate_mirror_tag_patterns(patterns: &std::collections::BTreeSet<String>) -> Result<()> {
    if patterns.len() > MAX_MIRROR_TAG_PATTERNS {
        bail!("too many tag patterns (max {MAX_MIRROR_TAG_PATTERNS})");
    }
    for pattern in patterns {
        validate_publish_ref_pattern(pattern).map_err(|e| anyhow::anyhow!("tag pattern: {e}"))?;
    }
    Ok(())
}

/// The forges this build has a client for, and so mirrors to with nothing
/// configured — re-exported so the settings page can name them without
/// depending on `gitquarry-forge-clients` itself.
pub const BUILTIN_HOSTS: [&str; 3] = gitquarry_forge_clients::PUBLIC_FORGE_HOSTS;

/// The host allowlist actually in force: every forge this build has a
/// client for, plus whatever the instance added
/// (`ServerSettings::mirror_extra_hosts`), each entry as
/// [`check_host_allowed`] reads it.
///
/// A union rather than a replacement, so the providers the code already
/// speaks to are never something an operator has to remember to re-list —
/// the configured list exists to *widen* this to a self-hosted forge, not
/// to narrow the feature's own targets. Turning mirroring off is a matter
/// of not configuring one (and the owner tier that gates doing so), not of
/// emptying this.
pub fn effective_allowed_hosts(settings: &gitquarry_core::storage::entities::ServerSettings) -> Vec<String> {
    let mut hosts: Vec<String> = BUILTIN_HOSTS.iter().map(|host| host.to_string()).collect();
    for extra in &settings.mirror_extra_hosts {
        let extra = extra.trim().to_ascii_lowercase();
        if !extra.is_empty() && !hosts.contains(&extra) {
            hosts.push(extra);
        }
    }
    hosts
}

/// What a person reads as a mirror's name: its label, or `host/path` of
/// its remote when the label is blank, or `id` when the URL can't be read.
/// The URL may be unvalidated, so nothing that could be a credential
/// (userinfo, query, fragment) is ever part of the result.
pub(crate) fn display_name(label: &str, remote_url: &str, id: &str) -> String {
    match label.trim() {
        "" => remote_location(remote_url).unwrap_or_else(|| id.to_string()),
        label => label.to_string(),
    }
}

fn remote_location(url: &str) -> Option<String> {
    let url = url.trim();
    let (host, path) = match url.split_once("://") {
        Some((_, rest)) => {
            let authority = rest.split(['/', '?', '#']).next()?;
            (mirror_host(url)?, &rest[authority.len()..])
        }
        // scp-like, `user@host:path`. Without the `@`, `user:token` would
        // read as a host and its path.
        None => {
            let (head, path) = url.split_once(':')?;
            let (_, host) = head.rsplit_once('@')?;
            let plain = host
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | '_'));
            (
                Some(host.to_ascii_lowercase()).filter(|h| plain && !h.is_empty())?,
                path,
            )
        }
    };
    // An `@` past the authority means an unencoded `/`, `?` or `#` in a
    // password cut the URL short, and what was taken for the host is userinfo.
    if path.contains('@') || path.contains(|c: char| c.is_control() || c == '\\') {
        return None;
    }
    let path = path.split(['?', '#']).next().unwrap_or("").trim_matches('/');
    let path = path.strip_suffix(".git").unwrap_or(path).trim_end_matches('/');
    let host = if host.contains(':') { format!("[{host}]") } else { host };
    Some(match path {
        "" => host,
        path => format!("{host}/{path}"),
    })
}

/// Host part of an already-[`validate_mirror_url`]-checked URL, lowercased
/// and without any port or userinfo — what [`check_host_allowed`] matches
/// against. `None` when the string carries no `scheme://` at all, or when the
/// host holds anything but ASCII letters, digits, `.`, `-` and `_` (or, in
/// brackets, an IPv6 literal).
///
/// That alphabet is what keeps this textual split in agreement with the URL
/// parsers that actually connect (git's curl, and the WHATWG parser behind
/// the forge clients): a `\`, a percent-escape or a non-ASCII character is
/// where they disagree on what the host is, and where an allowlist match on
/// one reading would send the request to another.
///
/// The userinfo is dropped even though a stored URL never has one: the host
/// check runs on unvalidated input too, and its refusal quotes the host, so
/// a `user:token@` left in would come back to the user in that message.
pub fn mirror_host(url: &str) -> Option<String> {
    let rest = url.split_once("://").map(|(_, rest)| rest)?;
    let authority = rest.split(['/', '?', '#']).next().unwrap_or("");
    let authority = authority.rsplit_once('@').map_or(authority, |(_, host)| host);
    let (host, plain) = match authority.strip_prefix('[') {
        // `[v6]:port` — the brackets belong to the authority, not the host.
        Some(v6) => {
            let host = v6.split(']').next().unwrap_or("");
            (
                host,
                host.chars().all(|c| c.is_ascii_hexdigit() || matches!(c, ':' | '.')),
            )
        }
        None => {
            let host = authority.rsplit_once(':').map_or(authority, |(h, _)| h);
            (
                host,
                host.chars()
                    .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | '_')),
            )
        }
    };
    (!host.is_empty() && plain).then(|| host.to_ascii_lowercase())
}

/// `true` when a credential stored for `old` would reach a different endpoint
/// at `new`: another scheme (an `https` -> `http` downgrade included), host
/// (as [`mirror_host`] normalises it) or port (an absent one read as its
/// scheme's default, 443 or 80). Path, query, fragment and userinfo don't
/// count. Anything this can't parse counts as changed unless the two strings
/// are identical, so a doubt refuses the stored token rather than sending it.
pub(crate) fn credential_target_changed(old: &str, new: &str) -> bool {
    if old == new {
        return false;
    }
    match (credential_target(old), credential_target(new)) {
        (Some(old), Some(new)) => old != new,
        _ => true,
    }
}

fn credential_target(url: &str) -> Option<(String, String, u16)> {
    let (scheme, rest) = url.split_once("://")?;
    let scheme = scheme.to_ascii_lowercase();
    let host = mirror_host(url)?;
    let authority = rest.split(['/', '?', '#']).next().unwrap_or("");
    let authority = authority.rsplit_once('@').map_or(authority, |(_, host)| host);
    let port = match authority.strip_prefix('[') {
        Some(v6) => match v6.split_once(']')?.1 {
            "" => None,
            after => Some(after.strip_prefix(':')?),
        },
        None => authority.rsplit_once(':').map(|(_, port)| port),
    };
    let port = match port {
        None | Some("") => match scheme.as_str() {
            "https" => 443,
            "http" => 80,
            _ => return None,
        },
        // Digits only: `u16::from_str` would also take a leading `+`.
        Some(port) if port.bytes().all(|b| b.is_ascii_digit()) => port.parse().ok()?,
        Some(_) => return None,
    };
    Some((scheme, host, port))
}

/// Refuses a `remote_url` whose host the instance doesn't allow an external
/// mirror to target (`ServerSettings::mirror_allowed_hosts`).
///
/// An empty list allows nothing, deliberately: configuring a mirror makes
/// *the server* open connections to a host of the configurer's choosing,
/// from the server's own network position, so it stays shut until an
/// instance admin opens it host by host.
///
/// Matching is on the *name*, never on a resolved address. The ref sync
/// shells out to `git`, which resolves inside its own process — an
/// address-range check here would be a TOCTOU with DNS rebinding on the far
/// side of it, i.e. the appearance of a control rather than one.
///
/// `*.example.com` matches a subdomain of `example.com` at any depth and
/// not `example.com` itself: a wildcard is a statement about a delegated
/// zone, and an operator who means both writes both.
///
/// A pattern written `http://<host>` (or `http://*.<zone>`) also allows that
/// host over plain `http://`; every other entry, the built-in forges
/// included, allows `https://` only. Every mirror carries a token, which
/// goes out with the very first request, so plain http hands it to anybody
/// on the path; only an operator who knows that path (a forge on the same
/// host or network) can say it is acceptable.
///
/// A string with no `scheme://` is left alone — [`validate_mirror_url`]
/// already refuses to store one, so the only way to hold one is to write it
/// into the bucket directly, and it names a local path rather than any
/// egress. A `scheme://` with no host is refused like any other host that
/// isn't on the list.
pub fn check_host_allowed(remote_url: &str, allowed: &[String]) -> Result<()> {
    let Some((scheme, _)) = remote_url.split_once("://") else {
        return Ok(());
    };
    let plain_http = scheme.eq_ignore_ascii_case("http");
    let host = mirror_host(remote_url).unwrap_or_default();
    let host_matches = |pattern: &str| match pattern.strip_prefix("*.") {
        Some(zone) => {
            host.len() > zone.len() + 1 && host.ends_with(zone) && host.as_bytes()[host.len() - zone.len() - 1] == b'.'
        }
        None => host == pattern,
    };
    let (mut https_only, mut with_http) = (false, false);
    for pattern in allowed {
        match pattern.strip_prefix("http://") {
            Some(pattern) => with_http |= host_matches(pattern),
            None => https_only |= host_matches(pattern),
        }
    }
    let locale = gitquarry_i18n::Locale::DEFAULT;
    if with_http || (https_only && !plain_http) {
        return Ok(());
    }
    if https_only {
        bail!(
            "{}",
            gitquarry_i18n::shared::settings::mirror_plain_http_not_allowed(locale, &host)
        );
    }
    bail!(
        "{}",
        gitquarry_i18n::shared::settings::mirror_host_not_allowed(locale, &host)
    );
}

const MAX_PUBLISH_PATTERN_LEN: usize = 256;
const MAX_PUBLISH_PATTERNS: usize = 256;
const MAX_REF_PATTERN_LEN: usize = 200;
const MAX_IDENTITY_FIELD_LEN: usize = 254;
const MAX_SPDX_LEN: usize = 64;
const MAX_TREE_PATH_LEN: usize = 4096;

/// Validates one path glob of a publish mirror's filter, from either source
/// (the mirror entity or the in-repo `.gitquarry/publish.toml`).
///
/// `!` negation is refused rather than supported: the in-repo file may only
/// ever add exclusions (`docs/publish-mirror-concept.md` §2), and a negated
/// pattern is exactly a way to remove one. A leading `#` is refused too,
/// since `.gitignore` would read it as a comment and silently drop the rule.
pub fn validate_publish_pattern(pattern: &str) -> Result<()> {
    if pattern.trim().is_empty() || pattern.len() > MAX_PUBLISH_PATTERN_LEN {
        bail!("empty or too-long path pattern (max {MAX_PUBLISH_PATTERN_LEN})");
    }
    if pattern.contains(|c: char| c.is_control()) {
        bail!("invalid path pattern (control characters): {pattern:?}");
    }
    if pattern.starts_with('!') {
        bail!("invalid path pattern (negation can't remove an exclusion): {pattern}");
    }
    if pattern.starts_with('#') {
        bail!("invalid path pattern (a leading '#' is a comment in .gitignore syntax): {pattern}");
    }
    if pattern.trim() != pattern {
        bail!("invalid path pattern (leading or trailing whitespace): {pattern:?}");
    }
    if pattern.split('/').any(|seg| seg == "..") {
        bail!("invalid path pattern ('..' segment): {pattern}");
    }
    Ok(())
}

/// Validates a whole list of [`validate_publish_pattern`]s, bounding its size.
pub fn validate_publish_patterns(patterns: &[String]) -> Result<()> {
    if patterns.len() > MAX_PUBLISH_PATTERNS {
        bail!("too many path patterns (max {MAX_PUBLISH_PATTERNS})");
    }
    for pattern in patterns {
        validate_publish_pattern(pattern)?;
    }
    Ok(())
}

/// Validates a `publish_branches`/`publish_tags` pattern: a short name
/// (`master`, `release/*`, `v*`) matched under `refs/heads/` or `refs/tags/`
/// only. A full ref name is refused outright so that nobody reads
/// `refs/merge-requests/*` in this list as something that could work — the
/// namespaces outside heads and tags are never publishable
/// (`docs/publish-mirror-concept.md` §2, "Refs, not just paths").
pub fn validate_publish_ref_pattern(pattern: &str) -> Result<()> {
    if pattern.is_empty() || pattern.len() > MAX_REF_PATTERN_LEN {
        bail!("empty or too-long ref pattern (max {MAX_REF_PATTERN_LEN})");
    }
    if pattern.starts_with("refs/") {
        bail!("invalid ref pattern (a short branch or tag name, not a full ref): {pattern}");
    }
    if pattern
        .contains(|c: char| c.is_control() || c.is_whitespace() || matches!(c, ':' | '^' | '~' | '?' | '[' | '\\'))
    {
        bail!("invalid ref pattern (characters git refuses in a ref name): {pattern:?}");
    }
    if pattern.starts_with(['/', '-', '.']) || pattern.ends_with(['/', '.']) || pattern.contains("..") {
        bail!("invalid ref pattern: {pattern}");
    }
    if pattern.contains("//") || pattern.contains("@{") || pattern.ends_with(".lock") {
        bail!("invalid ref pattern: {pattern}");
    }
    Ok(())
}

/// Validates an email on either side of a publish mirror's identity map.
/// It ends up between `<`/`>` in a commit header, so anything that could
/// close the bracket or start a new header line is refused.
pub fn validate_identity_email(email: &str) -> Result<()> {
    if email.is_empty() || email.len() > MAX_IDENTITY_FIELD_LEN {
        bail!("empty or too-long identity email (max {MAX_IDENTITY_FIELD_LEN})");
    }
    if email.contains(|c: char| c.is_control() || c.is_whitespace() || matches!(c, '<' | '>')) || !email.contains('@') {
        bail!("invalid identity email: {email:?}");
    }
    Ok(())
}

/// Validates the public name an identity mapping writes into a commit
/// header — same header-breaking characters as [`validate_identity_email`].
pub fn validate_identity_name(name: &str) -> Result<()> {
    if name.trim().is_empty() || name.len() > MAX_IDENTITY_FIELD_LEN {
        bail!("empty or too-long identity name (max {MAX_IDENTITY_FIELD_LEN})");
    }
    if name.contains(|c: char| c.is_control() || matches!(c, '<' | '>')) {
        bail!("invalid identity name: {name:?}");
    }
    Ok(())
}

/// Validates a declared SPDX license expression (`MIT`, `Apache-2.0`,
/// `GPL-2.0-or-later WITH Classpath-exception-2.0`): the characters the SPDX
/// grammar uses, nothing that could escape the text it is compared against.
pub fn validate_spdx_id(spdx: &str) -> Result<()> {
    if spdx.trim().is_empty() || spdx.len() > MAX_SPDX_LEN {
        bail!("empty or too-long SPDX id (max {MAX_SPDX_LEN})");
    }
    if !spdx
        .chars()
        .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | '+' | ' ' | '(' | ')' | ':'))
    {
        bail!("invalid SPDX id: {spdx:?}");
    }
    Ok(())
}

/// Validates a mirror id as [`crate::access::generate_mirror_id`] mints
/// it: 16 lowercase hex digits. A publish mirror's id ends up in its bucket
/// keys (`repos/<uid>/publish/<id>/…`), so nothing else may pass for one.
pub fn validate_mirror_id(id: &str) -> Result<()> {
    if id.len() != 16 || !id.bytes().all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b)) {
        bail!("invalid mirror id (16 lowercase hex characters): {id:?}");
    }
    Ok(())
}

/// Validates a full 40-hex SHA-1 object id.
pub fn validate_sha(sha: &str) -> Result<()> {
    if sha.len() != 40 || !sha.bytes().all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b)) {
        bail!("invalid object id (40 lowercase hex characters): {sha:?}");
    }
    Ok(())
}

/// Validates a tree path as typed into a secret-scan allowlist entry. Empty
/// is allowed: it names a commit message rather than a file.
pub fn validate_tree_path(path: &str) -> Result<()> {
    if path.len() > MAX_TREE_PATH_LEN {
        bail!("too-long path (max {MAX_TREE_PATH_LEN})");
    }
    if path.contains(|c: char| c.is_control()) || path.starts_with('/') || path.split('/').any(|seg| seg == "..") {
        bail!("invalid path: {path:?}");
    }
    Ok(())
}

/// Largest pull request number accepted: every forge numbers them from 1,
/// and the number ends up in a ref name the public remote is asked for.
const MAX_PR_NUMBER: u64 = u32::MAX as u64;
const MAX_BRANCH_NAME_LEN: usize = 200;
/// Deeper than any real tree, shallow enough that walking it never recurses
/// far on hostile input.
pub const MAX_INBOUND_PATH_DEPTH: usize = 64;

/// Validates a public pull request number as typed by an operator: decimal
/// digits only, no sign, no leading zero.
pub fn validate_pr_number(raw: &str) -> Result<u64> {
    let valid = !raw.is_empty() && raw.len() <= 10 && raw.bytes().all(|b| b.is_ascii_digit()) && !raw.starts_with('0');
    match raw.parse::<u64>() {
        Ok(n) if valid && n <= MAX_PR_NUMBER => Ok(n),
        _ => bail!("invalid pull request number: {raw:?}"),
    }
}

/// Validates a short branch name that becomes part of a refspec sent to the
/// public remote (`refs/heads/<name>`): a conservative subset of what
/// [git-check-ref-format](https://git-scm.com/docs/git-check-ref-format)
/// allows, so no refspec syntax (`:`, `+`, `*`, `^`, `~`) and no option can
/// be smuggled in.
pub fn validate_branch_name(name: &str) -> Result<()> {
    if name.is_empty() || name.len() > MAX_BRANCH_NAME_LEN {
        bail!("empty or too-long branch name (max {MAX_BRANCH_NAME_LEN})");
    }
    let charset = name
        .bytes()
        .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'/'));
    let segments_ok = name
        .split('/')
        .all(|seg| !seg.is_empty() && !seg.starts_with('.') && !seg.ends_with(".lock") && !seg.ends_with('.'));
    if !charset || !segments_ok || name.starts_with('-') || name.contains("..") {
        bail!("invalid branch name: {name:?}");
    }
    Ok(())
}

/// Validates a path a public pull request changes, before it is looked at
/// any further (`docs/publish-mirror-inbound-concept.md` §3.12, "Path
/// traversal and `.git` tricks"). Stricter than [`validate_tree_path`] and
/// than git's own fsck, because the path is about to sit in a private tree
/// that maintainers check out on any filesystem: no segment that is `.git`
/// once case-folded and stripped of the code points HFS+ ignores, no 8.3
/// alias `git~1`, no `\`, no `:` (NTFS streams, drive letters), no segment
/// ending in `.` or a space (Windows drops them), no control character.
pub fn validate_inbound_path(path: &str) -> Result<()> {
    validate_tree_path(path)?;
    let segments: Vec<&str> = path.split('/').collect();
    if path.is_empty() || segments.len() > MAX_INBOUND_PATH_DEPTH {
        bail!("invalid path: {path:?}");
    }
    for seg in segments {
        let folded: String = seg
            .chars()
            .filter(|c| !is_hfs_ignorable(*c))
            .collect::<String>()
            .to_lowercase();
        let unsafe_segment = seg.is_empty()
            || seg == "."
            || seg.ends_with(['.', ' '])
            || seg.contains(['\\', ':'])
            || folded == ".git"
            || folded == "git~1";
        if unsafe_segment {
            bail!("invalid path: {path:?}");
        }
    }
    Ok(())
}

/// The code points HFS+ drops when it compares names, so that `.g\u{200c}it`
/// opens `.git` on a Mac (git's own list, `is_hfs_dot_generic` in
/// `utf8.c`).
fn is_hfs_ignorable(c: char) -> bool {
    matches!(c, '\u{200c}'..='\u{200f}' | '\u{202a}'..='\u{202e}' | '\u{206a}'..='\u{206f}' | '\u{feff}')
}

const MAX_MIRROR_REF_LEN: usize = 1024;

/// Validates a full branch or tag name as a mirror syncs it, before it is
/// used as the source of a fetch refspec and under the private namespace of
/// `crate::divergence`. Only `refs/heads/` and `refs/tags/`, the two
/// namespaces a mirror syncs, and a subset of
/// [git-check-ref-format](https://git-scm.com/docs/git-check-ref-format):
/// nothing that is refspec syntax (`:`, `+` up front, `*`, `^`, `~`, `?`,
/// `[`), no `..`, `@{`, `//`, control character or whitespace, and no segment
/// that starts with `.` or ends with `.lock`.
pub fn validate_mirror_ref_name(name: &str) -> Result<()> {
    let short = name
        .strip_prefix("refs/heads/")
        .or_else(|| name.strip_prefix("refs/tags/"));
    let Some(short) = short.filter(|s| !s.is_empty()) else {
        bail!("not a branch or tag name: {name:?}");
    };
    if name.len() > MAX_MIRROR_REF_LEN {
        bail!("too-long ref name (max {MAX_MIRROR_REF_LEN})");
    }
    let bad_char = name.contains(|c: char| {
        c.is_control() || c.is_whitespace() || matches!(c, ':' | '^' | '~' | '?' | '*' | '[' | '\\')
    });
    let bad_shape = name.contains("..")
        || name.contains("@{")
        || name.contains("//")
        || short.starts_with(['-', '+'])
        || name.ends_with(['/', '.'])
        || short
            .split('/')
            .any(|seg| seg.is_empty() || seg.starts_with('.') || seg.ends_with(".lock"));
    if bad_char || bad_shape {
        bail!("invalid ref name: {name:?}");
    }
    Ok(())
}

/// Validates a path inside a tree that names one file of a diff. Any byte
/// git allows in a tree entry passes, newlines, spaces and a leading `-`
/// included, because a diverged branch can carry any of them; refused are
/// only what no tree can hold (NUL, an empty segment, `.` or `..`), a leading
/// `/`, and a length past what a form or a command line should carry. The
/// diff runs it as a literal pathspec after `--`, so no character in it is
/// read as an option or a glob.
pub fn validate_diff_path(path: &str) -> Result<()> {
    if path.is_empty() || path.len() > MAX_TREE_PATH_LEN {
        bail!("empty or too-long path (max {MAX_TREE_PATH_LEN})");
    }
    if path.contains('\0') || path.split('/').any(|seg| seg.is_empty() || seg == "." || seg == "..") {
        bail!("invalid path: {path:?}");
    }
    Ok(())
}
