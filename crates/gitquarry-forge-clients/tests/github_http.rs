//! The shared HTTP layer as GitHub's adapter drives it (kb #512): rate
//! limits, write pacing and conditional GETs, against `FakeGitHub` where it
//! has the knob and a small inline router where it doesn't.

use axum::http::{HeaderMap, HeaderValue, StatusCode};
use axum::response::IntoResponse;
use gitquarry_forge_clients::github::GitHubForge;
use gitquarry_forge_clients::{Conditional, ForgeApi, ForgeError, MrPatch, NewRemoteMr, Pacing, next_link};
use gitquarry_test_support::fake_github::FakeGitHub;
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

fn quick_pacing() -> Pacing {
    Pacing {
        min_write_gap: Duration::ZERO,
        max_attempts: 4,
        max_inline_wait: Duration::from_secs(5),
    }
}

async fn serve(app: axum::Router) -> String {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    format!("http://{addr}/acme/demo")
}

fn pr_json() -> serde_json::Value {
    serde_json::json!({
        "number": 7, "title": "t", "body": "b", "state": "open", "merged": false,
        "user": {"login": "alice"}, "head": {"ref": "feature"}, "base": {"ref": "main"},
        "created_at": "2024-01-01T00:00:00Z", "updated_at": "2024-01-02T00:00:00Z",
    })
}

#[tokio::test]
async fn a_429_with_retry_after_is_waited_out_and_retried() {
    let fake = FakeGitHub::start("acme", "demo").await;
    let forge = GitHubForge::with_pacing(&fake.repo_url("acme", "demo"), &fake.token, quick_pacing()).unwrap();
    fake.limit_next(1);

    let started = Instant::now();
    // The fake has no `/pulls` route, so the retried GET ends in a 404:
    // `Ok(None)` proves the 429 was not what the caller got.
    assert!(forge.get_merge_request(7).await.unwrap().is_none());

    assert!(
        started.elapsed() >= Duration::from_secs(1),
        "retry-after was not honoured"
    );
    let gets = fake
        .requests()
        .into_iter()
        .filter(|r| r.method == "GET" && r.path == "/api/v3/repos/acme/demo/pulls/7")
        .count();
    assert_eq!(gets, 2);
}

#[tokio::test]
async fn an_exhausted_quota_resetting_later_comes_back_without_sleeping() {
    let reset = SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_secs() + 7200;
    let hits = Arc::new(Mutex::new(0u32));
    let app = {
        let hits = hits.clone();
        axum::Router::new().fallback(move || async move {
            *hits.lock().unwrap() += 1;
            let mut headers = HeaderMap::new();
            headers.insert("x-ratelimit-remaining", HeaderValue::from_static("0"));
            headers.insert("x-ratelimit-reset", HeaderValue::from(reset));
            (StatusCode::FORBIDDEN, headers, "API rate limit exceeded").into_response()
        })
    };
    let url = serve(app).await;
    let forge = GitHubForge::with_pacing(&url, "tok", quick_pacing()).unwrap();

    let started = Instant::now();
    let err = forge.get_merge_request(7).await.unwrap_err();

    assert!(started.elapsed() < Duration::from_secs(5));
    match err.downcast_ref::<ForgeError>() {
        Some(ForgeError::RateLimited { until }) => {
            let at = until.duration_since(UNIX_EPOCH).unwrap().as_secs();
            assert!(
                at + 5 >= reset && at <= reset + 5,
                "until {at} is not the reset {reset}"
            );
        }
        other => panic!("expected RateLimited, got {other:?}"),
    }
    assert_eq!(*hits.lock().unwrap(), 1);
}

#[tokio::test]
async fn a_forbidden_with_an_exhausted_quota_is_reported_without_sleeping() {
    let fake = FakeGitHub::start("acme", "demo").await;
    let forge = GitHubForge::new(&fake.repo_url("acme", "demo"), &fake.token).unwrap();
    fake.forbid(true);

    let started = Instant::now();
    let err = forge.get_merge_request(7).await.unwrap_err();

    assert!(started.elapsed() < Duration::from_secs(5));
    // The fake's staged 403 carries remaining=0 and a reset an hour ahead,
    // which is longer than the inline wait, so it must surface as RateLimited.
    assert!(matches!(
        err.downcast_ref::<ForgeError>(),
        Some(ForgeError::RateLimited { .. })
    ));
    assert_eq!(fake.requests().len(), 1);
}

#[tokio::test]
async fn a_conditional_get_sends_the_etag_and_gets_not_modified() {
    let seen = Arc::new(Mutex::new(Vec::<Option<String>>::new()));
    let app = {
        let seen = seen.clone();
        axum::Router::new().route(
            "/api/v3/repos/acme/demo/pulls/7",
            axum::routing::get(move |headers: HeaderMap| async move {
                let tag = headers
                    .get("if-none-match")
                    .and_then(|v| v.to_str().ok())
                    .map(str::to_string);
                seen.lock().unwrap().push(tag.clone());
                if tag.as_deref() == Some("\"v1\"") {
                    return StatusCode::NOT_MODIFIED.into_response();
                }
                ([("etag", "\"v1\"")], axum::Json(pr_json())).into_response()
            }),
        )
    };
    let url = serve(app).await;
    let forge = GitHubForge::with_pacing(&url, "tok", quick_pacing()).unwrap();

    let Conditional::Fresh { value, etag } = forge.get_merge_request_if_changed(7, None).await.unwrap() else {
        panic!("first fetch had nothing to be conditional on");
    };
    assert_eq!(value.number, 7);
    assert_eq!(etag.as_deref(), Some("\"v1\""));

    let again = forge.get_merge_request_if_changed(7, etag.as_deref()).await.unwrap();
    assert!(matches!(again, Conditional::NotModified));
    assert_eq!(*seen.lock().unwrap(), vec![None, Some("\"v1\"".to_string())]);
}

#[tokio::test]
async fn writes_are_spaced_by_the_minimum_gap() {
    let fake = FakeGitHub::start("acme", "demo").await;
    let gap = Duration::from_millis(400);
    let pacing = Pacing {
        min_write_gap: gap,
        ..quick_pacing()
    };
    let forge = GitHubForge::with_pacing(&fake.repo_url("acme", "demo"), &fake.token, pacing).unwrap();
    let patch = || MrPatch {
        title: Some("renamed".to_string()),
        ..MrPatch::default()
    };

    let started = Instant::now();
    // Both answer 404 (the fake serves no `/pulls`); the gap applies to
    // whatever the forge answered.
    assert!(forge.update_merge_request(7, patch()).await.is_err());
    assert!(forge.update_merge_request(7, patch()).await.is_err());

    assert!(
        started.elapsed() >= gap,
        "second PATCH went out {:?} after start",
        started.elapsed()
    );
    let patches = fake.requests().into_iter().filter(|r| r.method == "PATCH").count();
    assert_eq!(patches, 2);
}

#[test]
fn next_link_picks_the_next_relation() {
    let mut headers = reqwest::header::HeaderMap::new();
    headers.insert(
        reqwest::header::LINK,
        reqwest::header::HeaderValue::from_static(
            "<https://api.github.com/x?page=1>; rel=\"prev\", <https://api.github.com/x?page=3>; rel=\"next\"",
        ),
    );
    assert_eq!(next_link(&headers).as_deref(), Some("https://api.github.com/x?page=3"));
    assert_eq!(next_link(&reqwest::header::HeaderMap::new()), None);
}

#[tokio::test]
async fn a_json_answer_past_the_cap_is_refused() {
    let app = axum::Router::new().fallback(|| async {
        // No content-length is known up front for a streamed body.
        let chunks = (0..20).map(|_| Ok::<_, std::convert::Infallible>(vec![b' '; 1024 * 1024]));
        axum::body::Body::from_stream(futures::stream::iter(chunks))
    });
    let url = serve(app).await;
    let forge = GitHubForge::with_pacing(&url, "tok", quick_pacing()).unwrap();

    let err = forge.get_merge_request(7).await.unwrap_err();

    assert!(err.to_string().contains("more than"), "{err:#}");
}

#[tokio::test]
async fn an_error_body_is_cut_to_a_bounded_message() {
    let app = axum::Router::new().fallback(|| async { (StatusCode::NOT_FOUND, "x".repeat(1024 * 1024)) });
    let url = serve(app).await;
    let forge = GitHubForge::with_pacing(&url, "tok", quick_pacing()).unwrap();

    let err = forge.accept_merge_request(7).await.unwrap_err();

    let msg = err.to_string();
    assert!(msg.len() < 70 * 1024, "message of {} bytes", msg.len());
}

#[tokio::test]
async fn waits_of_one_request_share_a_single_budget() {
    let hits = Arc::new(Mutex::new(0u32));
    let app = {
        let hits = hits.clone();
        axum::Router::new().fallback(move || async move {
            *hits.lock().unwrap() += 1;
            let mut headers = HeaderMap::new();
            headers.insert("retry-after", HeaderValue::from_static("2"));
            (StatusCode::TOO_MANY_REQUESTS, headers, "slow down").into_response()
        })
    };
    let url = serve(app).await;
    let pacing = Pacing {
        max_inline_wait: Duration::from_secs(3),
        ..quick_pacing()
    };
    let forge = GitHubForge::with_pacing(&url, "tok", pacing).unwrap();

    let started = Instant::now();
    let err = forge.get_merge_request(7).await.unwrap_err();

    // One 2 s wait fits the 3 s budget, a second would make 4 s.
    assert!(matches!(
        err.downcast_ref::<ForgeError>(),
        Some(ForgeError::RateLimited { .. })
    ));
    assert_eq!(*hits.lock().unwrap(), 2);
    assert!(started.elapsed() < Duration::from_secs(4));
}

#[tokio::test]
async fn a_merge_put_is_not_repeated_after_a_server_error() {
    let hits = Arc::new(Mutex::new(0u32));
    let app = {
        let hits = hits.clone();
        axum::Router::new().fallback(move || async move {
            *hits.lock().unwrap() += 1;
            StatusCode::BAD_GATEWAY
        })
    };
    let url = serve(app).await;
    let forge = GitHubForge::with_pacing(&url, "tok", quick_pacing()).unwrap();

    let err = forge.accept_merge_request(7).await.unwrap_err();

    assert!(matches!(
        err.downcast_ref::<ForgeError>(),
        Some(ForgeError::Status { status: 502, .. })
    ));
    assert_eq!(*hits.lock().unwrap(), 1);
}

/// Lists MRs against a forge whose every page says the next one is
/// `<own host><path>`; returns the number of requests it took and the result.
async fn list_following(path: &'static str) -> (u32, anyhow::Result<usize>) {
    let hits = Arc::new(Mutex::new(0u32));
    let app = {
        let hits = hits.clone();
        axum::Router::new().fallback(move |req_headers: HeaderMap| async move {
            let n = {
                let mut hits = hits.lock().unwrap();
                *hits += 1;
                *hits
            };
            let host = req_headers.get("host").unwrap().to_str().unwrap().to_string();
            let mut headers = HeaderMap::new();
            if n == 1 {
                let link = format!("<http://{host}{path}>; rel=\"next\"");
                headers.insert("link", HeaderValue::from_str(&link).unwrap());
            }
            (headers, "[]").into_response()
        })
    };
    let url = serve(app).await;
    let forge = GitHubForge::with_pacing(&url, "tok", quick_pacing()).unwrap();
    let result = forge.list_merge_requests(None).await.map(|mrs| mrs.len());
    let hits = *hits.lock().unwrap();
    (hits, result)
}

#[tokio::test]
async fn a_next_link_inside_the_api_base_is_followed() {
    let (hits, result) = list_following("/api/v3/repos/acme/demo/pulls?page=2").await;
    assert!(result.is_ok());
    assert_eq!(hits, 2);
}

#[tokio::test]
async fn a_next_link_climbing_out_of_the_api_base_is_refused() {
    let (hits, result) = list_following("/api/v3/../admin").await;
    assert!(result.unwrap_err().to_string().contains("leaves"));
    assert_eq!(hits, 1);
}

/// A router whose first `failures` answers are `failing` and the rest a PR,
/// with the number of requests it got.
async fn failing_first(failures: u32, failing: fn() -> axum::response::Response) -> (String, Arc<AtomicU32>) {
    let hits = Arc::new(AtomicU32::new(0));
    let app = {
        let hits = hits.clone();
        axum::Router::new().fallback(move || async move {
            if hits.fetch_add(1, Ordering::SeqCst) < failures {
                failing()
            } else {
                axum::Json(pr_json()).into_response()
            }
        })
    };
    (serve(app).await, hits)
}

#[tokio::test]
async fn a_quota_whose_reset_is_already_past_is_not_retried_at_once() {
    // A reset behind this machine's clock is what a few seconds of skew
    // against the forge look like while the quota is still exhausted.
    let (url, hits) = failing_first(1, || {
        let reset = SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_secs() - 30;
        let mut headers = HeaderMap::new();
        headers.insert("x-ratelimit-remaining", HeaderValue::from_static("0"));
        headers.insert("x-ratelimit-reset", HeaderValue::from(reset));
        (StatusCode::FORBIDDEN, headers, "API rate limit exceeded").into_response()
    })
    .await;
    let forge = GitHubForge::with_pacing(&url, "tok", quick_pacing()).unwrap();

    let started = Instant::now();
    assert!(forge.get_merge_request(7).await.unwrap().is_some());

    assert!(
        started.elapsed() >= Duration::from_secs(1),
        "the limited request was repeated after {:?}",
        started.elapsed()
    );
    assert_eq!(hits.load(Ordering::SeqCst), 2);
}

#[tokio::test]
async fn a_get_is_retried_through_server_errors_with_a_growing_wait() {
    let (url, hits) = failing_first(2, || StatusCode::BAD_GATEWAY.into_response()).await;
    let forge = GitHubForge::with_pacing(&url, "tok", quick_pacing()).unwrap();

    let started = Instant::now();
    assert!(forge.get_merge_request(7).await.unwrap().is_some());

    // 1 s after the first failure, 2 s after the second.
    assert!(started.elapsed() >= Duration::from_secs(3), "{:?}", started.elapsed());
    assert_eq!(hits.load(Ordering::SeqCst), 3);
}

#[tokio::test]
async fn a_failing_get_stops_at_the_attempt_cap() {
    let (url, hits) = failing_first(u32::MAX, || StatusCode::BAD_GATEWAY.into_response()).await;
    let pacing = Pacing {
        max_attempts: 2,
        ..quick_pacing()
    };
    let forge = GitHubForge::with_pacing(&url, "tok", pacing).unwrap();

    let err = forge.get_merge_request(7).await.unwrap_err();

    assert!(matches!(
        err.downcast_ref::<ForgeError>(),
        Some(ForgeError::Status { status: 502, .. })
    ));
    assert_eq!(hits.load(Ordering::SeqCst), 2);
}

fn new_mr() -> NewRemoteMr {
    NewRemoteMr {
        title: "t".into(),
        body: "b".into(),
        head: "feature".into(),
        base: "main".into(),
    }
}

#[tokio::test]
async fn a_post_is_not_repeated_after_a_server_error() {
    let (url, hits) = failing_first(u32::MAX, || StatusCode::BAD_GATEWAY.into_response()).await;
    let forge = GitHubForge::with_pacing(&url, "tok", quick_pacing()).unwrap();

    let err = forge.create_merge_request(new_mr()).await.unwrap_err();

    assert!(matches!(
        err.downcast_ref::<ForgeError>(),
        Some(ForgeError::Status { status: 502, .. })
    ));
    assert_eq!(hits.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn a_post_whose_answer_is_lost_is_not_repeated() {
    use tokio::io::AsyncReadExt;

    // Reads the request and hangs up without answering: the forge may have
    // created the PR, so sending it again could create a second one.
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let accepted = Arc::new(AtomicU32::new(0));
    {
        let accepted = accepted.clone();
        tokio::spawn(async move {
            loop {
                let (mut socket, _) = listener.accept().await.unwrap();
                accepted.fetch_add(1, Ordering::SeqCst);
                let mut seen = Vec::new();
                let mut buf = [0u8; 4096];
                while !seen.ends_with(b"}") {
                    match socket.read(&mut buf).await {
                        Ok(n) if n > 0 => seen.extend_from_slice(&buf[..n]),
                        _ => break,
                    }
                }
            }
        });
    }
    let forge = GitHubForge::with_pacing(&format!("http://{addr}/acme/demo"), "tok", quick_pacing()).unwrap();

    let err = forge.create_merge_request(new_mr()).await.unwrap_err();

    assert!(matches!(
        err.downcast_ref::<ForgeError>(),
        Some(ForgeError::Transport(_))
    ));
    assert_eq!(accepted.load(Ordering::SeqCst), 1);
}

/// A repository URL whose forge takes 100 ms per answer, and the most
/// requests it was ever answering at once.
async fn slow_forge() -> (String, Arc<AtomicU32>) {
    let in_flight = Arc::new(AtomicU32::new(0));
    let most = Arc::new(AtomicU32::new(0));
    let app = {
        let most = most.clone();
        axum::Router::new().fallback(move || async move {
            most.fetch_max(in_flight.fetch_add(1, Ordering::SeqCst) + 1, Ordering::SeqCst);
            tokio::time::sleep(Duration::from_millis(100)).await;
            in_flight.fetch_sub(1, Ordering::SeqCst);
            axum::Json(pr_json())
        })
    };
    (serve(app).await, most)
}

#[tokio::test]
async fn reads_of_one_client_go_out_one_at_a_time() {
    let (url, most) = slow_forge().await;
    let forge = GitHubForge::with_pacing(&url, "tok", quick_pacing()).unwrap();

    let answers = futures::join!(
        forge.get_merge_request(7),
        forge.get_merge_request(7),
        forge.get_merge_request(7)
    );

    assert!(answers.0.is_ok() && answers.1.is_ok() && answers.2.is_ok());
    assert_eq!(most.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn clients_that_share_a_token_ask_one_at_a_time() {
    let (url, most) = slow_forge().await;
    let one = GitHubForge::with_pacing(&url, "tok", quick_pacing()).unwrap();
    let other = GitHubForge::with_pacing(&url.replace("demo", "other"), "tok", quick_pacing()).unwrap();

    let answers = futures::join!(one.get_merge_request(7), other.get_merge_request(7));

    assert!(answers.0.is_ok() && answers.1.is_ok());
    assert_eq!(most.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn clients_with_their_own_tokens_do_not_wait_for_each_other() {
    let (url, most) = slow_forge().await;
    let one = GitHubForge::with_pacing(&url, "tok", quick_pacing()).unwrap();
    let other = GitHubForge::with_pacing(&url, "another", quick_pacing()).unwrap();

    let answers = futures::join!(one.get_merge_request(7), other.get_merge_request(7));

    assert!(answers.0.is_ok() && answers.1.is_ok());
    assert_eq!(most.load(Ordering::SeqCst), 2);
}

fn unavailable_for(retry_after: &'static str) -> axum::response::Response {
    (StatusCode::SERVICE_UNAVAILABLE, [("retry-after", retry_after)]).into_response()
}

#[tokio::test]
async fn a_server_error_that_names_a_wait_is_not_retried_before_it() {
    let (url, hits) = failing_first(1, || unavailable_for("3")).await;
    let forge = GitHubForge::with_pacing(&url, "tok", quick_pacing()).unwrap();

    let started = Instant::now();
    assert!(forge.get_merge_request(7).await.unwrap().is_some());

    assert!(started.elapsed() >= Duration::from_secs(3), "{:?}", started.elapsed());
    assert_eq!(hits.load(Ordering::SeqCst), 2);
}

#[tokio::test]
async fn a_server_error_that_names_a_wait_over_the_budget_is_not_retried() {
    let (url, hits) = failing_first(u32::MAX, || unavailable_for("3600")).await;
    let forge = GitHubForge::with_pacing(&url, "tok", quick_pacing()).unwrap();

    let err = forge.get_merge_request(7).await.unwrap_err();

    let Some(ForgeError::RateLimited { until }) = err.downcast_ref::<ForgeError>() else {
        panic!("expected RateLimited, got {err:?}");
    };
    let wait = until.duration_since(SystemTime::now()).unwrap();
    assert!(wait > Duration::from_secs(3500), "{wait:?}");
    assert_eq!(hits.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn a_post_answered_with_a_server_error_that_names_a_long_wait_holds_off_too() {
    let (url, hits) = failing_first(u32::MAX, || unavailable_for("3600")).await;
    let forge = GitHubForge::with_pacing(&url, "tok", quick_pacing()).unwrap();

    let err = forge.create_merge_request(new_mr()).await.unwrap_err();

    assert!(
        matches!(err.downcast_ref::<ForgeError>(), Some(ForgeError::RateLimited { .. })),
        "{err:?}"
    );
    assert_eq!(hits.load(Ordering::SeqCst), 1);
}

/// `secs` since the epoch as the `Date` header spells it.
fn http_date(secs: u64) -> String {
    let days = secs / 86_400;
    let (year, month, day) = gitquarry_wire::time::civil_from_days(days as i64);
    let weekday = ["Thu", "Fri", "Sat", "Sun", "Mon", "Tue", "Wed"][days as usize % 7];
    let month = [
        "Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec",
    ][month as usize - 1];
    let (hour, minute, second) = (secs / 3600 % 24, secs / 60 % 60, secs % 60);
    format!("{weekday}, {day:02} {month} {year} {hour:02}:{minute:02}:{second:02} GMT")
}

#[tokio::test]
async fn a_retry_after_given_as_a_date_is_honoured() {
    let until = SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_secs() + 7200;
    let app = axum::Router::new().fallback(move || async move {
        (StatusCode::TOO_MANY_REQUESTS, [("retry-after", http_date(until))]).into_response()
    });
    let url = serve(app).await;
    let forge = GitHubForge::with_pacing(&url, "tok", quick_pacing()).unwrap();

    let err = forge.get_merge_request(7).await.unwrap_err();

    let Some(ForgeError::RateLimited { until: named }) = err.downcast_ref::<ForgeError>() else {
        panic!("expected RateLimited, got {err:?}");
    };
    let named = named.duration_since(UNIX_EPOCH).unwrap().as_secs();
    assert!(
        named.abs_diff(until) <= 5,
        "until {named} is not the date sent, {until}"
    );
}

#[tokio::test]
async fn a_304_nobody_asked_for_is_reported_as_such() {
    let app = axum::Router::new().fallback(|| async { StatusCode::NOT_MODIFIED });
    let url = serve(app).await;
    let forge = GitHubForge::with_pacing(&url, "tok", quick_pacing()).unwrap();
    let is_304 = |err: anyhow::Error| {
        matches!(
            err.downcast_ref::<ForgeError>(),
            Some(ForgeError::Status { status: 304, .. })
        )
    };

    assert!(is_304(forge.list_comments(7).await.unwrap_err()));
    // A write that took it for a success would say a merge was done that wasn't.
    assert!(is_304(forge.accept_merge_request(7).await.unwrap_err()));
}
