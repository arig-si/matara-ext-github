use axum::{
    Router,
    body::{Body, to_bytes},
    extract::Request,
    http::{StatusCode, header},
    response::Response,
};
use serde_json::{Value, json};
use tempfile::TempDir;
use tower::ServiceExt;

use crate::{EXTENSION_KEY, Service, Store, base64_id, router};
use std::{
    io::{self, Write},
    sync::{Arc, Mutex},
};
use tracing::instrument::WithSubscriber;

const STATION_KEY: &str = "abcdefghijklmnopqrstuvwxyz0123456789ABCDEFG";
const OWNER_KEY: &str = "ABCDEFGHIJKLMNOPQRSTUVWXYZ0123456789abcdefg";
const HOST: &str = "127.0.0.1:32101";
const ORIGIN: &str = "http://127.0.0.1:32101";

fn app() -> (TempDir, Router) {
    let temporary = tempfile::tempdir().unwrap();
    let state = Service::new(
        STATION_KEY.to_owned(),
        OWNER_KEY.to_owned(),
        ORIGIN,
        Store::open(temporary.path()).unwrap(),
    )
    .unwrap();
    (temporary, router(Arc::new(state)))
}

fn context() -> String {
    encode(context_json())
}

fn context_json() -> Value {
    let id = "fb379c4d-4bde-4ef1-ad2c-cfaaba42c253";
    json!({
        "floor_id": id, "revision_id": id, "station_id": id,
        "work_order_id": "wo_01m9d8yps2fzcsq7rjq5gvq6hb", "work_item_id": "wi_01m9d8yps2fzcsq7rjq5gvq6hb",
        "floor_name": "Delivery", "station_name": "build", "run": 7, "revision_number": 4
    })
}

fn encode(data: Value) -> String {
    base64_id(&serde_json::to_vec(&data).unwrap())
}

fn grant() -> String {
    encode(json!({"repositories": ["Matara/Extension"], "permissions": {"contents": "read"}}))
}

fn token(uri: &str, body: Body) -> Request {
    Request::post(uri)
        .header(EXTENSION_KEY, STATION_KEY)
        .header("x-matara-context", context())
        .header("x-matara-station-data", grant())
        .body(body)
        .unwrap()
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

#[tokio::test]
async fn station_auth_requires_single_exact_key_before_decoding() {
    let (_directory, app) = app();
    send(
        &app,
        Request::post("/token").body(Body::empty()).unwrap(),
        StatusCode::FORBIDDEN,
    )
    .await;
    for key in [OWNER_KEY, "wrong"] {
        let request = Request::post("/token")
            .header(EXTENSION_KEY, key)
            .header("x-matara-context", "malformed")
            .body(Body::empty())
            .unwrap();
        send(&app, request, StatusCode::FORBIDDEN).await;
    }
    let mut request = token("/token", Body::empty());
    request
        .headers_mut()
        .append(EXTENSION_KEY, STATION_KEY.parse().unwrap());
    send(&app, request, StatusCode::FORBIDDEN).await;
}

#[tokio::test]
async fn station_requires_strict_context_and_declaration_objects() {
    let (_directory, app) = app();
    let mut duplicate = token("/token", Body::empty());
    duplicate
        .headers_mut()
        .append("x-matara-context", context().parse().unwrap());
    send(&app, duplicate, StatusCode::BAD_REQUEST).await;
    let mut missing = token("/token", Body::empty());
    missing.headers_mut().remove("x-matara-context");
    send(&app, missing, StatusCode::BAD_REQUEST).await;
    for invalid in [
        format!("{}=", context()),
        encode(json!([])),
        encode(json!({"floor_id": "not-a-uuid"})),
        base64_id(&[0xff]),
    ] {
        let mut request = token("/token", Body::empty());
        request
            .headers_mut()
            .insert("x-matara-context", invalid.parse().unwrap());
        send(&app, request, StatusCode::BAD_REQUEST).await;
    }
    for (field, own, other) in [
        (
            "work_order_id",
            "wo_01m9d8yps2fzcsq7rjq5gvq6hb",
            "wi_01m9d8yps2fzcsq7rjq5gvq6hb",
        ),
        (
            "work_item_id",
            "wi_01m9d8yps2fzcsq7rjq5gvq6hb",
            "wo_01m9d8yps2fzcsq7rjq5gvq6hb",
        ),
    ] {
        for invalid in [
            json!(other),
            json!("fb379c4d-4bde-4ef1-ad2c-cfaaba42c253"),
            json!(own.replace("_0", "_8")),
            json!(&own[..28]),
            json!(format!("{own}b")),
            json!(own.replace("hb", "hu")),
            json!(own.replace("gvq6hb", "gv/../")),
            json!(7),
        ] {
            let mut data = context_json();
            data[field] = invalid;
            let mut request = token("/token", Body::empty());
            request
                .headers_mut()
                .insert("x-matara-context", encode(data).parse().unwrap());
            send(&app, request, StatusCode::BAD_REQUEST).await;
        }
    }
    for invalid in [
        json!([["owner/name"], {"contents": "read"}]),
        json!({"repositories": ["owner/name", "OWNER/Name"], "permissions": {"contents": "read"}}),
        json!({"repositories": ["owner/.."], "permissions": {"contents": "read"}}),
        json!({"repositories": ["owner/a%2Fb"], "permissions": {"contents": "read"}}),
        json!({"repositories": ["owner/name"], "permissions": {"members": "write"}}),
        json!({"repositories": ["owner/name"], "permissions": {"metadata": "write"}}),
        json!({"repositories": ["owner/name"], "permissions": {"contents": "admin"}}),
        json!({"repositories": ["owner/name"], "permissions": {}}),
    ] {
        let mut request = token("/token", Body::empty());
        request
            .headers_mut()
            .insert("x-matara-station-data", encode(invalid).parse().unwrap());
        send(&app, request, StatusCode::BAD_REQUEST).await;
    }
}

#[tokio::test]
async fn station_requires_a_positive_integer_revision_number() {
    let (_directory, app) = app();
    let mut missing = context_json();
    missing.as_object_mut().unwrap().remove("revision_number");
    let invalid_values = [json!(0), json!(-1), json!(1.5), json!("4")].map(|value| {
        let mut context = context_json();
        context["revision_number"] = value;
        context
    });
    for invalid in [missing].into_iter().chain(invalid_values) {
        let mut request = token("/token", Body::empty());
        request
            .headers_mut()
            .insert("x-matara-context", encode(invalid).parse().unwrap());
        send(&app, request, StatusCode::BAD_REQUEST).await;
    }
}

#[derive(Clone, Default)]
struct Audit(Arc<Mutex<Vec<u8>>>);

impl Write for Audit {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        self.0.lock().unwrap().write(bytes)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.0.lock().unwrap().flush()
    }
}

#[tokio::test]
async fn station_audits_revision_and_validated_permissions_without_raw_inputs() {
    let (_directory, app) = app();
    let mut request = token("/token", Body::empty());
    let context = context_json();
    let declaration = encode(json!({
        "repositories": ["Matara/Extension"],
        "permissions": {"contents": "read", "issues": "write"},
        "extra": "untrusted-sentinel"
    }));
    request
        .headers_mut()
        .insert("x-matara-station-data", declaration.parse().unwrap());
    let audit = Audit::default();
    let writer = audit.clone();
    let subscriber = tracing_subscriber::fmt()
        .with_ansi(false)
        .with_writer(move || writer.clone())
        .finish();
    send(&app, request, StatusCode::CONFLICT)
        .with_subscriber(subscriber)
        .await;
    let bytes = audit.0.lock().unwrap();
    let log = std::str::from_utf8(&bytes).unwrap();
    for id in [
        "floor_id",
        "revision_id",
        "station_id",
        "work_order_id",
        "work_item_id",
    ] {
        assert!(log.contains(&format!("{id}={}", context[id].as_str().unwrap())));
    }
    assert!(log.contains("revision_number=4"));
    assert!(log.contains(r#"permissions={"contents":"read","issues":"write"}"#));
    assert!(log.contains("Matara/Extension"));
    for excluded in [
        STATION_KEY,
        OWNER_KEY,
        context["floor_name"].as_str().unwrap(),
        "untrusted-sentinel",
    ] {
        assert!(!log.contains(excluded));
    }
}

#[tokio::test]
async fn station_refuses_caller_scope_and_disconnected_app() {
    let (_directory, app) = app();
    for query in ["/token?", "/token?repositories=custom"] {
        send(&app, token(query, Body::empty()), StatusCode::BAD_REQUEST).await;
    }
    send(
        &app,
        token("/token", Body::from("{}")),
        StatusCode::BAD_REQUEST,
    )
    .await;
    let result = send(&app, token("/token", Body::empty()), StatusCode::CONFLICT).await;
    assert_eq!(
        text(result).await,
        "Connect a GitHub App on the Extension Owner page first."
    );
}

#[tokio::test]
async fn station_names_every_repository_group_in_mixed_account_refusal() {
    let (_directory, app) = app();
    let mut request = token("/token", Body::empty());
    let declaration = encode(json!({
        "repositories": ["Other/Project", "matara/extension", "Matara/core", "OTHER/addon"],
        "permissions": {"contents": "read"}
    }));
    request
        .headers_mut()
        .insert("x-matara-station-data", declaration.parse().unwrap());
    let result = send(&app, request, StatusCode::CONFLICT).await;
    assert_eq!(
        text(result).await,
        "One token can cover only one GitHub account. The Station declared repositories in matara (Matara/core, matara/extension), other (OTHER/addon, Other/Project)."
    );
}

#[tokio::test]
async fn station_returns_and_logs_only_the_safe_refusal_reason() {
    let (_directory, app) = app();
    let mut request = token("/token", Body::empty());
    let declaration = encode(json!({
        "repositories": ["Matara/Extension", "Outside/Project"],
        "permissions": {"contents": "read"},
        "extra": "fixture-token"
    }));
    request
        .headers_mut()
        .insert("x-matara-station-data", declaration.parse().unwrap());
    let audit = Audit::default();
    let writer = audit.clone();
    let subscriber = tracing_subscriber::fmt()
        .with_ansi(false)
        .with_writer(move || writer.clone())
        .finish();
    let result = send(&app, request, StatusCode::CONFLICT)
        .with_subscriber(subscriber)
        .await;
    assert_eq!(
        result.headers()[header::CONTENT_TYPE],
        "text/vnd.matara.github-station-refusal; charset=utf-8"
    );
    let reason = "One token can cover only one GitHub account. The Station declared repositories in matara (Matara/Extension), outside (Outside/Project).";
    assert_eq!(text(result).await, reason);
    let bytes = audit.0.lock().unwrap();
    let log = std::str::from_utf8(&bytes).unwrap();
    let refusals: Vec<_> = log
        .lines()
        .filter(|line| line.contains("Station token request rejected"))
        .collect();
    assert_eq!(refusals.len(), 1);
    assert!(refusals[0].contains(reason));
    assert!(refusals[0].contains("work_item_id=wi_01m9d8yps2fzcsq7rjq5gvq6hb"));
    assert!(refusals[0].contains("run=7"));
    assert!(!refusals[0].contains("permissions="));
    for excluded in [STATION_KEY, OWNER_KEY, "fixture-token", &declaration] {
        assert!(!log.contains(excluded));
    }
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
async fn owner_enforces_capability_host_origin_and_station_boundary() {
    let (_directory, app) = app();
    for (host, origin, key) in [
        ("localhost:32101", ORIGIN, OWNER_KEY),
        (HOST, "http://127.0.0.1:32102", OWNER_KEY),
        (HOST, ORIGIN, STATION_KEY),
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
    for (method, path) in [
        ("GET", "/owner/status"),
        ("POST", "/owner/manifest"),
        ("GET", "/owner/installations"),
        ("GET", "/owner/callback?state=anything&code=anything"),
        ("POST", "/owner/session"),
    ] {
        let request = owner(method, path)
            .header(header::ORIGIN, ORIGIN)
            .header(header::AUTHORIZATION, format!("Bearer {OWNER_KEY}"))
            .header(header::COOKIE, &cookie)
            .header(EXTENSION_KEY, "any value")
            .body(Body::empty())
            .unwrap();
        send(&app, request, StatusCode::FORBIDDEN).await;
    }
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
