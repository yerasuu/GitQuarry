use super::{AssetName, Gate, NoFields, ReleaseTag, asset_error, domain_error, edit_conflict, invalid, no_such_asset};
use crate::api::auth::ApiPrincipal;
use crate::api::error::{ApiError, ErrorCode};
use crate::api::limits::Streamed;
use crate::api::repos::RepoUid;
use crate::api::resource::Operation;
use crate::api::write::{Mode, StreamedWrite, WriteRequest, parse};
use crate::app::{AppContext, REQUEST_BACKEND};
use crate::domain::release::{self, AssetBytesKept, NewAsset, Rejection, RejectionKind, Spool};
use crate::storage::Cas;
use crate::validate;
use axum::Json;
use axum::body::Body;
use axum::extract::State;
use axum::http::{HeaderMap, HeaderValue, StatusCode, Uri, header};
use axum::response::{IntoResponse, Response};
use futures::StreamExt;
use gitquarry_i18n::Locale;
use serde::Serialize;
use std::sync::Arc;

fn too_large() -> ApiError {
    ApiError::new(
        ErrorCode::RequestTooLarge,
        format!("an asset holds at most {} bytes", release::MAX_ASSET_BYTES),
    )
    .with_hint("split the file, or attach a smaller one")
}

/// What a dry run of an upload answers: the checks passed, and what would
/// be stored.
#[derive(Serialize)]
struct UploadPreview {
    name: String,
    content_type: &'static str,
    /// `?size=`, else `Content-Length`, when the request sent one.
    size: Option<u64>,
    max_bytes: u64,
}

/// The last `?key=` of `uri`.
fn query(uri: &Uri, key: &str) -> Option<String> {
    form_urlencoded::parse(uri.query().unwrap_or_default().as_bytes())
        .filter(|(k, _)| k == key)
        .last()
        .map(|(_, value)| value.into_owned())
}

/// `POST /_api/v1/repos/{uid}/releases/{tag}/assets?name=&size=`: the
/// request body, as is, becomes the asset `name` of the release.
/// Streamed to a scratch file, never held in memory, and refused with `413
/// request_too_large` past `release::MAX_ASSET_BYTES` with nothing stored:
/// up front when `size` or `Content-Length` says so, else once that many
/// bytes arrived. Nothing is read before the token, the release and the
/// name pass, nor once the owner's storage quota has no room for the
/// declared size (`403 forbidden`, checked again for the real size). A dry
/// run reads no body, so `size` is how it previews the real file against
/// the cap and the quota; on a real upload the body decides. Answers
/// `201` with the asset and its download URL in `Location`.
pub(in crate::api) async fn upload(
    State(ctx): State<Arc<AppContext>>,
    principal: ApiPrincipal,
    (uid, tag): (RepoUid, ReleaseTag),
    uri: Uri,
    headers: HeaderMap,
    write: StreamedWrite,
    body: Body,
) -> Result<Response, ApiError> {
    let gate = Gate::open(&ctx, &principal, uid.clone(), Operation::Write).await?;
    let tag = tag.get()?;
    let name =
        validate::validate_asset_filename(&query(&uri, "name").unwrap_or_default()).map_err(|e| invalid("name", &e))?;
    let size = query(&uri, "size")
        .map(|v| {
            v.parse::<u64>().map_err(|_| {
                ApiError::new(ErrorCode::InvalidParameter, "`size` must be a whole number of bytes")
                    .with_hint("pass the file's size in bytes, or omit `size`")
            })
        })
        .transpose()?;
    let content_length = headers
        .get(header::CONTENT_LENGTH)
        .map(|v| v.to_str().ok().and_then(|v| v.parse::<u64>().ok()))
        .map(|v| v.ok_or_else(|| ApiError::new(ErrorCode::InvalidParameter, "`Content-Length` is not a number")))
        .transpose()?;
    if size
        .into_iter()
        .chain(content_length)
        .any(|len| len > release::MAX_ASSET_BYTES)
    {
        return Err(too_large());
    }
    let resolved = &gate.target.resolved;
    if let Err(e) = release::check_new_asset(resolved, &tag, &name, Locale::DEFAULT).await {
        // A retry of an upload that landed finds its own asset, or the repo
        // archived since; the key's stored answer, not this early check,
        // decides what it gets back.
        let retry = write.keyed()
            && match Rejection::of(&e).map(Rejection::kind) {
                Some(RejectionKind::AlreadyExists) => true,
                Some(RejectionKind::Archived) => write.mode() == Mode::Apply,
                Some(
                    RejectionKind::NotFound
                    | RejectionKind::Invalid
                    | RejectionKind::TooLarge
                    | RejectionKind::OverQuota
                    | RejectionKind::Protected,
                )
                | None => false,
            };
        if !retry {
            return Err(domain_error(&e));
        }
    }
    // A keyed retry of an upload that landed is already billed for it; the
    // check inside the write decides only when there is no stored answer.
    if !write.keyed() {
        // A dry run sends no body, so an empty one says nothing about the file.
        let sent = content_length.filter(|&len| len > 0 || write.mode() == Mode::Apply);
        // Of an unknown size it is weighed as the smallest file that takes room,
        // so that an owner with none left is refused before the body is read.
        let declared = size.max(sent).unwrap_or(1);
        release::check_asset_quota(&ctx, resolved, declared, Locale::DEFAULT)
            .await
            .map_err(|e| domain_error(&e))?;
    }
    if write.mode() == Mode::DryRun {
        return Ok(Json(UploadPreview {
            content_type: validate::guess_content_type(&name),
            name,
            size: size.or(content_length),
            max_bytes: release::MAX_ASSET_BYTES,
        })
        .into_response());
    }

    let mut spool = Spool::new(Locale::DEFAULT).map_err(|e| ApiError::internal(&e))?;
    let mut chunks = body.into_data_stream();
    while let Some(chunk) = chunks.next().await {
        let chunk =
            chunk.map_err(|_| ApiError::new(ErrorCode::InvalidParameter, "the request body could not be read"))?;
        spool.push(&chunk).await.map_err(|e| domain_error(&e))?;
    }
    let spooled = spool.finish().await.map_err(|e| ApiError::internal(&e))?;

    let latest = ctx.latest_backend();
    let store = store_upload(&ctx, &principal, uid, &tag, &name, &spooled, write);
    REQUEST_BACKEND.scope(latest, store).await
}

/// The rest of [`upload`] once `spooled` holds the whole file. That can take
/// hours, so whether the request may is asked again, of a backend that has read
/// nothing yet.
async fn store_upload(
    ctx: &Arc<AppContext>,
    principal: &ApiPrincipal,
    uid: RepoUid,
    tag: &str,
    name: &str,
    spooled: &release::SpooledAsset,
    write: StreamedWrite,
) -> Result<Response, ApiError> {
    let principal = &principal.as_stored_now(ctx).await?;
    let gate = &Gate::open(ctx, principal, uid, Operation::Write).await?;
    let resolved = &gate.target.resolved;
    let response = write
        .run(ctx, principal, &spooled.sha256, |_mode| async move {
            let _room = release::hold_asset_room(ctx, resolved, spooled.size, Locale::DEFAULT)
                .await
                .map_err(|e| domain_error(&e))?;
            let username = principal.user().username.as_str();
            let asset = NewAsset {
                tag,
                filename: name,
                source: &spooled.path,
                size: spooled.size,
                sha256: &spooled.sha256,
                uploaded_by: username,
                signature: None,
                locale: Locale::DEFAULT,
            };
            match release::add_asset(ctx, resolved, asset)
                .await
                .map_err(|e| domain_error(&e))?
            {
                Cas::Ok => {
                    gate.record(ctx, principal, "release.asset.add", tag, Some(name.to_string()))
                        .await
                }
                Cas::Conflict => return Err(edit_conflict()),
            }
            let asset = release::find_asset(resolved, tag, name, Locale::DEFAULT)
                .await
                .map_err(|e| domain_error(&e))?;
            Ok((
                StatusCode::CREATED,
                [(header::LOCATION, gate.download_url(tag, name))],
                Json(gate.asset(tag, asset)),
            )
                .into_response())
        })
        .await;
    Ok(response)
}

/// `GET /_api/v1/repos/{uid}/releases/{tag}/assets/{name}`: the asset's
/// bytes, streamed, with its `Content-Type`, `Content-Length` and
/// an `attachment` disposition. Outside the response cap the JSON answers
/// have: an asset is bounded where it was uploaded.
pub(in crate::api) async fn download(
    State(ctx): State<Arc<AppContext>>,
    principal: ApiPrincipal,
    uid: RepoUid,
    tag: ReleaseTag,
    name: AssetName,
) -> Result<Response, ApiError> {
    let gate = Gate::open(&ctx, &principal, uid, Operation::Read).await?;
    let (tag, name) = (tag.get().map_err(|_| no_such_asset())?, name.get()?);
    let download = release::download_asset(
        &gate.target.resolved.remote,
        &tag,
        &name,
        gate.may_write(),
        Locale::DEFAULT,
    )
    .await
    .map_err(|e| asset_error(&e))?;
    let mut response = (
        StatusCode::OK,
        [
            (header::CONTENT_TYPE, download.content_type.to_string()),
            (header::CONTENT_LENGTH, download.len.to_string()),
            // `validate_asset_filename` keeps `"`, `\` and control characters
            // out of `name`, so it can sit in the quoted string as is.
            (header::CONTENT_DISPOSITION, format!("attachment; filename=\"{name}\"")),
        ],
        download.into_body(),
    )
        .into_response();
    response
        .headers_mut()
        .insert(header::X_CONTENT_TYPE_OPTIONS, HeaderValue::from_static("nosniff"));
    response.extensions_mut().insert(Streamed);
    Ok(response)
}

/// `DELETE /_api/v1/repos/{uid}/releases/{tag}/assets/{name}`: the asset, metadata first and its bytes once that landed. Answers with the
/// asset as it was.
pub(in crate::api) async fn delete_asset(
    State(ctx): State<Arc<AppContext>>,
    principal: ApiPrincipal,
    uid: RepoUid,
    tag: ReleaseTag,
    name: AssetName,
    write: WriteRequest,
) -> Result<Response, ApiError> {
    let gate = Gate::open(&ctx, &principal, uid, Operation::Write).await?;
    let (tag, name) = (tag.get().map_err(|_| no_such_asset())?, name.get()?);
    let (ctx, principal, gate, tag, name) = (&ctx, &principal, &gate, tag.as_str(), name.as_str());
    let response = write
        .run(ctx, principal, |mode, body| async move {
            parse::<NoFields>(&body)?;
            gate.target.require_unarchived()?;
            let resolved = &gate.target.resolved;
            let asset = release::find_asset(resolved, tag, name, Locale::DEFAULT)
                .await
                .map_err(|e| asset_error(&e))?;
            if mode == Mode::Apply {
                let removed = release::remove_asset(resolved, tag, name, Locale::DEFAULT).await;
                let bytes_kept = matches!(&removed, Err(e) if e.is::<AssetBytesKept>());
                if !bytes_kept && removed.map_err(|e| asset_error(&e))? == Cas::Conflict {
                    return Err(edit_conflict());
                }
                gate.record(ctx, principal, "release.asset.remove", tag, Some(name.to_string()))
                    .await;
                if bytes_kept {
                    return Err(ApiError::new(
                        ErrorCode::Internal,
                        "the asset was removed from the release, but the bucket kept its bytes",
                    )
                    .with_hint("an operator deletes them with `gitquarry fsck --apply`, run twice at least 24 hours apart; the server log says why they stayed"));
                }
            }
            Ok(Json(gate.asset(tag, asset)).into_response())
        })
        .await;
    Ok(response)
}
