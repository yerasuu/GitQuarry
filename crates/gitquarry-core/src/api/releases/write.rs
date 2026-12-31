use super::read::view_resource;
use super::{Gate, NoFields, ReleaseTag, domain_error, edit_conflict, invalid};
use crate::api::auth::ApiPrincipal;
use crate::api::error::{ApiError, ErrorCode};
use crate::api::repos::RepoUid;
use crate::api::resource::{IfMatch, Operation};
use crate::api::write::{Mode, WriteRequest, parse};
use crate::app::AppContext;
use crate::domain::release::{self, RejectionKind, ReleaseEdit, TagPlan};
use crate::domain::repo;
use crate::storage::remote::ReleaseMeta;
use crate::storage::{Cas, cas_retry_backoff};
use crate::validate;
use axum::Json;
use axum::extract::State;
use axum::http::{HeaderMap, StatusCode, header};
use axum::response::{IntoResponse, Response};
use gitquarry_i18n::Locale;
use serde::{Deserialize, Serialize};
use std::sync::Arc;

fn title(raw: &str) -> Result<String, ApiError> {
    validate::validate_issue_title(raw).map_err(|e| invalid("title", &e))
}

fn notes(raw: &str) -> Result<(), ApiError> {
    validate::validate_text_body(raw).map_err(|e| invalid("notes", &e))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct CreateInput {
    tag: String,
    /// A branch, tag or commit to create `tag` at when it doesn't exist; a
    /// check that it points there when it does.
    target: Option<String>,
    /// `tag` when absent or blank.
    title: Option<String>,
    #[serde(default)]
    notes: String,
    /// Fills `notes` with the commit subjects since the previous tag, as
    /// the web UI's generate-notes button does; `notes` must then be empty.
    #[serde(default)]
    generate_notes: bool,
    #[serde(default)]
    draft: bool,
    #[serde(default)]
    prerelease: bool,
}

#[derive(Serialize)]
struct CreateBody {
    #[serde(flatten)]
    release: super::ReleaseBody,
    /// `tag` did not exist and this request created it (in a dry run: would
    /// create it) at `target`.
    tag_created: bool,
}

/// `POST /_api/v1/repos/{uid}/releases`: a release of `tag`, creating the
/// tag at `target` first when the repo doesn't have it. Answers `201` with
/// the release and its URL in `Location`. The
/// `.tar.gz` and `.zip` source archives are generated in the background,
/// as for a release made in the web UI, and show up as assets once done.
pub(in crate::api) async fn create(
    State(ctx): State<Arc<AppContext>>,
    principal: ApiPrincipal,
    uid: RepoUid,
    headers: HeaderMap,
    write: WriteRequest,
) -> Result<Response, ApiError> {
    let gate = Gate::open(&ctx, &principal, uid, Operation::Write).await?;
    let (ctx, principal, gate, headers) = (&ctx, &principal, &gate, &headers);
    let response = write
        .run(ctx, principal, |mode, body| async move {
            let input: CreateInput = parse(&body)?;
            gate.target.require_unarchived()?;
            let tag = input.tag.trim();
            validate::validate_tag_name(tag).map_err(|e| invalid("tag", &e))?;
            let target = input.target.as_deref().map(str::trim).filter(|t| !t.is_empty());
            if let Some(target) = target {
                validate::validate_rev(target).map_err(|e| invalid("target", &e))?;
            }
            let title = match input.title.as_deref().map(str::trim) {
                None | Some("") => tag.to_string(),
                Some(raw) => title(raw)?,
            };
            notes(&input.notes)?;
            if input.generate_notes && !input.notes.trim().is_empty() {
                return Err(ApiError::new(
                    ErrorCode::InvalidParameter,
                    "`notes` and `generate_notes` can't both be given",
                )
                .with_hint("drop `notes` to have them generated, or `generate_notes` to keep yours"));
            }
            let resolved = &gate.target.resolved;
            let username = principal.user().username.as_str();
            let plan = release::plan_tag(ctx, resolved, tag, target, Locale::DEFAULT)
                .await
                .map_err(|e| {
                    let error = domain_error(&e);
                    let missing_tag = target.is_none()
                        && release::Rejection::of(&e).is_some_and(|r| r.kind() == RejectionKind::Invalid);
                    if missing_tag {
                        error.with_hint("pass `target` (a branch, tag or commit) to create the tag")
                    } else {
                        error
                    }
                })?;
            let notes = if input.generate_notes {
                match &plan {
                    TagPlan::Existing => release::generate_notes(ctx, resolved, tag, Locale::DEFAULT).await,
                    TagPlan::Create(sha) => release::generate_notes_at(ctx, resolved, sha, Locale::DEFAULT).await,
                }
                .map_err(|e| domain_error(&e))?
            } else {
                input.notes
            };
            let tag_created = matches!(plan, TagPlan::Create(_));
            let actor = principal.ref_actor();

            if mode == Mode::DryRun {
                if tag_created {
                    repo::check_new_tag(&resolved.remote, tag, &actor, Locale::DEFAULT)
                        .await
                        .map_err(|e| domain_error(&e))?;
                }
                let preview = ReleaseMeta {
                    tag: tag.to_string(),
                    title,
                    notes,
                    assets: Vec::new(),
                    created_at: gitquarry_wire::time::now_stamp(),
                    created_by: username.to_string(),
                    is_prerelease: input.prerelease,
                    is_draft: input.draft,
                    updated_at: None,
                };
                let created_at = preview.created_at.clone();
                let release = gate.release(preview);
                let body = gate.resource(headers, None, created_at, CreateBody { release, tag_created });
                return Ok(Json(body).into_response());
            }

            if let TagPlan::Create(sha) = &plan {
                ctx.keep_unsaved_refs(resolved).await;
                let mirror = ctx.open_mirror_read(resolved).await.map_err(|e| domain_error(&e))?;
                let created = repo::create_tag(resolved, &mirror.path, tag, sha, &actor, Locale::DEFAULT).await;
                drop(mirror);
                match created.map_err(|e| domain_error(&e))? {
                    Cas::Ok => gate.record(ctx, principal, "tag.create", tag, None).await,
                    Cas::Conflict => return Err(edit_conflict()),
                }
            }
            let cas = release::create(
                ctx,
                resolved,
                tag,
                &title,
                &notes,
                input.prerelease,
                input.draft,
                username,
                Locale::DEFAULT,
            )
            .await
            .map_err(|e| domain_error(&e))?;
            if cas == Cas::Conflict {
                return Err(ApiError::new(
                    ErrorCode::AlreadyExists,
                    gitquarry_i18n::shared::release::release_already_exists_for_tag(Locale::DEFAULT, tag),
                ));
            }
            gate.record(ctx, principal, "release.create", tag, None).await;
            release::spawn_source_archives(ctx, resolved, &gate.target.full_name, tag, username, Locale::DEFAULT);
            let mut created = release::get(resolved, tag, true, Locale::DEFAULT)
                .await
                .map_err(|e| domain_error(&e))?;
            let created_at = std::mem::take(&mut created.created_at);
            let release = gate.release(created);
            let body = gate.resource(headers, Some(tag), created_at, CreateBody { release, tag_created });
            let location = format!("{}{}", crate::api::PREFIX, gate.path(tag));
            Ok((StatusCode::CREATED, [(header::LOCATION, location)], Json(body)).into_response())
        })
        .await;
    Ok(response)
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct EditInput {
    title: Option<String>,
    /// `""` clears them.
    notes: Option<String>,
    draft: Option<bool>,
    prerelease: Option<bool>,
}

/// Passes when `if_match` is absent or names the `ETag` the release of
/// `tag` answers a `GET` with now.
///
/// # Errors
///
/// `precondition_failed` for any other tag, and whatever building the
/// current view fails with.
async fn unchanged(gate: &Gate, tag: &str, headers: &HeaderMap, if_match: &IfMatch) -> Result<(), ApiError> {
    if if_match.is_given() {
        if_match.check(&view_resource(gate, tag, headers).await?.etag()?)?;
    }
    Ok(())
}

/// `PATCH /_api/v1/repos/{uid}/releases/{tag}`: the fields given, the rest
/// left as they are; with `If-Match`, only while the release still answers
/// that `ETag`.
pub(in crate::api) async fn edit(
    State(ctx): State<Arc<AppContext>>,
    principal: ApiPrincipal,
    uid: RepoUid,
    tag: ReleaseTag,
    if_match: IfMatch,
    headers: HeaderMap,
    write: WriteRequest,
) -> Result<Response, ApiError> {
    let gate = Gate::open(&ctx, &principal, uid, Operation::Write).await?;
    let tag = tag.get()?;
    let (ctx, principal, gate, tag, headers) = (&ctx, &principal, &gate, tag.as_str(), &headers);
    let response = write
        .run(ctx, principal, |mode, body| async move {
            let input: EditInput = parse(&body)?;
            gate.target.require_unarchived()?;
            let title = input.title.as_deref().map(title).transpose()?;
            if let Some(raw) = input.notes.as_deref() {
                notes(raw)?;
            }
            let edit = ReleaseEdit {
                title: title.as_deref(),
                notes: input.notes.as_deref(),
                is_prerelease: input.prerelease,
                is_draft: input.draft,
            };
            let resolved = &gate.target.resolved;
            if mode == Mode::DryRun {
                unchanged(gate, tag, headers, &if_match).await?;
                let release = release::preview_update(resolved, tag, &edit, Locale::DEFAULT)
                    .await
                    .map_err(|e| domain_error(&e))?;
                return Ok(Json(gate.answer(headers, release)).into_response());
            }
            // `If-Match` is checked before every round, so a release that
            // changed under a lost CAS fails the precondition of a request
            // that named a version, and only one that named none re-applies
            // its fields over the change.
            for attempt in 1..=release::WRITE_ATTEMPTS {
                unchanged(gate, tag, headers, &if_match).await?;
                let (cas, release) = release::update(resolved, tag, &edit, Locale::DEFAULT)
                    .await
                    .map_err(|e| domain_error(&e))?;
                if cas == Cas::Ok {
                    gate.record(ctx, principal, "release.edit", tag, None).await;
                    return Ok(Json(gate.answer(headers, release)).into_response());
                }
                if attempt < release::WRITE_ATTEMPTS {
                    cas_retry_backoff(attempt).await;
                }
            }
            Err(edit_conflict())
        })
        .await;
    Ok(response)
}

/// `DELETE /_api/v1/repos/{uid}/releases/{tag}`: the release and every
/// asset of it, irreversibly; the tag stays. Answers with the release as it
/// was; `If-Match` as on `PATCH`.
pub(in crate::api) async fn delete(
    State(ctx): State<Arc<AppContext>>,
    principal: ApiPrincipal,
    uid: RepoUid,
    tag: ReleaseTag,
    if_match: IfMatch,
    headers: HeaderMap,
    write: WriteRequest,
) -> Result<Response, ApiError> {
    let gate = Gate::open(&ctx, &principal, uid, Operation::Write).await?;
    let tag = tag.get()?;
    let (ctx, principal, gate, tag, headers) = (&ctx, &principal, &gate, tag.as_str(), &headers);
    let response = write
        .run(ctx, principal, |mode, body| async move {
            parse::<NoFields>(&body)?;
            gate.target.require_unarchived()?;
            unchanged(gate, tag, headers, &if_match).await?;
            let resolved = &gate.target.resolved;
            let release = release::get(resolved, tag, true, Locale::DEFAULT)
                .await
                .map_err(|e| domain_error(&e))?;
            if mode == Mode::Apply {
                release::delete(resolved, tag).await.map_err(|e| domain_error(&e))?;
                gate.record(ctx, principal, "release.delete", tag, None).await;
            }
            Ok(Json(gate.answer(headers, release)).into_response())
        })
        .await;
    Ok(response)
}
