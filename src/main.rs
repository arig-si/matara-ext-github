mod extension;
mod github;
mod grant;
mod owner;
mod storage;
mod timers;
mod workbench;

use std::{env, sync::Arc};

use anyhow::{Context, Result, ensure};
use axum::{
    Router,
    extract::Request,
    http::{HeaderMap, HeaderValue, StatusCode, header},
    middleware::{self, Next},
    response::{IntoResponse, Response},
};
use reqwest::Url;
use subtle::ConstantTimeEq;
use tokio::sync::Mutex;

use github::GitHub;
use owner::Sessions;
use storage::{App, Store};

struct Service {
    github: GitHub,
    store: Store,
    app: Mutex<Option<App>>,
    extension_key: String,
    owner_key: String,
    origin: String,
    authority: String,
    secure: bool,
    cookie: String,
    sessions: Mutex<Sessions>,
    timers: timers::Timers,
}

type State = Arc<Service>;

impl Service {
    fn new(extension_key: String, owner_key: String, url: &str, store: Store) -> Result<Self> {
        ensure!(
            extension_key.len() == 43 && extension_key.bytes().all(key_byte),
            "MATARA_EXTENSION_KEY must be a 43-character URL-safe key"
        );
        ensure!(
            owner_key.len() >= 32 && owner_key.bytes().all(key_byte) && owner_key != extension_key,
            "MATARA_EXTENSION_OWNER_KEY must be an independent URL-safe key"
        );
        let url = Url::parse(url).context("invalid MATARA_EXTENSION_PUBLIC_URL")?;
        ensure!(
            matches!(url.scheme(), "http" | "https")
                && url.host().is_some()
                && url.username().is_empty()
                && url.password().is_none()
                && url.path() == "/"
                && url.query().is_none()
                && url.fragment().is_none(),
            "MATARA_EXTENSION_PUBLIC_URL must be an HTTP(S) origin"
        );
        let origin = url.origin().ascii_serialization();
        let (_, authority) = origin.split_once("://").expect("HTTP origin");
        let authority = authority.to_owned();
        let cookie = format!("matara_github_{}", base64_id(origin.as_bytes()));
        let app = store.load()?;
        Ok(Self {
            github: GitHub::new(github::API)?,
            store,
            app: Mutex::new(app),
            extension_key,
            owner_key,
            origin,
            authority,
            secure: url.scheme() == "https",
            cookie,
            sessions: Mutex::new(Sessions::default()),
            timers: timers::Timers::default(),
        })
    }
}

fn key_byte(byte: u8) -> bool {
    byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_')
}

fn base64_id(bytes: &[u8]) -> String {
    use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
    URL_SAFE_NO_PAD.encode(bytes)
}

fn matches_key(actual: &str, expected: &str) -> bool {
    bool::from(actual.as_bytes().ct_eq(expected.as_bytes()))
}

fn single_header<'a>(headers: &'a HeaderMap, name: &str) -> Option<&'a str> {
    let values = headers.get_all(name);
    let mut values = values.iter();
    let value = values.next()?.to_str().ok()?;
    values.next().is_none().then_some(value)
}

#[derive(Clone)]
struct Failure(StatusCode, String);
type HttpResult<T> = std::result::Result<T, Failure>;

impl Failure {
    fn bad(message: impl Into<String>) -> Self {
        Self(StatusCode::BAD_REQUEST, message.into())
    }

    fn forbidden() -> Self {
        Self(StatusCode::FORBIDDEN, "Access denied.".into())
    }

    fn conflict(message: impl Into<String>) -> Self {
        Self(StatusCode::CONFLICT, message.into())
    }

    fn internal() -> Self {
        Self(
            StatusCode::INTERNAL_SERVER_ERROR,
            "The Extension could not save its state.".into(),
        )
    }

    fn upstream() -> Self {
        Self(
            StatusCode::BAD_GATEWAY,
            "GitHub did not complete the request. Try again later.".into(),
        )
    }
}

impl From<Failure> for extension::RpcError {
    fn from(failure: Failure) -> Self {
        Self::internal(failure.1)
    }
}

impl IntoResponse for Failure {
    fn into_response(self) -> Response {
        (self.0, self.1).into_response()
    }
}

async fn private_response(request: Request, next: Next) -> Response {
    let mut response = next.run(request).await;
    let headers = response.headers_mut();
    headers.insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    headers.insert("referrer-policy", HeaderValue::from_static("no-referrer"));
    headers.insert(
        "x-content-type-options",
        HeaderValue::from_static("nosniff"),
    );
    headers.insert(
        "content-security-policy",
        HeaderValue::from_static(
            "default-src 'none'; script-src 'self'; style-src 'self'; connect-src 'self'; form-action 'self' https://github.com; base-uri 'none'; frame-ancestors 'none'",
        ),
    );
    response
}

fn router(state: State) -> Router {
    Router::new()
        .merge(extension::routes())
        .merge(owner::routes(state.clone()))
        .layer(middleware::from_fn(private_response))
        .with_state(state)
}

#[tokio::main]
async fn main() -> Result<()> {
    tracing_subscriber::fmt().with_target(false).init();
    let state = Arc::new(Service::new(
        env::var("MATARA_EXTENSION_KEY")?,
        env::var("MATARA_EXTENSION_OWNER_KEY")?,
        &env::var("MATARA_EXTENSION_PUBLIC_URL")?,
        Store::open("/data")?,
    )?);
    storage::configure_existing(&state).await?;

    let listener = tokio::net::TcpListener::bind("0.0.0.0:8080").await?;
    tracing::info!("GitHub Extension listening on port 8080");
    axum::serve(listener, router(state)).await?;
    Ok(())
}

#[cfg(test)]
mod tests;
