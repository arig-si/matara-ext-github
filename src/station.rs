mod cache;

use std::{
    collections::{BTreeMap, BTreeSet},
    num::NonZeroU64,
};

use axum::{
    Json, Router,
    body::to_bytes,
    extract::{Request, State as ExtractState},
    http::{HeaderMap, HeaderValue, StatusCode, header},
    response::{IntoResponse, Response},
    routing::post,
};
use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
use futures_util::{StreamExt, TryStreamExt, stream};
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use uuid::Uuid;

use crate::{
    EXTENSION_KEY, Failure, HttpResult, State,
    github::{Installation, Repository},
    matches_key, single_header,
    storage::App,
};

use cache::CacheKey;
pub(crate) use cache::TokenCache;

const REFUSAL_CONTENT_TYPE: &str = "text/vnd.matara.github-station-refusal; charset=utf-8";

pub(crate) fn routes() -> Router<State> {
    Router::new().route("/token", post(token))
}

#[derive(Deserialize)]
struct Context {
    #[serde(flatten)]
    identity: RunIdentity,
    #[serde(rename = "floor_name")]
    _floor_name: String,
    #[serde(rename = "station_name")]
    _station_name: String,
}

#[derive(Clone, Copy, Eq, Ord, PartialEq, PartialOrd)]
struct WorkId([u8; WorkId::LENGTH]);

impl WorkId {
    const LENGTH: usize = 29;

    fn parse(prefix: &str, value: &str) -> Option<Self> {
        let suffix = value.strip_prefix(prefix)?.strip_prefix('_')?;
        let suffix = suffix.as_bytes();
        let valid = suffix.len() == 26
            && matches!(suffix[0], b'0'..=b'7')
            && suffix[1..].iter().all(|byte| {
                matches!(byte, b'0'..=b'9' | b'a'..=b'h' | b'j' | b'k' | b'm' | b'n' | b'p'..=b't' | b'v'..=b'z')
            });
        valid.then(|| {
            let mut id = [0; Self::LENGTH];
            id.copy_from_slice(value.as_bytes());
            Self(id)
        })
    }
}

impl std::fmt::Display for WorkId {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(std::str::from_utf8(&self.0).unwrap_or_default())
    }
}

fn work_id<'de, D: serde::Deserializer<'de>>(
    deserializer: D,
    prefix: &str,
) -> Result<WorkId, D::Error> {
    let value = String::deserialize(deserializer)?;
    WorkId::parse(prefix, &value)
        .ok_or_else(|| serde::de::Error::custom(format!("invalid {prefix} id")))
}

fn work_order_id<'de, D: serde::Deserializer<'de>>(deserializer: D) -> Result<WorkId, D::Error> {
    work_id(deserializer, "wo")
}

fn work_item_id<'de, D: serde::Deserializer<'de>>(deserializer: D) -> Result<WorkId, D::Error> {
    work_id(deserializer, "wi")
}

#[derive(Clone, Copy, Deserialize, Eq, Ord, PartialEq, PartialOrd)]
struct RunIdentity {
    floor_id: Uuid,
    revision_id: Uuid,
    revision_number: NonZeroU64,
    station_id: Uuid,
    #[serde(deserialize_with = "work_order_id")]
    work_order_id: WorkId,
    #[serde(deserialize_with = "work_item_id")]
    work_item_id: WorkId,
    run: u64,
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, Ord, PartialEq, PartialOrd, Serialize)]
#[serde(rename_all = "lowercase")]
pub(crate) enum Level {
    Read,
    Write,
}

pub(crate) type Permissions = BTreeMap<String, Level>;

pub(crate) const MANIFEST_WRITES: &[&str] = &[
    "actions",
    "checks",
    "contents",
    "issues",
    "pull_requests",
    "workflows",
];

#[derive(Deserialize)]
struct Grant {
    repositories: Vec<String>,
    permissions: Permissions,
}

impl Grant {
    fn validate(&self) -> HttpResult<()> {
        if !(1..=500).contains(&self.repositories.len()) || self.permissions.is_empty() {
            return Err(Failure::bad(
                "Declare 1–500 repositories and at least one repository permission.",
            ));
        }
        let mut seen = BTreeSet::new();
        for full_name in &self.repositories {
            let Some((owner, repo)) = full_name.split_once('/') else {
                return Err(invalid_repository());
            };
            if !valid_login(owner)
                || !(1..=100).contains(&repo.len())
                || matches!(repo, "." | "..")
                || !repo
                    .bytes()
                    .all(|byte| crate::key_byte(byte) || byte == b'.')
                || !seen.insert(full_name.to_ascii_lowercase())
            {
                return Err(invalid_repository());
            }
        }
        for (name, level) in &self.permissions {
            let supported = match name.as_str() {
                "metadata" => *level == Level::Read,
                "workflows" => *level == Level::Write,
                other => MANIFEST_WRITES.contains(&other),
            };
            if !supported {
                return Err(Failure::bad(
                    "The Station declares an unsupported repository permission or level.",
                ));
            }
        }
        Ok(())
    }

    fn require_one_account(&self) -> HttpResult<()> {
        let mut accounts = BTreeMap::<String, Vec<&str>>::new();
        for repository in &self.repositories {
            let (owner, _) = repository.split_once('/').expect("validated repository");
            accounts
                .entry(owner.to_ascii_lowercase())
                .or_default()
                .push(repository);
        }
        if accounts.len() <= 1 {
            return Ok(());
        }
        let groups = accounts
            .into_iter()
            .map(|(owner, mut repositories)| {
                repositories.sort_by_cached_key(|name| name.to_ascii_lowercase());
                format!("{owner} ({})", repositories.join(", "))
            })
            .collect::<Vec<_>>();
        Err(Failure::conflict(format!(
            "One token can cover only one GitHub account. The Station declared repositories in {}.",
            groups.join(", ")
        )))
    }
}

pub(crate) fn valid_login(login: &str) -> bool {
    // Underscores are allowed in enterprise-managed user login names.
    (1..=100).contains(&login.len())
        && login.starts_with(|character: char| character.is_ascii_alphanumeric())
        && login.ends_with(|character: char| character.is_ascii_alphanumeric())
        && login.bytes().all(crate::key_byte)
}

fn invalid_repository() -> Failure {
    Failure::bad("Declare distinct exact GitHub repositories in owner/repo form.")
}

fn proxy_json<T: DeserializeOwned>(headers: &HeaderMap, name: &str) -> Option<T> {
    let encoded = single_header(headers, name)?;
    let bytes = URL_SAFE_NO_PAD.decode(encoded).ok()?;
    // Deserializing a Rust struct can also accept a positional JSON array.
    if bytes.iter().copied().find(|b| !b.is_ascii_whitespace()) != Some(b'{') {
        return None;
    }
    serde_json::from_slice(&bytes).ok()
}

pub(crate) fn disconnected() -> Failure {
    Failure::conflict("Connect a GitHub App on the Extension Owner page first.")
}

async fn token(ExtractState(state): ExtractState<State>, request: Request) -> Response {
    let identity = match authorize(&state, request.headers()) {
        Ok(identity) => identity,
        Err(error) => return refusal(error, None),
    };
    station_token(&state, identity, request).await.map_or_else(
        |error| refusal(error, Some(identity)),
        IntoResponse::into_response,
    )
}

fn refusal(error: Failure, identity: Option<RunIdentity>) -> Response {
    tracing::info!(
        work_item_id = identity.map(|identity| tracing::field::display(identity.work_item_id)),
        run = identity.map(|identity| identity.run),
        status = error.0.as_u16(), reason = %error.1,
        "Station token request rejected"
    );
    let actionable = matches!(error.0, StatusCode::BAD_REQUEST | StatusCode::CONFLICT);
    let mut response = error.into_response();
    if actionable {
        response.headers_mut().insert(
            header::CONTENT_TYPE,
            HeaderValue::from_static(REFUSAL_CONTENT_TYPE),
        );
    }
    response
}

async fn station_token(
    state: &State,
    identity: RunIdentity,
    request: Request,
) -> HttpResult<Json<TokenResponse>> {
    let grant = read_grant(request).await?;
    tracing::info!(
        floor_id = %identity.floor_id, revision_id = %identity.revision_id,
        revision_number = identity.revision_number.get(), station_id = %identity.station_id,
        work_order_id = %identity.work_order_id, work_item_id = %identity.work_item_id,
        run = identity.run, repositories = ?grant.repositories, permissions = %serde_json::json!(grant.permissions),
        "Station requested a GitHub token"
    );
    grant.require_one_account()?;

    tokio::time::timeout(
        std::time::Duration::from_secs(90),
        issue(state, identity, grant),
    )
    .await
    .map_err(|_| Failure::upstream())?
    .map(Json)
}

fn authorize(state: &State, headers: &HeaderMap) -> HttpResult<RunIdentity> {
    if !single_header(headers, EXTENSION_KEY)
        .is_some_and(|value| matches_key(value, &state.station_key))
    {
        return Err(Failure::forbidden());
    }
    let context: Context = proxy_json(headers, "x-matara-context")
        .ok_or_else(|| Failure::bad("The Matara context header is missing or invalid."))?;
    Ok(context.identity)
}

async fn read_grant(request: Request) -> HttpResult<Grant> {
    let grant: Grant = proxy_json(request.headers(), "x-matara-station-data")
        .ok_or_else(|| Failure::bad("The Matara Station data header is missing or invalid."))?;
    if request.uri().query().is_some()
        || !to_bytes(request.into_body(), 0)
            .await
            .is_ok_and(|body| body.is_empty())
    {
        return Err(Failure::bad(
            "The token request must have an empty body and no query.",
        ));
    }

    grant.validate()?;
    Ok(grant)
}

#[derive(Clone, Serialize)]
struct TokenResponse {
    token: String,
    expires_at: String,
    commit_email: String,
}

async fn issue(state: &State, identity: RunIdentity, grant: Grant) -> HttpResult<TokenResponse> {
    let app = state.app.lock().await.clone().ok_or_else(disconnected)?;
    app.connection
        .tokens
        .get_or_issue(CacheKey::new(identity, &grant), || mint(state, &app, grant))
        .await
}

async fn mint(state: &State, app: &App, grant: Grant) -> HttpResult<TokenResponse> {
    let github = &state.github;
    let bearer = app.jwt().map_err(|_| Failure::internal())?;
    let jwt = bearer.as_str();
    let installations = stream::iter(grant.repositories.clone())
        .map(
            move |repository| async move { github.repository_installation(jwt, &repository).await },
        )
        .buffered(8)
        .try_collect::<Vec<_>>()
        .await?;
    let installation = check_installations(&grant, &installations)?;
    // Use metadata-only service credentials to confirm coverage and get stable IDs.
    let available = github.repositories(&bearer, installation.id).await?;
    let scope = narrow(&grant, &available)?;
    let commit_email = crate::storage::bot_email(state, app).await?;
    let minted = github
        .station_token(&bearer, installation.id, &scope)
        .await?;
    Ok(TokenResponse {
        token: minted.token,
        expires_at: minted.expires_at,
        commit_email,
    })
}

fn check_installations<'a>(
    grant: &Grant,
    installations: &'a [Installation],
) -> HttpResult<&'a Installation> {
    let first = installations
        .first()
        .filter(|_| installations.len() == grant.repositories.len())
        .ok_or_else(|| Failure::conflict("Install the GitHub App on every declared repository."))?;
    for (repository, installation) in grant.repositories.iter().zip(installations) {
        let owner = repository.split_once('/').expect("validated repository").0;
        let account = installation
            .account
            .as_ref()
            .filter(|_| matches!(installation.target_type.as_str(), "User" | "Organization"))
            .ok_or_else(|| Failure::conflict(format!(
                "The GitHub App installation covering {repository} cannot issue repository-scoped tokens."
            )))?;
        if !account.login.eq_ignore_ascii_case(owner) {
            return Err(Failure::conflict(format!(
                "GitHub returned the wrong installation account for {repository}."
            )));
        }
        if installation.id == 0 || account.id == 0 {
            return Err(Failure::upstream());
        }
        if installation.id != first.id
            || first
                .account
                .as_ref()
                .is_none_or(|first| account.id != first.id)
        {
            return Err(Failure::conflict(format!(
                "{repository} must use the same GitHub App installation as {}.",
                grant.repositories[0]
            )));
        }
        if installation.suspended_at.is_some() {
            return Err(Failure::conflict(format!(
                "Resume the GitHub App installation covering {repository}."
            )));
        }
        for (permission, level) in &grant.permissions {
            if permission != "metadata"
                && installation
                    .permissions
                    .get(permission)
                    .is_none_or(|allowed| match allowed.as_str() {
                        "write" => false,
                        "read" => *level == Level::Write,
                        _ => true,
                    })
            {
                return Err(Failure::conflict(format!(
                    "The GitHub App installation covering {repository} needs {level} access to {permission}."
                )));
            }
        }
    }
    Ok(first)
}

impl std::fmt::Display for Level {
    fn fmt(&self, output: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        output.write_str(match self {
            Level::Read => "read",
            Level::Write => "write",
        })
    }
}

#[derive(Serialize)]
pub(crate) struct Scope<'a> {
    repository_ids: BTreeSet<u64>,
    permissions: &'a Permissions,
}

impl Scope<'_> {
    pub fn matches_reported(
        &self,
        permissions: Option<&Permissions>,
        repositories: Option<impl Iterator<Item = u64>>,
    ) -> bool {
        permissions.is_none_or(|actual| {
            actual.iter().all(|(name, level)| match name.as_str() {
                "metadata" => *level == Level::Read,
                _ => self.permissions.get(name) == Some(level),
            }) && self
                .permissions
                .iter()
                .all(|(name, level)| name == "metadata" || actual.get(name) == Some(level))
        }) && repositories.is_none_or(|ids| ids.collect::<BTreeSet<_>>() == self.repository_ids)
    }
}

fn narrow<'a>(grant: &'a Grant, available: &[Repository]) -> HttpResult<Scope<'a>> {
    let by_name: BTreeMap<_, _> = available
        .iter()
        .map(|repo| (repo.full_name.to_ascii_lowercase(), repo.id))
        .collect();
    let mut repository_ids = BTreeSet::new();
    for name in &grant.repositories {
        let id = by_name
            .get(&name.to_ascii_lowercase())
            .copied()
            .filter(|id| *id != 0)
            .ok_or_else(|| {
                Failure::conflict(format!(
                    "Give the GitHub App installation access to {name}."
                ))
            })?;
        if !repository_ids.insert(id) {
            return Err(Failure::upstream());
        }
    }
    if repository_ids.is_empty() || grant.permissions.is_empty() {
        return Err(Failure::bad(
            "Declare at least one repository and one repository permission.",
        ));
    }
    Ok(Scope {
        repository_ids,
        permissions: &grant.permissions,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::github::Account;
    use axum::http::StatusCode;
    use serde_json::json;

    fn grant(level: Level) -> Grant {
        Grant {
            repositories: vec!["Team/Core".into(), "team/DOCS".into()],
            permissions: Permissions::from([("contents".into(), level)]),
        }
    }

    fn installation() -> Installation {
        Installation {
            id: 1,
            account: Some(Account {
                id: 2,
                login: "Team".into(),
            }),
            target_type: "Organization".into(),
            suspended_at: None,
            permissions: BTreeMap::from([
                ("contents".into(), "write".into()),
                ("issues".into(), "write".into()),
            ]),
        }
    }

    #[test]
    fn scope_keeps_read_and_uses_only_declared_repository_ids() {
        let grant = grant(Level::Read);
        let installations = [installation(), installation()];
        assert_eq!(
            check_installations(&grant, &installations).ok().unwrap().id,
            1
        );
        let available = [
            Repository {
                id: 17,
                full_name: "TEAM/docs".into(),
            },
            Repository {
                id: 4,
                full_name: "Team/core".into(),
            },
            Repository {
                id: 2,
                full_name: "Team/extra".into(),
            },
        ];
        let scope = narrow(&grant, &available).ok().unwrap();
        assert_eq!(
            serde_json::to_value(&scope).unwrap(),
            json!({"repository_ids": [4, 17], "permissions": {"contents": "read"}})
        );
        let expected = Permissions::from([
            ("contents".into(), Level::Read),
            ("metadata".into(), Level::Read),
        ]);
        let excessive = Permissions::from([("contents".into(), Level::Write)]);
        assert!(scope.matches_reported(Some(&expected), Some([17, 4].into_iter())));
        assert!(!scope.matches_reported(Some(&excessive), Some([17, 4].into_iter())));
        assert!(!scope.matches_reported(Some(&expected), Some([2, 4, 17].into_iter())));
        let missing = narrow(&grant, &available[..1]).err().unwrap();
        assert_eq!(missing.0, StatusCode::CONFLICT);
        assert!(missing.1.contains("Team/Core"));
    }

    #[test]
    fn installation_rejects_missing_mixed_suspended_enterprise_and_insufficient_access() {
        let grant = grant(Level::Write);
        assert_eq!(
            check_installations(&grant, &[]).err().unwrap().0,
            StatusCode::CONFLICT
        );
        let mut installations = [installation(), installation()];
        installations[1].id = 4;
        assert_eq!(
            check_installations(&grant, &installations).err().unwrap().1,
            "team/DOCS must use the same GitHub App installation as Team/Core."
        );

        installations[1] = installation();
        installations[1].account.as_mut().unwrap().login = "different".into();
        assert!(
            check_installations(&grant, &installations)
                .err()
                .unwrap()
                .1
                .contains("wrong installation account")
        );

        installations[1] = installation();
        installations[1].suspended_at = Some("2026-01-01T00:00:00Z".into());
        assert!(
            check_installations(&grant, &installations)
                .err()
                .unwrap()
                .1
                .contains("Resume")
        );

        installations[1] = installation();
        installations[1].target_type = "Enterprise".into();
        assert_eq!(
            check_installations(&grant, &installations).err().unwrap().1,
            "The GitHub App installation covering team/DOCS cannot issue repository-scoped tokens."
        );

        installations[1] = installation();
        installations[1]
            .permissions
            .insert("contents".into(), "read".into());
        assert_eq!(
            check_installations(&grant, &installations).err().unwrap().1,
            "The GitHub App installation covering team/DOCS needs write access to contents."
        );
    }
}
