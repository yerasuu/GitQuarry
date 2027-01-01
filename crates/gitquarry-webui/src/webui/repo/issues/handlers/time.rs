//! Logging, editing and deleting time from the issue page. Who may do which is
//! the tracker's to say, by the account's uid; the audit entries are those the
//! API writes.

use super::questions::Write;
use crate::webui::{AppError, State_, tracker_client};
use axum::extract::{Form, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Redirect, Response};
use gitquarry_core::validate::normalize_newlines;
use gitquarry_i18n::web::repo::issues::duration;
use gitquarry_i18n::web::repo::time as t;
use gitquarry_wire::tracker::{
    DeleteTimeRequest, EditTimeRequest, LogTimeRequest, MAX_ISSUE_TIME_ENTRIES, MAX_TIME_ENTRY_MINUTES,
    MAX_TIME_NOTE_BYTES, TrackerErrorCode, parse_duration,
};

#[derive(serde::Deserialize)]
pub(crate) struct LogForm {
    repo: String,
    number: u64,
    #[serde(default)]
    duration: String,
    #[serde(default)]
    day: String,
    #[serde(default)]
    note: String,
    #[serde(default)]
    csrf: String,
}

/// An entry of an issue, as the forms that change one name it.
#[derive(serde::Deserialize)]
pub(crate) struct EntryForm {
    repo: String,
    number: u64,
    time_id: String,
    #[serde(default)]
    duration: String,
    #[serde(default)]
    day: String,
    #[serde(default)]
    note: String,
    #[serde(default)]
    csrf: String,
}

impl Write<'_> {
    /// The minutes of a typed duration, or why an entry can't hold it.
    fn minutes(&self, typed: &str) -> Result<u32, anyhow::Error> {
        let minutes =
            parse_duration(typed).ok_or_else(|| anyhow::anyhow!("{}", t::bad_duration(self.locale, typed)))?;
        if !(1..=MAX_TIME_ENTRY_MINUTES).contains(&minutes) {
            let max = duration(u64::from(MAX_TIME_ENTRY_MINUTES));
            anyhow::bail!("{}", t::entry_out_of_range(self.locale, &max));
        }
        Ok(minutes)
    }

    /// As [`Write::refused`] does for a question.
    fn time_refused(&self, headers: &HeaderMap, e: anyhow::Error) -> AppError {
        let refusal = e.downcast_ref::<tracker_client::TrackerRefusal>();
        let told = match refusal.map(|refusal| (refusal.status, refusal.code)) {
            Some((StatusCode::BAD_REQUEST, _)) => Some(t::refused_entry(self.locale, MAX_TIME_NOTE_BYTES)),
            Some((StatusCode::CONFLICT, Some(TrackerErrorCode::EditConflict))) => Some(t::entry_changed(self.locale)),
            Some((StatusCode::CONFLICT, Some(TrackerErrorCode::LimitReached))) => {
                Some(t::too_many(self.locale, MAX_ISSUE_TIME_ENTRIES))
            }
            _ => None,
        };
        match told {
            Some(told) => AppError::flash_back(headers, &self.page, anyhow::anyhow!("{told}")),
            None => tracker_client::app_error(e),
        }
    }
}

/// A cut note must not come back as if it were the whole of it, so one too long for
/// the cookie isn't kept.
fn keeping(e: AppError, headers: &HeaderMap, names: [&str; 3], values: [&str; 3]) -> AppError {
    let [duration, day, note] = names;
    let mut fields = vec![(duration, values[0]), (day, values[1])];
    if values[2].chars().count() <= 256 {
        fields.push((note, values[2]));
    }
    e.keeping(headers, &fields)
}

fn entry_id(id: &str) -> Result<&str, AppError> {
    crate::validate::validate_comment_id(id).map_err(AppError::bad_request)?;
    Ok(id)
}

pub(crate) async fn handler_time_log_post(
    State(ctx): State_,
    headers: HeaderMap,
    Form(form): Form<LogForm>,
) -> Result<Response, AppError> {
    let write = match Write::open(&ctx, &headers, &form.repo, form.number, &form.csrf).await? {
        Ok(write) => write,
        Err(resp) => return Ok(*resp),
    };
    let typed = |e: AppError| {
        let names = ["time_duration", "time_day", "time_note"];
        keeping(e, &headers, names, [&form.duration, &form.day, &form.note])
    };
    let request = LogTimeRequest {
        actor: write.actor.clone(),
        minutes: write
            .minutes(&form.duration)
            .map_err(|e| typed(AppError::flash_back(&headers, &write.page, e)))?,
        day: form.day.clone(),
        note: normalize_newlines(&form.note).into_owned(),
        dry_run: false,
    };
    let entry = tracker_client::log_time(
        &ctx,
        write.tracker,
        &write.repo.uid,
        &write.viewer,
        form.number,
        &request,
    )
    .await
    .map_err(|e| typed(write.time_refused(&headers, e)))?;
    let detail = format!("time {}", entry.id);
    write.record(&ctx, "issue.time.log", form.number, &detail).await;
    Ok(Redirect::to(&format!("{}#sidebar-time", write.page)).into_response())
}

pub(crate) async fn handler_time_edit_post(
    State(ctx): State_,
    headers: HeaderMap,
    Form(form): Form<EntryForm>,
) -> Result<Response, AppError> {
    let write = match Write::open(&ctx, &headers, &form.repo, form.number, &form.csrf).await? {
        Ok(write) => write,
        Err(resp) => return Ok(*resp),
    };
    let id = entry_id(&form.time_id)?;
    let names = [format!("time_{id}"), format!("day_{id}"), format!("note_{id}")];
    let typed = |e: AppError| {
        let names = [&*names[0], &*names[1], &*names[2]];
        keeping(e, &headers, names, [&form.duration, &form.day, &form.note])
    };
    let request = EditTimeRequest {
        actor: write.actor.clone(),
        minutes: Some(
            write
                .minutes(&form.duration)
                .map_err(|e| typed(AppError::flash_back(&headers, &write.page, e)))?,
        ),
        day: Some(form.day.clone()),
        note: Some(normalize_newlines(&form.note).into_owned()),
        dry_run: false,
    };
    let at = (form.number, id);
    tracker_client::edit_time(write.tracker, &write.repo.uid, &write.viewer, at, &request)
        .await
        .map_err(|e| typed(write.time_refused(&headers, e)))?;
    write
        .record(&ctx, "issue.time.edit", form.number, &format!("time {id}"))
        .await;
    Ok(Redirect::to(&format!("{}#sidebar-time", write.page)).into_response())
}

pub(crate) async fn handler_time_delete_post(
    State(ctx): State_,
    headers: HeaderMap,
    Form(form): Form<EntryForm>,
) -> Result<Response, AppError> {
    let write = match Write::open(&ctx, &headers, &form.repo, form.number, &form.csrf).await? {
        Ok(write) => write,
        Err(resp) => return Ok(*resp),
    };
    let id = entry_id(&form.time_id)?;
    let request = DeleteTimeRequest {
        actor: write.actor.clone(),
        dry_run: false,
    };
    let at = (form.number, id);
    let entry = tracker_client::delete_time(write.tracker, &write.repo.uid, &write.viewer, at, &request)
        .await
        .map_err(|e| write.time_refused(&headers, e))?;
    // By uid too: the name may pass to another account.
    let detail = format!("time {id} of {} ({})", entry.person.username, entry.person.uid);
    write.record(&ctx, "issue.time.delete", form.number, &detail).await;
    Ok(Redirect::to(&format!("{}#sidebar-time", write.page)).into_response())
}
