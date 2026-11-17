//! The packument, `GET /_packages/npm/{name}`: one JSON document that lists
//! every version of a package, each with its whole manifest. A package can
//! hold `max_versions_per_package` versions of up to
//! [`s3db::MAX_OBJECT_BYTES`] each, so the document is written to the
//! response a version at a time: a request holds one version record and its
//! JSON, never the document or a page of records.
//!
//! Its size is capped by `max_packument_bytes`. A refusal has to come before
//! the status line, and the size is only known once every version has been
//! read, so the document is produced twice: once counted and dropped, then
//! sent. That doubles the reads of a packument that fits, in exchange for
//! memory that doesn't grow with it, a 413 rather than a cut-off body for
//! one that doesn't, and every record proven to decrypt before anything is
//! sent. The first pass stops at the cap, so a refused request costs at
//! most `max_packument_bytes` of output.
//!
//! The document's shape follows
//! [npm/registry: package metadata](https://github.com/npm/registry/blob/main/docs/responses/package-metadata.md),
//! in both its forms: the full one (`npm view`, `npm publish`) and the
//! abbreviated one `npm install` asks for with an `Accept` of
//! [`ABBREVIATED`], which keeps only what installing needs and leaves out
//! the readme and other heavy manifest fields.

use super::{DEFAULT_REGISTRY_URL, FORMAT};
use crate::error::Refused;
use crate::state::ArtifactsState;
use crate::storage::package::{self, PackageFile, PackageTags};
use crate::validate::validate_package_name;
use crate::web::caller::{Caller, READ};
use crate::web::error::ApiError;
use crate::web::files;
use anyhow::{Context, Result};
use axum::body::{Body, Bytes};
use axum::extract::{Path, State};
use axum::http::{HeaderMap, HeaderValue, header};
use axum::response::{IntoResponse, Response};
use futures::{StreamExt, TryStreamExt};
use gitquarry_wire::artifacts::NPM_REGISTRY_URL_HEADER;
use serde_json::{Map, Value};
use std::sync::Arc;

/// The media type of npm's abbreviated packument.
const ABBREVIATED: &str = "application/vnd.npm.install-v1+json";

/// The version fields the abbreviated form keeps, as npm/registry lists
/// them; `name`, `version` and `dist` are always there.
const ABBREVIATED_FIELDS: [&str; 19] = [
    "name",
    "version",
    "deprecated",
    "dependencies",
    "acceptDependencies",
    "optionalDependencies",
    "devDependencies",
    "bundleDependencies",
    "peerDependencies",
    "peerDependenciesMeta",
    "bin",
    "directories",
    "dist",
    "engines",
    "_hasShrinkwrap",
    "hasInstallScript",
    "funding",
    "cpu",
    "os",
];

/// The scripts npm runs when it installs a package
/// ([npm: scripts](https://docs.npmjs.com/cli/v11/using-npm/scripts#npm-install)),
/// which the abbreviated form drops along with `scripts` and reports as
/// `hasInstallScript`. A package whose only install step is the node-gyp
/// build npm infers from a `binding.gyp` isn't flagged: that file is in the
/// tarball, which a packument never reads.
const INSTALL_SCRIPTS: [&str; 3] = ["preinstall", "install", "postinstall"];

#[derive(Clone, Copy)]
enum Form {
    Full,
    Abbreviated,
}

impl Form {
    /// The abbreviated form when the client accepts it at least as much as
    /// `application/json`, by the `q` weights of
    /// [RFC 9110 section 12.5.1](https://www.rfc-editor.org/rfc/rfc9110#section-12.5.1).
    /// npm's own `Accept` for an install is
    /// `application/vnd.npm.install-v1+json; q=1.0, application/json; q=0.8, */*`.
    fn negotiate(headers: &HeaderMap) -> Form {
        let mut abbreviated = 0.0f32;
        let mut full = 0.0f32;
        let ranges = headers
            .get_all(header::ACCEPT)
            .iter()
            .filter_map(|v| v.to_str().ok())
            .flat_map(|v| v.split(','));
        for range in ranges {
            let mut parts = range.split(';');
            let media = parts.next().unwrap_or_default().trim();
            let q = parts
                .filter_map(|p| p.split_once('='))
                .find(|(key, _)| key.trim().eq_ignore_ascii_case("q"))
                .and_then(|(_, value)| value.trim().parse::<f32>().ok())
                .unwrap_or(1.0);
            if media.eq_ignore_ascii_case(ABBREVIATED) {
                abbreviated = abbreviated.max(q);
            } else if media.eq_ignore_ascii_case("application/json") {
                full = full.max(q);
            }
        }
        if abbreviated > 0.0 && abbreviated >= full {
            Form::Abbreviated
        } else {
            Form::Full
        }
    }
}

/// What every chunk of one packument is built from.
struct Packument {
    state: Arc<ArtifactsState>,
    name: String,
    form: Form,
    /// `{registry}/{escaped name}/-/`, which each `dist.tarball` extends with
    /// its filename.
    tarball_base: String,
    /// Everything before the first version, `{"_id":…,"versions":{` in the
    /// full form.
    head: Bytes,
}

impl Packument {
    /// The abbreviated form leaves out `modified`, which npm/registry lists
    /// but never marks as always present: versions are stamped in Unix
    /// seconds, not the ISO string it calls for, and nothing `npm install`
    /// does needs it.
    fn new(state: Arc<ArtifactsState>, name: String, form: Form, registry: &str, tags: &PackageTags) -> Result<Self> {
        let mut head = Vec::new();
        head.push(b'{');
        if let Form::Full = form {
            head.extend_from_slice(br#""_id":"#);
            serde_json::to_writer(&mut head, &name).context("writing the packument head")?;
            head.push(b',');
        }
        head.extend_from_slice(br#""dist-tags":"#);
        serde_json::to_writer(&mut head, &tags.0).context("writing the packument head")?;
        head.extend_from_slice(br#","name":"#);
        serde_json::to_writer(&mut head, &name).context("writing the packument head")?;
        head.extend_from_slice(br#","versions":{"#);
        Ok(Packument {
            tarball_base: format!("{registry}/{}/-/", name.replace('/', "%2f")),
            state,
            name,
            form,
            head: Bytes::from(head),
        })
    }

    /// The manifest as published, cut down to [`ABBREVIATED_FIELDS`] in that
    /// form, with a `dist.tarball` the stored one never has: its URL is the
    /// public one core's proxy sends with each request.
    fn manifest(&self, stored: Value, tarball: Option<&PackageFile>) -> Map<String, Value> {
        let mut manifest = match stored {
            Value::Object(manifest) => manifest,
            _ => Map::new(),
        };
        if let Form::Abbreviated = self.form {
            let installs = manifest
                .get("scripts")
                .and_then(Value::as_object)
                .is_some_and(|scripts| INSTALL_SCRIPTS.iter().any(|script| scripts.contains_key(*script)));
            manifest.retain(|field, _| ABBREVIATED_FIELDS.contains(&field.as_str()));
            if installs && !manifest.contains_key("hasInstallScript") {
                manifest.insert("hasInstallScript".to_string(), Value::Bool(true));
            }
        }
        if let Some(file) = tarball
            && let Some(Value::Object(dist)) = manifest.get_mut("dist")
        {
            let url = format!("{}{}", self.tarball_base, file.filename);
            dist.insert("tarball".to_string(), Value::String(url));
        }
        manifest
    }
}

/// Where the version listing stands between two chunks.
enum Listing {
    /// More names to list, after this one.
    Next(Option<String>),
    /// Every name listed; the closing braces are still to be written.
    Exhausted,
    Closed,
}

/// Walks one packument chunk by chunk: the head, one entry per version, the
/// closing braces.
struct Cursor {
    doc: Arc<Packument>,
    head: Option<Bytes>,
    page: std::vec::IntoIter<String>,
    listing: Listing,
    wrote_version: bool,
    written_bytes: u64,
}

impl Cursor {
    fn new(doc: Arc<Packument>) -> Self {
        Cursor {
            head: Some(doc.head.clone()),
            doc,
            page: Vec::new().into_iter(),
            listing: Listing::Next(None),
            wrote_version: false,
            written_bytes: 0,
        }
    }

    /// [`Self::next_piece`], held to `max_packument_bytes`.
    ///
    /// # Errors
    ///
    /// [`Refused::PackumentTooLarge`] as soon as the document passes the
    /// cap; any error of [`Self::next_piece`].
    async fn next_chunk(&mut self) -> Result<Option<Bytes>> {
        let chunk = self.next_piece().await?;
        if let Some(chunk) = &chunk {
            self.written_bytes = self.written_bytes.saturating_add(chunk.len() as u64);
            let max_bytes = self.doc.state.limits.max_packument_bytes;
            if self.written_bytes > max_bytes {
                return Err(Refused::PackumentTooLarge { max_bytes }.into());
            }
        }
        Ok(chunk)
    }

    /// The next piece of the document, `None` once all of it is out.
    ///
    /// # Errors
    ///
    /// A failed listing, or a version record that can't be read or doesn't
    /// decrypt: never skipped, since a packument missing a version reads
    /// as a valid one.
    async fn next_piece(&mut self) -> Result<Option<Bytes>> {
        if let Some(head) = self.head.take() {
            return Ok(Some(head));
        }
        loop {
            if let Some(version) = self.page.next() {
                match self.entry(&version).await? {
                    Some(entry) => return Ok(Some(entry)),
                    None => continue,
                }
            }
            match std::mem::replace(&mut self.listing, Listing::Closed) {
                Listing::Next(after) => {
                    let page = package::list_package_version_names(
                        self.doc.state.backend.as_ref(),
                        FORMAT,
                        &self.doc.name,
                        after.as_deref(),
                        package::MAX_PAGE_LEN,
                    )
                    .await?;
                    self.page = page.items.into_iter();
                    self.listing = match page.next_after {
                        Some(next) => Listing::Next(Some(next)),
                        None => Listing::Exhausted,
                    };
                }
                Listing::Exhausted => return Ok(Some(Bytes::from_static(b"}}"))),
                Listing::Closed => return Ok(None),
            }
        }
    }

    /// `"version":{manifest}`, after a comma unless it is the first.
    async fn entry(&mut self, version: &str) -> Result<Option<Bytes>> {
        let state = &self.doc.state;
        let (meta, _) =
            package::get_package_version(state.backend.as_ref(), &state.cipher, FORMAT, &self.doc.name, version)
                .await?;
        // Listed but gone by the time it is read: only a package delete
        // removes versions, and the packument of a deleted package may as
        // well stop listing them.
        let Some(meta) = meta else {
            return Ok(None);
        };
        let manifest = self.doc.manifest(meta.format_metadata, meta.files.first());
        let mut entry = Vec::new();
        if self.wrote_version {
            entry.push(b',');
        }
        serde_json::to_writer(&mut entry, &meta.version).context("writing a packument entry")?;
        entry.push(b':');
        serde_json::to_writer(&mut entry, &manifest).context("writing a packument entry")?;
        self.wrote_version = true;
        Ok(Some(Bytes::from(entry)))
    }
}

/// Produces the whole document and drops it, so that a packument over the
/// cap, or with a record that doesn't decrypt, is refused before anything
/// is sent.
async fn check(doc: &Arc<Packument>) -> Result<()> {
    let mut cursor = Cursor::new(Arc::clone(doc));
    while cursor.next_chunk().await?.is_some() {}
    Ok(())
}

/// The document as a response body, produced as it is sent.
///
/// It is produced anew, so it can differ from the one [`check`] passed: a
/// version published in between is listed, and may take it past the cap.
/// A failure once the status line is out can't become an error response, so
/// the stream ends with the error instead: hyper then drops the connection
/// without the final chunk, the client sees a truncated transfer rather than
/// a shorter document that parses, and core's proxy passes the abort on.
/// Fused because a body adapter in front of this one (core's compression)
/// may poll once more after the end.
fn body(doc: Arc<Packument>) -> Body {
    let name = doc.name.clone();
    let chunks = futures::stream::try_unfold(Cursor::new(doc), |mut cursor| async move {
        Ok(cursor.next_chunk().await?.map(|chunk| (chunk, cursor)))
    })
    .inspect_err(move |err: &anyhow::Error| {
        tracing::error!(target: "gitquarry_artifacts::web", package = %name, error = %format!("{err:#}"), "packument stopped part-way, connection aborted");
    })
    .fuse();
    Body::from_stream(chunks)
}

/// `GET /_packages/npm/{name}`: the packument, abbreviated when `Accept`
/// asks for it, with each version's `dist.tarball` built from
/// [`NPM_REGISTRY_URL_HEADER`]. 413 `packument_too_large` past
/// `max_packument_bytes`. Both forms go out as `application/json`, since
/// npm/registry's document names no response type for either, with
/// `Vary: Accept` so a cache keeps them apart.
pub(crate) async fn handler_packument(
    State(state): State<Arc<ArtifactsState>>,
    Path(name): Path<String>,
    headers: HeaderMap,
) -> Result<Response, ApiError> {
    let caller = Caller::from_headers(&headers, &state)?;
    validate_package_name(FORMAT, &name).map_err(|e| ApiError::invalid(&e))?;
    caller.authorize(&state, READ).await?;
    files::owned_package(&state, FORMAT, &name, &caller.owner).await?;
    let registry = headers
        .get(NPM_REGISTRY_URL_HEADER)
        .and_then(|v| v.to_str().ok())
        .map_or(DEFAULT_REGISTRY_URL, |url| url.trim_end_matches('/'));
    let (tags, _) = package::get_tags(state.backend.as_ref(), &state.cipher, FORMAT, &name).await?;
    let form = Form::negotiate(&headers);
    let doc = Arc::new(Packument::new(state, name, form, registry, &tags)?);
    check(&doc).await?;
    let headers = [
        (header::CONTENT_TYPE, HeaderValue::from_static("application/json")),
        (header::VARY, HeaderValue::from_static("accept")),
    ];
    Ok((headers, body(doc)).into_response())
}
