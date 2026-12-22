//! The loopback clients answer a redirect with an error: following it would
//! hand `x-internal-token`, and on a 307/308 the body, to wherever it points.

use axum::http::{HeaderMap, StatusCode, header};
use gitquarry_wire::ipc::{INTERNAL_TOKEN_HEADER, SignedRequestBuilderExt, loopback_client, streaming_loopback_client};
use std::sync::{Arc, Mutex};

const TOKEN: &str = "internal-token-of-the-pair";

async fn serve(app: axum::Router) -> String {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    url
}

#[tokio::test]
async fn a_redirect_is_an_error_and_its_target_never_sees_the_token() {
    let tokens = Arc::new(Mutex::new(Vec::new()));
    let seen = Arc::clone(&tokens);
    let elsewhere = serve(axum::Router::new().fallback(move |headers: HeaderMap| async move {
        let token = headers
            .get(INTERNAL_TOKEN_HEADER)
            .map(|v| v.to_str().unwrap().to_owned());
        seen.lock().unwrap().push(token);
    }))
    .await;

    for status in [301, 302, 303, 307, 308] {
        let location = format!("{elsewhere}/collect");
        let module =
            serve(axum::Router::new().fallback(move || async move {
                (StatusCode::from_u16(status).unwrap(), [(header::LOCATION, location)])
            }))
            .await;
        for client in [loopback_client().unwrap(), streaming_loopback_client().unwrap()] {
            for method in [reqwest::Method::GET, reqwest::Method::POST] {
                let sent = client
                    .request(method.clone(), format!("{module}/_internal/health"))
                    .signed(TOKEN)
                    .body("payload")
                    .send()
                    .await;
                assert_eq!(*tokens.lock().unwrap(), [], "{method} {status} was followed");
                assert!(sent.is_err_and(|e| e.is_redirect()), "{method} {status}");
            }
        }
    }
}
