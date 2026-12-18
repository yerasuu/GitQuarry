use super::{Gate, NoFields, ReleaseBody, domain_error, edit_conflict, invalid, tag, view_url};
use crate::api::auth::ApiPrincipal;
use crate::api::error::{ApiError, ErrorCode};
use crate::api::write::{Mode, WriteRequest, parse};
use crate::app::AppContext;
use crate::auth::entities::Permission;
use crate::domain::release::{self, RejectionKind, ReleaseEdit, TagPlan};
use crate::domain::repo;
use crate::storage::Cas;
use crate::storage::remote::ReleaseMeta;
use crate::validate;
use axum::Json;
use axum::extract::rejection::PathRejection;
use axum::extract::{Path, State};
use axum::http::{StatusCode, Uri, header};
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
    release: ReleaseBody,
    /// `tag` did not exist and this request created it (in a dry run: would
    /// create it) at `target`.
    tag_created: bool,
}

/// `POST /_api/v1/releases/create/{namespace/name}`: a release of `tag`,
/// creating the tag at `target` first when the repo doesn't have it.
/// Answers `201` with the release and its view URL in `Location`. The
/// `.tar.gz` and `.zip` source archives are generated in the background,
/// as for a release made in the web UI, and show up as assets once done.
pub(in crate::api) async fn create(
    State(ctx): State<Arc<AppContext>>,
    principal: ApiPrincipal,
    path: Result<Path<String>, PathRejection>,
    write: WriteRequest,
) -> Result<Response, ApiError> {
    let gate = Gate::open(&ctx, &principal, path, Permission::Developer).await?;
    let (ctx, principal, gate) = (&ctx, &principal, &gate);
    let response = write
        .run(ctx, principal, |mode, body| async move {
            let input: CreateInput = parse(&body)?;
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

            if mode == Mode::DryRun {
                let preview = ReleaseMeta {
                    tag: tag.to_string(),
                    title,
                    notes,
                    assets: Vec::new(),
                    created_at: gitquarry_wire::time::now_stamp(),
                    created_by: username.to_string(),
                    is_prerelease: input.prerelease,
                    is_draft: input.draft,
                };
                let release = ReleaseBody::new(&gate.target.full_name, preview);
                return Ok(Json(CreateBody { release, tag_created }).into_response());
            }

            if let TagPlan::Create(sha) = &plan {
                match repo::create_tag(resolved, tag, sha, Locale::DEFAULT)
                    .await
                    .map_err(|e| ApiError::internal(&e))?
                {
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
            let created = release::get(resolved, tag, true, Locale::DEFAULT)
                .await
                .map_err(|e| domain_error(&e))?;
            Ok((
                StatusCode::CREATED,
                [(header::LOCATION, view_url(&gate.target.full_name, tag))],
                Json(CreateBody {
                    release: ReleaseBody::new(&gate.target.full_name, created),
                    tag_created,
                }),
            )
                .into_response())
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

/// `PATCH /_api/v1/releases/edit/{namespace/name}?tag=`: the fields given,
/// the rest left as they are.
pub(in crate::api) async fn edit(
    State(ctx): State<Arc<AppContext>>,
    principal: ApiPrincipal,
    path: Result<Path<String>, PathRejection>,
    uri: Uri,
    write: WriteRequest,
) -> Result<Response, ApiError> {
    let tag = tag(&uri)?;
    let gate = Gate::open(&ctx, &principal, path, Permission::Developer).await?;
    let (ctx, principal, gate, tag) = (&ctx, &principal, &gate, tag.as_str());
    let response = write
        .run(ctx, principal, |mode, body| async move {
            let input: EditInput = parse(&body)?;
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
            let release = if mode == Mode::DryRun {
                release::preview_update(resolved, tag, &edit, Locale::DEFAULT)
                    .await
                    .map_err(|e| domain_error(&e))?
            } else {
                match release::update(resolved, tag, &edit, Locale::DEFAULT)
                    .await
                    .map_err(|e| domain_error(&e))?
                {
                    (Cas::Ok, release) => {
                        gate.record(ctx, principal, "release.edit", tag, None).await;
                        release
                    }
                    (Cas::Conflict, _) => return Err(edit_conflict()),
                }
            };
            Ok(Json(ReleaseBody::new(&gate.target.full_name, release)).into_response())
        })
        .await;
    Ok(response)
}

/// `DELETE /_api/v1/releases/delete/{namespace/name}?tag=`: the release and
/// every asset of it, irreversibly; the tag stays. Answers with the
/// release as it was.
pub(in crate::api) async fn delete(
    State(ctx): State<Arc<AppContext>>,
    principal: ApiPrincipal,
    path: Result<Path<String>, PathRejection>,
    uri: Uri,
    write: WriteRequest,
) -> Result<Response, ApiError> {
    let tag = tag(&uri)?;
    let gate = Gate::open(&ctx, &principal, path, Permission::Developer).await?;
    let (ctx, principal, gate, tag) = (&ctx, &principal, &gate, tag.as_str());
    let response = write
        .run(ctx, principal, |mode, body| async move {
            parse::<NoFields>(&body)?;
            let resolved = &gate.target.resolved;
            let release = release::get(resolved, tag, true, Locale::DEFAULT)
                .await
                .map_err(|e| domain_error(&e))?;
            if mode == Mode::Apply {
                release::delete(resolved, tag)
                    .await
                    .map_err(|e| ApiError::internal(&e))?;
                gate.record(ctx, principal, "release.delete", tag, None).await;
            }
            Ok(Json(ReleaseBody::new(&gate.target.full_name, release)).into_response())
        })
        .await;
    Ok(response)
}
