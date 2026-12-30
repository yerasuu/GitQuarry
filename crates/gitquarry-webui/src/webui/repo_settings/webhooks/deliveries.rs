//! A webhook's deliveries page (#368), `?view=settings_webhooks&deliveries=<id>`:
//! the newest [`KEEP_DELIVERIES`] from `webhooks::delivery::list_deliveries`,
//! and a redeliver button on each finished one. It renders only what a
//! [`DeliverySummary`] carries, so no body, signature, secret or response
//! can reach the page; a failure is a translated code, never text a
//! receiver or a resolver wrote.

use super::{FlashOutcome, FormChrome, RepoConfForm, event_label, status_cell};
use crate::auth::web::reauth;
use crate::webui::PreEscaped;
use crate::webui::{AppError, repo_link, settings_section};
use axum::http::HeaderMap;
use gitquarry_core::app::{AppContext, ResolvedRepo};
use gitquarry_core::domain::webhook::WebhookError;
use gitquarry_core::storage::uid::Uid;
use gitquarry_core::webhooks::delivery::{
    self, DeliveryFailure, DeliveryId, DeliveryStatus, DeliverySummary, KEEP_DELIVERIES, RedeliverError,
};
use gitquarry_core::webhooks::{Webhook, WebhookId};
use gitquarry_i18n::Locale;
use gitquarry_i18n::web::webhooks as t;
use gitquarry_wire::time::format_unix_secs;
use gitquarry_wire::without_contents;
use maud::{Html, html};

/// One webhook's newest deliveries, for the page that shows them.
pub(crate) struct DeliveryLog {
    pub(super) webhook_id: WebhookId,
    deliveries: Vec<DeliverySummary>,
}

impl DeliveryLog {
    /// The page that lists it.
    pub(in super::super) fn url(&self, repo_name: &str) -> String {
        url(repo_name, &self.webhook_id)
    }
}

/// The log of the webhook `raw_id` names; `None` when that isn't a webhook
/// of this repo, which a GET answers as not found.
///
/// # Errors
///
/// A storage failure.
pub(crate) async fn fetch_delivery_log(
    ctx: &AppContext,
    repo_uid: &Uid,
    raw_id: &str,
) -> Result<Option<DeliveryLog>, AppError> {
    let Ok(webhook_id) = raw_id.parse::<WebhookId>() else {
        return Ok(None);
    };
    match delivery::list_deliveries(ctx, repo_uid, &webhook_id, KEEP_DELIVERIES).await {
        Ok(deliveries) => Ok(Some(DeliveryLog { webhook_id, deliveries })),
        Err(WebhookError::NotFound) => Ok(None),
        Err(WebhookError::Storage(e)) => Err(e.into()),
        // Listing reads and never validates, so nothing else is expected;
        // `WebhookError` is non-exhaustive.
        Err(other) => Err(anyhow::Error::new(other).into()),
    }
}

pub(super) fn url(repo_name: &str, id: &WebhookId) -> String {
    format!("{}&deliveries={id}", repo_link(repo_name, "settings_webhooks", ""))
}

/// Queues a finished delivery again through `webhooks::delivery::redeliver`
/// and audits it by webhook and delivery id. Every refusal is a flash: the
/// engine's own messages are English, so each is translated here. Whoever does
/// it confirms who they are.
pub(in super::super) async fn redeliver(
    ctx: &AppContext,
    headers: &HeaderMap,
    resolved: &ResolvedRepo,
    name: &str,
    form: &RepoConfForm,
    actor: &str,
    locale: Locale,
) -> Result<FlashOutcome, AppError> {
    let Ok(webhook_id) = form.webhook_id.parse::<WebhookId>() else {
        return Ok(FlashOutcome::Invalid(t::unknown_webhook(locale)));
    };
    let Ok(delivery_id) = form.delivery_id.parse::<DeliveryId>() else {
        return Ok(FlashOutcome::Invalid(t::unknown_delivery(locale)));
    };
    let confirmed = match reauth::confirm_access_change(ctx, headers, &form.reauth, locale).await {
        Ok(confirmed) => confirmed,
        Err(message) => return Ok(FlashOutcome::Invalid(message)),
    };
    let queue = delivery::redeliver(ctx, &resolved.uid, &webhook_id, &delivery_id);
    let queued = ctx.while_allowed(resolved.remote.write_guard(), queue).await?;
    // The other refusals may come once the webhook was marked as redelivered.
    let refused = matches!(
        queued,
        Err(RedeliverError::RateLimited { .. } | RedeliverError::WebhookNotFound)
    );
    confirmed.give_back_if(ctx, refused).await;
    let message = match queued {
        Ok(_) => {
            gitquarry_core::storage::audit::record(
                ctx.backend().as_ref(),
                &ctx.cipher,
                actor,
                "webhook.redeliver",
                name,
                Some(format!("id={webhook_id} delivery={delivery_id}")),
            )
            .await;
            return Ok(FlashOutcome::Ok(t::redelivery_queued(locale)));
        }
        Err(RedeliverError::RateLimited { retry_after }) => {
            let secs = retry_after.as_secs() + u64::from(retry_after.subsec_nanos() > 0);
            t::redelivery_rate_limited(locale, secs.max(1))
        }
        Err(RedeliverError::Pending) => t::redelivery_pending(locale),
        Err(RedeliverError::WebhookNotFound) => t::unknown_webhook(locale),
        Err(RedeliverError::DeliveryNotFound) => t::unknown_delivery(locale),
        Err(RedeliverError::Conflict) => t::redelivery_failed(locale),
        Err(RedeliverError::Storage(e)) => {
            tracing::warn!(target: "gitquarry::webui::webhooks", repo = name, webhook = %webhook_id,
                delivery = %delivery_id, error = %without_contents(&e), "couldn't queue a webhook redelivery");
            t::redelivery_failed(locale)
        }
        // `RedeliverError` is non-exhaustive; nothing was queued either way.
        Err(other) => {
            tracing::warn!(target: "gitquarry::webui::webhooks", repo = name, webhook = %webhook_id,
                delivery = %delivery_id, error = %other, "webhook redelivery refused");
            t::redelivery_failed(locale)
        }
    };
    Ok(FlashOutcome::Invalid(message))
}

fn status_label(status: DeliveryStatus, locale: Locale) -> String {
    match status {
        DeliveryStatus::Pending => t::delivery_pending(locale),
        DeliveryStatus::Succeeded => t::delivery_succeeded(locale),
        DeliveryStatus::Failed => t::delivery_failed(locale),
    }
}

fn failure_text(failure: DeliveryFailure, locale: Locale) -> String {
    match failure {
        DeliveryFailure::DestinationRefused => t::failure_destination_refused(locale),
        DeliveryFailure::Dns => t::failure_dns(locale),
        DeliveryFailure::Connect => t::failure_connect(locale),
        DeliveryFailure::Timeout => t::failure_timeout(locale),
        DeliveryFailure::Redirect => t::failure_redirect(locale),
        DeliveryFailure::HttpStatus => t::failure_http_status(locale),
        DeliveryFailure::Request => t::failure_request(locale),
        DeliveryFailure::WebhookInactive => t::failure_webhook_inactive(locale),
        DeliveryFailure::EventUnsubscribed => t::failure_event_unsubscribed(locale),
        // `DeliveryFailure` is non-exhaustive; a new code still shows, untranslated.
        other => other.as_str().to_owned(),
    }
}

/// The tail of the id: its head is the creation time, shared by every
/// delivery made in the same moment.
fn short_id(id: &DeliveryId) -> &str {
    let id = id.as_str();
    &id[id.len().saturating_sub(8)..]
}

fn time_cell(secs: u64) -> Html {
    let stamp = format_unix_secs(secs);
    html! { time datetime=(stamp) { (stamp) } }
}

pub(super) fn render(repo_name: &str, hook: &Webhook, log: &DeliveryLog, forms: FormChrome<'_>) -> Html {
    let FormChrome { csrf, confirm, locale } = forms;
    let action = repo_link(repo_name, "settings", "").to_string();
    let prose = t::deliveries_prose(locale, KEEP_DELIVERIES);
    html! {
        (settings_section(&t::deliveries_heading(locale, hook.host()), Some(&prose), html! {
            p {
                a href=(repo_link(repo_name, "settings_webhooks", "")) { (t::back_to_webhooks(locale)) }
            }
            p { code { (hook.host()) } " " (status_cell(hook, locale)) }
            table class="list" {
                tr {
                    th { (t::column_time(locale)) }
                    th { (t::column_event(locale)) }
                    th { (t::column_status(locale)) }
                    th { (t::column_attempts(locale)) }
                    th { (t::column_http_status(locale)) }
                    th { (t::column_duration(locale)) }
                    th { (t::column_error(locale)) }
                    th { (t::column_next_attempt(locale)) }
                    th { (t::column_delivery_id(locale)) }
                    th {}
                }
                @if log.deliveries.is_empty() {
                    tr { td colspan="10" { em { (t::deliveries_none(locale)) } } }
                }
                @for d in &log.deliveries {
                    tr class="webhook-delivery" {
                        td { (time_cell(d.created_at)) }
                        td {
                            (event_label(d.event, locale))
                            @if d.redelivery { " " span class="badge" { (t::redelivery_marker(locale)) } }
                        }
                        td { span class="badge" { (status_label(d.status, locale)) } }
                        td { (d.attempts) }
                        td { @if let Some(code) = d.last_status_code { (code) } }
                        td { @if let Some(ms) = d.last_duration_ms { (t::duration_ms(locale, ms)) } }
                        td { @if let Some(failure) = d.last_error { (failure_text(failure, locale)) } }
                        td { @if d.status == DeliveryStatus::Pending { (time_cell(d.next_attempt_at)) } }
                        td { code title=(d.id) { (short_id(&d.id)) } }
                        td {
                            @if d.status != DeliveryStatus::Pending {
                                form method="post" action=(&action) class="inline-form" data-async data-async-target="#repo-settings-body" {
                                    (PreEscaped(csrf))
                                    input type="hidden" name="conf_action" value="redeliver_webhook";
                                    input type="hidden" name="webhook_id" value=(log.webhook_id);
                                    input type="hidden" name="delivery_id" value=(d.id);
                                    (confirm.inline(locale))
                                    button type="submit" { (t::redeliver_button(locale)) }
                                }
                            }
                        }
                    }
                }
            }
        }))
    }
}
