use axum::{
    Router,
    body::{Body, to_bytes},
    extract::Request,
    http::{StatusCode, header},
    response::Response,
};
use serde_json::{Value, json};
use std::sync::Arc;
use tempfile::TempDir;
use tower::ServiceExt;

use crate::{Service, Store, router};

const EXTENSION_KEY: &str = "abcdefghijklmnopqrstuvwxyz0123456789ABCDEFG";
const OWNER_KEY: &str = "ABCDEFGHIJKLMNOPQRSTUVWXYZ0123456789abcdefg";
const HOST: &str = "127.0.0.1:32101";
const ORIGIN: &str = "http://127.0.0.1:32101";

fn app() -> (TempDir, Router) {
    let temporary = tempfile::tempdir().unwrap();
    let state = Service::new(
        EXTENSION_KEY.to_owned(),
        OWNER_KEY.to_owned(),
        ORIGIN,
        Store::open(temporary.path()).unwrap(),
    )
    .unwrap();
    (temporary, router(Arc::new(state)))
}

async fn send(app: &Router, request: Request, expected: StatusCode) -> Response {
    let response = app.clone().oneshot(request).await.unwrap();
    assert_eq!(response.status(), expected);
    assert_eq!(response.headers()[header::CACHE_CONTROL], "no-store");
    assert_eq!(response.headers()["referrer-policy"], "no-referrer");
    response
}

async fn text(response: Response) -> String {
    String::from_utf8(
        to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap()
            .to_vec(),
    )
    .unwrap()
}

fn owner(method: &str, path: &str) -> axum::http::request::Builder {
    Request::builder()
        .method(method)
        .uri(path)
        .header(header::HOST, HOST)
}

async fn owner_session(app: &Router) -> String {
    let request = owner("POST", "/owner/session")
        .header(header::ORIGIN, ORIGIN)
        .header(header::AUTHORIZATION, format!("Bearer {OWNER_KEY}"))
        .body(Body::empty())
        .unwrap();
    let response = send(app, request, StatusCode::NO_CONTENT).await;
    let set_cookie = response.headers()[header::SET_COOKIE].to_str().unwrap();
    assert!(set_cookie.contains("; Path=/owner; Max-Age=3600; HttpOnly; SameSite=Lax"));
    assert!(!set_cookie.contains("Domain="));
    assert!(!set_cookie.contains("Secure"));
    set_cookie.split_once(';').unwrap().0.to_owned()
}

fn manifest(cookie: &str, account: Value) -> Request {
    owner("POST", "/owner/manifest")
        .header(header::ORIGIN, ORIGIN)
        .header(header::CONTENT_TYPE, "application/json")
        .header(header::COOKIE, cookie)
        .body(Body::from(account.to_string()))
        .unwrap()
}

#[tokio::test]
async fn owner_enforces_capability_host_and_origin() {
    let (_directory, app) = app();
    for (host, origin, key) in [
        ("localhost:32101", ORIGIN, OWNER_KEY),
        (HOST, "http://127.0.0.1:32102", OWNER_KEY),
        (HOST, ORIGIN, EXTENSION_KEY),
    ] {
        let request = Request::post("/owner/session")
            .header(header::HOST, host)
            .header(header::ORIGIN, origin)
            .header(header::AUTHORIZATION, format!("Bearer {key}"))
            .body(Body::empty())
            .unwrap();
        send(&app, request, StatusCode::FORBIDDEN).await;
    }
    let request = owner("POST", "/owner/session")
        .header(header::AUTHORIZATION, format!("Bearer {OWNER_KEY}"))
        .body(Body::empty())
        .unwrap();
    send(&app, request, StatusCode::FORBIDDEN).await;

    let cookie = owner_session(&app).await;
    let request = owner("GET", "/owner/status").body(Body::empty()).unwrap();
    send(&app, request, StatusCode::FORBIDDEN).await;
    let request = owner("GET", "/owner/status")
        .header(header::COOKIE, &cookie)
        .body(Body::empty())
        .unwrap();
    assert_eq!(
        serde_json::from_str::<Value>(&text(send(&app, request, StatusCode::OK).await).await)
            .unwrap(),
        json!({"app": null, "install_url": null})
    );
}

#[tokio::test]
async fn owner_manifest_targets_github_and_binds_callback_to_one_session() {
    let (_directory, app) = app();
    let cookie = owner_session(&app).await;
    let other_cookie = owner_session(&app).await;
    let request = manifest(
        &cookie,
        json!({"account": "organisation", "login": "matara-team"}),
    );
    let result: Value =
        serde_json::from_str(&text(send(&app, request, StatusCode::OK).await).await).unwrap();
    let state = result["state"].as_str().unwrap();
    assert!(state.len() >= 32);
    assert_eq!(
        result["action"],
        format!("https://github.com/organizations/matara-team/settings/apps/new?state={state}")
    );
    let manifest: Value = serde_json::from_str(result["manifest"].as_str().unwrap()).unwrap();
    assert_eq!(manifest["name"], "Matara (matara-team)");
    assert_eq!(manifest["redirect_url"], format!("{ORIGIN}/owner/callback"));
    assert_eq!(manifest["url"], ORIGIN);
    assert_eq!(manifest["public"], false);
    assert_eq!(manifest["default_events"], json!([]));
    assert_eq!(
        manifest["default_permissions"],
        json!({
            "actions": "write", "checks": "write", "contents": "write",
            "issues": "write", "pull_requests": "write", "workflows": "write"
        })
    );

    // The invalid code lets the app reach state validation without going upstream.
    let callback = format!("/owner/callback?code=%2F&state={state}");
    let head = owner("HEAD", &callback)
        .header(header::COOKIE, &cookie)
        .body(Body::empty())
        .unwrap();
    send(&app, head, StatusCode::METHOD_NOT_ALLOWED).await;
    for (cookie, expected) in [
        (&other_cookie, StatusCode::FORBIDDEN),
        (&cookie, StatusCode::BAD_REQUEST),
        (&cookie, StatusCode::FORBIDDEN),
    ] {
        let request = owner("GET", &callback)
            .header(header::COOKIE, cookie)
            .body(Body::empty())
            .unwrap();
        send(&app, request, expected).await;
    }
}

#[tokio::test]
async fn owner_personal_manifest_and_invalid_organisation() {
    let (_directory, app) = app();
    let cookie = owner_session(&app).await;
    for login in ["..", "team/name", "team_name", "team--name"] {
        let request = manifest(&cookie, json!({"account": "organisation", "login": login}));
        send(&app, request, StatusCode::BAD_REQUEST).await;
    }
    let request = manifest(&cookie, json!({"account": "personal"}));
    let form: Value =
        serde_json::from_str(&text(send(&app, request, StatusCode::OK).await).await).unwrap();
    assert_eq!(
        form["action"],
        format!(
            "https://github.com/settings/apps/new?state={}",
            form["state"].as_str().unwrap()
        )
    );
    let manifest: Value = serde_json::from_str(form["manifest"].as_str().unwrap()).unwrap();
    let suffix = manifest["name"]
        .as_str()
        .unwrap()
        .strip_prefix("Matara ")
        .unwrap();
    assert_eq!(suffix.len(), 6);
    assert!(suffix.bytes().all(|byte| byte.is_ascii_alphabetic()));
}
