//! Choosing from the issue page what the signed-in account is told of it.

use super::questions::Write;
use crate::webui::{AppError, State_, tracker_client};
use axum::extract::{Form, State};
use axum::http::HeaderMap;
use axum::response::{IntoResponse, Redirect, Response};
use gitquarry_i18n::web::notifications as t;
use gitquarry_wire::tracker::{SetSubscriptionRequest, Subscription, TrackerErrorCode};

/// It names no account: nobody chooses for another.
#[derive(serde::Deserialize)]
pub(crate) struct SubscriptionForm {
    repo: String,
    number: u64,
    state: Subscription,
    #[serde(default)]
    csrf: String,
}

pub(crate) async fn handler_subscription_post(
    State(ctx): State_,
    headers: HeaderMap,
    Form(form): Form<SubscriptionForm>,
) -> Result<Response, AppError> {
    let write = match Write::open(&ctx, &headers, &form.repo, form.number, &form.csrf).await? {
        Ok(write) => write,
        Err(resp) => return Ok(*resp),
    };
    let request = SetSubscriptionRequest {
        username: write.actor.username.clone(),
        uid: write.actor.uid.clone(),
        state: form.state,
        dry_run: false,
    };
    let set = tracker_client::set_subscription(write.tracker, &write.repo.uid, &write.viewer, form.number, &request);
    set.await.map_err(|e| {
        let refusal = e.downcast_ref::<tracker_client::TrackerRefusal>();
        if refusal.and_then(|refusal| refusal.code) == Some(TrackerErrorCode::LimitReached) {
            let told = anyhow::anyhow!("{}", t::too_many(write.locale));
            return AppError::flash_back(&headers, &write.page, told);
        }
        tracker_client::app_error(e)
    })?;
    write
        .record(&ctx, "issue.subscription", form.number, form.state.as_str())
        .await;
    Ok(Redirect::to(&write.page).into_response())
}
