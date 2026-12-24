mod app;
mod extension;
mod github;
mod grant;
mod settings;
mod timers;
mod workbench;

use std::{
    env,
    sync::{Arc, Mutex, Weak},
};

use anyhow::Result;
use axum::{
    Router,
    extract::{Request, State as ExtractState},
    http::{StatusCode, header},
    middleware::{self, Next},
    response::{IntoResponse, Response},
};
use subtle::ConstantTimeEq;

use app::App;
use extension::Matara;
use github::GitHub;

struct Service {
    github: GitHub,
    configured_app: Option<App>,
    extension_key: String,
    nonce: String,
    matara: Mutex<Weak<Matara>>,
    timers: timers::Timers,
}

type State = Arc<Service>;

impl Service {
    fn new(extension_key: String, github: GitHub, configured_app: Option<App>) -> Result<Self> {
        Ok(Self {
            github,
            configured_app,
            extension_key,
            nonce: format!("{:016x}{:016x}", getrandom::u64()?, getrandom::u64()?),
            matara: Mutex::default(),
            timers: timers::Timers::default(),
        })
    }

    fn matara(&self) -> HttpResult<Arc<Matara>> {
        let matara = self.matara.lock().expect("connection with Matara");
        matara.upgrade().ok_or_else(Failure::internal)
    }
}

#[derive(Clone, Debug)]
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

    fn disconnected() -> Self {
        Self::conflict("Connect a GitHub App on Matara's Settings page first.")
    }

    fn internal() -> Self {
        Self(
            StatusCode::INTERNAL_SERVER_ERROR,
            "The Extension could not complete the request.".into(),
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

impl From<extension::RpcError> for Failure {
    fn from(error: extension::RpcError) -> Self {
        Self(StatusCode::BAD_GATEWAY, error.message)
    }
}

impl IntoResponse for Failure {
    fn into_response(self) -> Response {
        (self.0, self.1).into_response()
    }
}

async fn require_key(
    ExtractState(state): ExtractState<State>,
    request: Request,
    next: Next,
) -> Response {
    let expected = format!("Bearer {}", state.extension_key);
    let authorized = request
        .headers()
        .get(header::AUTHORIZATION)
        .is_some_and(|value| value.as_bytes().ct_eq(expected.as_bytes()).into());
    if !authorized {
        tracing::warn!("Refused a request with a wrong Extension key");
        return StatusCode::UNAUTHORIZED.into_response();
    }
    next.run(request).await
}

fn router(state: State) -> Router {
    Router::new()
        .merge(extension::routes())
        .merge(settings::routes())
        .layer(middleware::from_fn_with_state(state.clone(), require_key))
        .with_state(state)
}

#[tokio::main]
async fn main() -> Result<()> {
    tracing_subscriber::fmt().with_target(false).init();
    let github = GitHub::new(github::API)?;
    let configured_app = app::configured(&github).await?;
    let state = Service::new(env::var("MATARA_EXTENSION_KEY")?, github, configured_app)?;

    let listener = tokio::net::TcpListener::bind("0.0.0.0:8080").await?;
    tracing::info!("GitHub Extension listening on port 8080");
    axum::serve(listener, router(Arc::new(state))).await?;
    Ok(())
}

#[cfg(test)]
mod tests;
