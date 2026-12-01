use std::{
    collections::{BTreeMap, HashMap},
    time::{Duration, Instant},
};

use axum::{
    Json, Router,
    extract::{
        DefaultBodyLimit, Query, Request, State as ExtractState,
        rejection::{JsonRejection, QueryRejection},
    },
    http::{HeaderMap, HeaderValue, StatusCode, header},
    middleware::{self, Next},
    response::{Html, IntoResponse, Redirect, Response},
    routing::{get, post},
};
use reqwest::Url;
use serde::{Deserialize, Serialize};

use crate::{
    EXTENSION_KEY, Failure, HttpResult, State, base64_id,
    github::Repository,
    matches_key, single_header,
    station::MANIFEST_WRITES,
    storage::{App, Identity},
};

const SESSION_LIFETIME: Duration = Duration::from_secs(60 * 60);
const STATE_LIFETIME: Duration = Duration::from_secs(10 * 60);
const SESSION_LIMIT: usize = 64;

#[derive(Default)]
pub(crate) struct Sessions(HashMap<String, Session>);

struct Session {
    expires: Instant,
    pending: Option<Pending>,
}

struct Pending {
    state: String,
    expires: Instant,
}

pub(crate) fn routes(state: State) -> Router<State> {
    let private = Router::new()
        .route("/session", post(session))
        .route("/status", get(status))
        .route("/installations", get(installations))
        .route("/manifest", post(manifest))
        .route(
            "/callback",
            get(callback).head(|| async { StatusCode::METHOD_NOT_ALLOWED }),
        )
        .layer(DefaultBodyLimit::max(2048))
        .layer(middleware::from_fn_with_state(state, owner_boundary));
    Router::new()
        .route("/", get(|| async { Html(include_str!("owner.html")) }))
        .route(
            "/owner.js",
            get(|| async {
                (
                    [(header::CONTENT_TYPE, "text/javascript; charset=utf-8")],
                    include_str!("owner.js"),
                )
            }),
        )
        .route(
            "/owner.css",
            get(|| async {
                (
                    [(header::CONTENT_TYPE, "text/css; charset=utf-8")],
                    include_str!("owner.css"),
                )
            }),
        )
        .nest("/owner", private)
}

async fn owner_boundary(
    ExtractState(state): ExtractState<State>,
    request: Request,
    next: Next,
) -> HttpResult<Response> {
    let headers = request.headers();
    if headers.contains_key(EXTENSION_KEY)
        || single_header(headers, "host") != Some(state.authority.as_str())
        || ((!request.method().is_safe() || headers.contains_key(header::ORIGIN))
            && single_header(headers, "origin") != Some(state.origin.as_str()))
    {
        return Err(Failure::forbidden());
    }
    Ok(next.run(request).await)
}

fn random_key() -> HttpResult<String> {
    let mut bytes = [0; 32];
    getrandom::fill(&mut bytes).map_err(|_| Failure::internal())?;
    Ok(base64_id(&bytes))
}

async fn session(
    ExtractState(state): ExtractState<State>,
    headers: HeaderMap,
) -> HttpResult<Response> {
    let key =
        single_header(&headers, "authorization").and_then(|value| value.strip_prefix("Bearer "));
    if !key.is_some_and(|key| matches_key(key, &state.owner_key)) {
        return Err(Failure::forbidden());
    }
    let identifier = random_key()?;
    let mut sessions = state.sessions.lock().await;
    let now = Instant::now();
    sessions.0.retain(|_, session| session.expires > now);
    if let Some(existing) = cookie_value(&state, &headers) {
        sessions.0.remove(existing);
    }
    if sessions.0.len() >= SESSION_LIMIT {
        return Err(Failure(
            StatusCode::SERVICE_UNAVAILABLE,
            "Too many Owner sessions are open. Try again later.".into(),
        ));
    }
    sessions.0.insert(
        identifier.clone(),
        Session {
            expires: now + SESSION_LIFETIME,
            pending: None,
        },
    );
    let secure = if state.secure { "; Secure" } else { "" };
    let cookie = HeaderValue::from_str(&format!(
        "{}={identifier}; Path=/owner; Max-Age={}; HttpOnly; SameSite=Lax{secure}",
        state.cookie,
        SESSION_LIFETIME.as_secs()
    ))
    .map_err(|_| Failure::internal())?;
    Ok((StatusCode::NO_CONTENT, [(header::SET_COOKIE, cookie)]).into_response())
}

fn cookie_value<'a>(state: &State, headers: &'a HeaderMap) -> Option<&'a str> {
    let mut found = None;
    for header in headers.get_all(header::COOKIE) {
        for part in header.to_str().ok()?.split(';') {
            if let Some((name, value)) = part.trim().split_once('=')
                && name == state.cookie
            {
                if found.is_some() {
                    return None;
                }
                found = Some(value);
            }
        }
    }
    found
}

fn authenticated<'a>(
    sessions: &'a mut Sessions,
    state: &State,
    headers: &HeaderMap,
) -> HttpResult<&'a mut Session> {
    let identifier = cookie_value(state, headers).ok_or_else(Failure::forbidden)?;
    sessions
        .0
        .get_mut(identifier)
        .filter(|session| session.expires > Instant::now())
        .ok_or_else(Failure::forbidden)
}

#[derive(Serialize)]
struct Status {
    app: Option<Identity>,
    install_url: Option<String>,
}

async fn status(
    ExtractState(state): ExtractState<State>,
    headers: HeaderMap,
) -> HttpResult<Json<Status>> {
    authenticated(&mut *state.sessions.lock().await, &state, &headers)?;
    let app = state
        .app
        .lock()
        .await
        .as_ref()
        .map(|app| app.identity().clone());
    let install_url = app
        .as_ref()
        .map(|app| format!("https://github.com/apps/{}/installations/new", app.slug));
    Ok(Json(Status { app, install_url }))
}

#[derive(Serialize)]
struct InstallationView {
    id: u64,
    account: String,
    suspended: bool,
    repository_scope_supported: bool,
    repositories: Vec<Repository>,
}

async fn installations(
    ExtractState(state): ExtractState<State>,
    headers: HeaderMap,
) -> HttpResult<Json<Vec<InstallationView>>> {
    authenticated(&mut *state.sessions.lock().await, &state, &headers)?;
    let app = state
        .app
        .lock()
        .await
        .clone()
        .ok_or_else(crate::station::disconnected)?;
    tokio::time::timeout(Duration::from_secs(90), list_installations(&state, &app))
        .await
        .map_err(|_| Failure::upstream())?
        .map(Json)
}

async fn list_installations(state: &State, app: &App) -> HttpResult<Vec<InstallationView>> {
    let bearer = app.jwt().map_err(|_| Failure::internal())?;
    let mut result = Vec::new();
    for installation in state.github.installations(&bearer).await? {
        let suspended = installation.suspended_at.is_some();
        let repository_scope_supported =
            matches!(installation.target_type.as_str(), "User" | "Organization");
        let mut repositories = if suspended || !repository_scope_supported {
            Vec::new()
        } else {
            state.github.repositories(&bearer, installation.id).await?
        };
        repositories.sort_by_cached_key(|repo| (repo.full_name.to_ascii_lowercase(), repo.id));
        let account = installation
            .account
            .map(|account| (account.login, account.id))
            .unwrap_or_else(|| ("Enterprise installation".into(), installation.id));
        result.push((
            account.1,
            InstallationView {
                id: installation.id,
                account: account.0,
                suspended,
                repository_scope_supported,
                repositories,
            },
        ));
    }
    result.sort_by_cached_key(|(account_id, view)| {
        (view.account.to_ascii_lowercase(), *account_id, view.id)
    });
    Ok(result
        .into_iter()
        .map(|(_, installation)| installation)
        .collect())
}

#[derive(Deserialize)]
#[serde(tag = "account", rename_all = "snake_case")]
enum ManifestRequest {
    Personal,
    Organisation { login: String },
}

impl ManifestRequest {
    fn url(&self, state: &str) -> HttpResult<Url> {
        let mut url = Url::parse("https://github.com").expect("fixed GitHub origin");
        let mut path = url.path_segments_mut().expect("GitHub origin uses paths");
        if let Self::Organisation { login } = self {
            if !crate::station::valid_login(login)
                || login.len() > 39
                || login.contains('_')
                || login.contains("--")
            {
                return Err(Failure::bad("Enter a valid GitHub organisation login."));
            }
            path.extend(["organizations", login]);
        }
        path.extend(["settings", "apps", "new"]);
        drop(path);
        url.query_pairs_mut().append_pair("state", state);
        Ok(url)
    }

    fn suggested_name(&self) -> HttpResult<String> {
        match self {
            Self::Organisation { login } => Ok(format!("Matara ({login})")),
            Self::Personal => {
                const SUFFIX_LENGTH: usize = 6;
                let mut suffix = String::with_capacity(SUFFIX_LENGTH);
                while suffix.len() < SUFFIX_LENGTH {
                    let mut bytes = [0; 32];
                    getrandom::fill(&mut bytes).map_err(|_| Failure::internal())?;
                    suffix.extend(
                        bytes
                            .into_iter()
                            .filter(u8::is_ascii_alphabetic)
                            .take(SUFFIX_LENGTH - suffix.len())
                            .map(char::from),
                    );
                }
                Ok(format!("Matara {suffix}"))
            }
        }
    }
}

#[derive(Serialize)]
struct ManifestForm {
    action: String,
    state: String,
    manifest: String,
}

fn make_manifest(
    origin: &str,
    request: &ManifestRequest,
    state: String,
) -> HttpResult<ManifestForm> {
    let action = request.url(&state)?.into();
    let manifest = serde_json::json!({
        "name": request.suggested_name()?,
        "url": origin,
        "redirect_url": format!("{origin}/owner/callback"),
        "public": false,
        "default_events": [],
        "default_permissions": MANIFEST_WRITES.iter().map(|name| (*name, "write")).collect::<BTreeMap<_, _>>(),
    }).to_string();
    Ok(ManifestForm {
        action,
        state,
        manifest,
    })
}

async fn manifest(
    ExtractState(state): ExtractState<State>,
    headers: HeaderMap,
    body: Result<Json<ManifestRequest>, JsonRejection>,
) -> HttpResult<Json<ManifestForm>> {
    let mut sessions = state.sessions.lock().await;
    let session = authenticated(&mut sessions, &state, &headers)?;
    let Json(body) =
        body.map_err(|_| Failure::bad("Choose a personal or organisation account."))?;
    // Release the session lock before waiting for a conversion holding the App lock.
    if state.app.try_lock().map_or(true, |app| app.is_some()) {
        return Err(app_connected());
    }
    let form = make_manifest(&state.origin, &body, random_key()?)?;
    session.pending = Some(Pending {
        state: form.state.clone(),
        expires: Instant::now() + STATE_LIFETIME,
    });
    Ok(Json(form))
}

#[derive(Deserialize)]
struct Callback {
    code: String,
    state: String,
}

fn consume_state(session: &mut Session, actual: &str) -> HttpResult<()> {
    if !session.pending.as_ref().is_some_and(|pending| {
        pending.expires > Instant::now() && matches_key(actual, &pending.state)
    }) {
        return Err(Failure::forbidden());
    }
    session.pending = None;
    Ok(())
}

async fn callback(
    ExtractState(state): ExtractState<State>,
    headers: HeaderMap,
    query: Result<Query<Callback>, QueryRejection>,
) -> HttpResult<Redirect> {
    let query = {
        let mut sessions = state.sessions.lock().await;
        let session = authenticated(&mut sessions, &state, &headers)?;
        let Query(query) = query
            .map_err(|_| Failure::bad("The GitHub callback is missing a valid code or state."))?;
        consume_state(session, &query.state)?;
        query
    };
    if !(1..=256).contains(&query.code.len()) || !query.code.bytes().all(crate::key_byte) {
        return Err(Failure::bad("The GitHub callback code is invalid."));
    }
    // A disconnected browser must not interrupt persistence after conversion.
    tokio::spawn(connect(state, query.code))
        .await
        .map_err(|_| Failure::internal())??;
    Ok(Redirect::to("/"))
}

fn app_connected() -> Failure {
    Failure::conflict("This Extension already has a GitHub App or is connecting one.")
}

async fn connect(state: State, code: String) -> HttpResult<()> {
    let mut current = state.app.lock().await;
    if current.is_some() {
        return Err(app_connected());
    }
    let credentials = state.github.convert_manifest(&code).await?;
    let app = App::from_conversion(credentials).map_err(|_| Failure::upstream())?;
    state.store.save(&app).map_err(|_| Failure::internal())?;
    *current = Some(app);
    Ok(())
}
