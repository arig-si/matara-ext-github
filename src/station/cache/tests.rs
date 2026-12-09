use super::*;
use crate::{
    Failure,
    station::{Context, Grant, Level},
};
use futures_util::poll;
use serde_json::json;
use std::task::Poll;
use uuid::Uuid;

fn context_json() -> serde_json::Value {
    json!({
        "floor_id": Uuid::nil(), "revision_id": Uuid::nil(), "station_id": Uuid::nil(),
        "work_order_id": "wo_00000000000000000000000000", "work_item_id": "wi_00000000000000000000000000",
        "floor_name": "Delivery", "station_name": "build", "run": 7, "revision_number": 4
    })
}

fn context() -> Context {
    serde_json::from_value(context_json()).unwrap()
}

fn grant() -> Grant {
    Grant {
        repositories: vec!["Team/Core".into(), "Team/Docs".into()],
        permissions: [
            ("contents".into(), Level::Read),
            ("issues".into(), Level::Write),
        ]
        .into(),
    }
}

fn key() -> CacheKey {
    CacheKey::new(context().identity, &grant())
}

fn token(expires_at: OffsetDateTime) -> TokenResponse {
    TokenResponse {
        token: "local-token".into(),
        expires_at: expires_at.format(&Rfc3339).unwrap(),
        commit_email: "bot@example.test".into(),
    }
}

#[test]
fn cache_requires_strictly_more_than_thirty_minutes() {
    let mut entries = Entries::default();
    let now = OffsetDateTime::UNIX_EPOCH;
    let expires_at = now + MIN_VALIDITY;
    entries.store(key(), &token(expires_at), now - Duration::NANOSECOND);
    assert!(entries.hit(&key(), now - Duration::NANOSECOND).is_some());
    assert!(entries.hit(&key(), now).is_none());
    assert!(entries.hit(&key(), now + Duration::NANOSECOND).is_none());
    assert!(entries.tokens.is_empty());

    entries.store(key(), &token(expires_at), now);
    assert!(entries.tokens.is_empty());
}

#[test]
fn cache_key_isolates_every_identity_and_exact_grant() {
    let mut equivalent = grant();
    equivalent.repositories = vec!["TEAM/DOCS".into(), "team/core".into()];
    equivalent.permissions = [
        ("issues".into(), Level::Write),
        ("contents".into(), Level::Read),
    ]
    .into();
    assert!(key() == CacheKey::new(context().identity, &equivalent));

    for (field, value) in [
        ("floor_id", json!(Uuid::from_u128(1))),
        ("revision_id", json!(Uuid::from_u128(1))),
        ("revision_number", json!(5)),
        ("station_id", json!(Uuid::from_u128(1))),
        ("work_order_id", json!("wo_00000000000000000000000001")),
        ("work_item_id", json!("wi_00000000000000000000000001")),
        ("run", json!(8)),
    ] {
        let mut context = context_json();
        context[field] = value;
        let context: Context = serde_json::from_value(context).unwrap();
        assert!(
            key() != CacheKey::new(context.identity, &grant()),
            "{field}"
        );
    }
    let baseline = context().identity;
    let mut changed = grant();
    changed.repositories.pop();
    assert!(key() != CacheKey::new(baseline, &changed));
    changed.repositories.push("Team/Other".into());
    assert!(key() != CacheKey::new(baseline, &changed));
    changed = grant();
    changed.permissions.insert("contents".into(), Level::Write);
    assert!(key() != CacheKey::new(baseline, &changed));
    changed = grant();
    changed.permissions.remove("issues");
    assert!(key() != CacheKey::new(baseline, &changed));
    changed = grant();
    changed.permissions.insert("metadata".into(), Level::Read);
    assert!(key() != CacheKey::new(baseline, &changed));
}

#[test]
fn retained_tokens_are_bounded() {
    let now = OffsetDateTime::UNIX_EPOCH;
    let mut entries = Entries::default();
    for run in 0..=MAX_TOKENS {
        let mut identity = context().identity;
        identity.run = run as u64;
        entries.store(
            CacheKey::new(identity, &grant()),
            &token(now + Duration::hours(1) + Duration::seconds(run as i64)),
            now,
        );
    }
    assert_eq!(entries.tokens.len(), MAX_TOKENS);
    let mut identity = context().identity;
    identity.run = 0;
    assert!(
        entries
            .hit(&CacheKey::new(identity, &grant()), now)
            .is_none()
    );
}

#[test]
fn oversized_response_is_never_retained() {
    let now = OffsetDateTime::UNIX_EPOCH;
    let mut entries = Entries::default();
    let mut response = token(now + Duration::hours(1));
    response.token = "x".repeat(MAX_RESPONSE_BYTES);
    entries.store(key(), &response, now);
    assert!(entries.hit(&key(), now).is_none());
}

#[tokio::test]
async fn coalesces_identical_misses_and_lets_other_grants_complete() {
    let cache = TokenCache::default();
    let (release, blocked) = tokio::sync::oneshot::channel();
    let expiry = OffsetDateTime::now_utc() + Duration::hours(1);
    let mut first = std::pin::pin!(cache.get_or_issue(key(), || async {
        blocked.await.unwrap();
        Ok(token(expiry))
    }));
    assert!(poll!(first.as_mut()).is_pending());
    let mut identical = std::pin::pin!(cache.get_or_issue(key(), || async {
        panic!("identical grant started another mint")
    }));
    assert!(poll!(identical.as_mut()).is_pending());

    let mut changed = grant();
    changed.permissions.insert("contents".into(), Level::Write);
    let mut unrelated = std::pin::pin!(
        cache.get_or_issue(CacheKey::new(context().identity, &changed), || async {
            Ok(token(expiry))
        },)
    );
    assert!(matches!(poll!(unrelated.as_mut()), Poll::Ready(Ok(_))));
    release.send(()).unwrap();
    assert!(first.await.is_ok());
    assert!(identical.await.is_ok());
    assert!(
        cache
            .get_or_issue(key(), || async { panic!("expected hit") })
            .await
            .is_ok()
    );
}

#[tokio::test]
async fn coalesces_a_failed_miss_and_allows_retry() {
    let cache = TokenCache::default();
    let (release, blocked) = tokio::sync::oneshot::channel();
    let mut first = std::pin::pin!(cache.get_or_issue(key(), || async {
        blocked.await.unwrap();
        Err(Failure::upstream())
    }));
    assert!(poll!(first.as_mut()).is_pending());
    let mut identical = std::pin::pin!(cache.get_or_issue(key(), || async {
        panic!("identical grant started another mint")
    }));
    assert!(poll!(identical.as_mut()).is_pending());
    release.send(()).unwrap();
    assert!(first.await.is_err());
    assert!(identical.await.is_err());
    let expiry = OffsetDateTime::now_utc() + Duration::hours(1);
    assert!(
        cache
            .get_or_issue(key(), || async { Ok(token(expiry)) })
            .await
            .is_ok()
    );
}

#[tokio::test]
async fn a_waiter_retries_when_the_initial_request_is_cancelled() {
    let cache = TokenCache::default();
    let mut first = Box::pin(cache.get_or_issue(key(), std::future::pending));
    assert!(poll!(first.as_mut()).is_pending());
    let expiry = OffsetDateTime::now_utc() + Duration::hours(1);
    let mut waiter = std::pin::pin!(cache.get_or_issue(key(), || async { Ok(token(expiry)) }));
    assert!(poll!(waiter.as_mut()).is_pending());
    drop(first);
    assert!(matches!(poll!(waiter.as_mut()), Poll::Ready(Ok(_))));
}

#[tokio::test]
async fn warmed_route_still_requires_authentication_and_validation() {
    use axum::{
        body::{Body, to_bytes},
        extract::Request,
        http::StatusCode,
    };
    use rand::{SeedableRng, rngs::StdRng};
    use rsa::{RsaPrivateKey, pkcs1::EncodeRsaPrivateKey};
    use tower::ServiceExt;

    const STATION_KEY: &str = "abcdefghijklmnopqrstuvwxyz0123456789ABCDEFG";

    let directory = tempfile::tempdir().unwrap();
    let state = Arc::new(
        crate::Service::new(
            STATION_KEY.into(),
            "ABCDEFGHIJKLMNOPQRSTUVWXYZ0123456789abcdefg".into(),
            "http://localhost:8080",
            crate::Store::open(directory.path()).unwrap(),
        )
        .unwrap(),
    );

    let pem = RsaPrivateKey::new(&mut StdRng::seed_from_u64(37), 2048)
        .unwrap()
        .to_pkcs1_pem(Default::default())
        .unwrap();
    let credentials = json!({"id": 48, "name": "Local App", "slug": "local-app", "pem": *pem});
    let new_connection = || {
        crate::App::from_conversion(serde_json::from_value(credentials.clone()).unwrap()).unwrap()
    };
    let app = new_connection();
    let expires_at = OffsetDateTime::now_utc() + Duration::hours(1);
    let cached = app
        .connection
        .tokens
        .get_or_issue(key(), || async { Ok(token(expires_at)) })
        .await
        .ok()
        .unwrap();
    *state.app.lock().await = Some(app);

    let router = crate::router(state.clone());
    let encode = |value| crate::base64_id(&serde_json::to_vec(&value).unwrap());
    let context = encode(context_json());
    let grant = encode(json!({
        "repositories": ["team/docs", "TEAM/CORE"],
        "permissions": {"issues": "write", "contents": "read"}
    }));
    let request = |uri, body| {
        Request::post(uri)
            .header(crate::EXTENSION_KEY, STATION_KEY)
            .header("x-matara-context", &context)
            .header("x-matara-station-data", &grant)
            .body(Body::from(body))
            .unwrap()
    };
    for (header, expected) in [
        (crate::EXTENSION_KEY, StatusCode::FORBIDDEN),
        ("x-matara-context", StatusCode::BAD_REQUEST),
        ("x-matara-station-data", StatusCode::BAD_REQUEST),
    ] {
        let mut invalid = request("/token", "");
        invalid
            .headers_mut()
            .insert(header, "invalid".parse().unwrap());
        assert_eq!(
            router.clone().oneshot(invalid).await.unwrap().status(),
            expected
        );
    }
    for invalid in [request("/token?", ""), request("/token", "{}")] {
        assert_eq!(
            router.clone().oneshot(invalid).await.unwrap().status(),
            StatusCode::BAD_REQUEST
        );
    }
    let response = router.oneshot(request("/token", "")).await.unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(response.headers()["cache-control"], "no-store");
    let body = to_bytes(response.into_body(), 4096).await.unwrap();
    assert_eq!(
        serde_json::from_slice::<serde_json::Value>(&body).unwrap(),
        serde_json::to_value(&cached).unwrap()
    );

    // A newly connected App with the same identity and credentials starts cold.
    let replacement = new_connection();
    assert!(
        replacement
            .connection
            .tokens
            .get_or_issue(key(), || async { Err(Failure::upstream()) })
            .await
            .is_err()
    );
}
