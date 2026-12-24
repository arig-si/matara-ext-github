use std::{
    collections::{BTreeMap, BTreeSet},
    time::Duration,
};

use futures_util::{StreamExt, TryStreamExt, stream};
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::{
    Failure, HttpResult, State,
    github::{Installation, Repository},
    storage::App,
};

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

const MAX_REPOSITORIES: usize = 50;

#[derive(Deserialize, Serialize)]
pub(crate) struct Grant {
    pub repositories: Vec<String>,
    pub permissions: Permissions,
}

impl Grant {
    pub fn parse(configuration: &Value) -> HttpResult<Self> {
        let grant = Self::deserialize(configuration).map_err(|_| {
            Failure::bad(
                "The Station's configuration must have a repositories list of owner/repo names and a permissions map of read or write levels.",
            )
        })?;
        grant.validate()?;
        grant.require_one_account()?;
        Ok(grant)
    }

    fn validate(&self) -> HttpResult<()> {
        if !(1..=MAX_REPOSITORIES).contains(&self.repositories.len()) || self.permissions.is_empty()
        {
            return Err(Failure::bad(format!(
                "Declare 1–{MAX_REPOSITORIES} repositories and at least one repository permission."
            )));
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

pub(crate) fn disconnected() -> Failure {
    Failure::conflict("Connect a GitHub App on the Extension Owner page first.")
}

pub(crate) async fn connected_app(state: &State) -> HttpResult<App> {
    state.app.lock().await.clone().ok_or_else(disconnected)
}

pub(crate) struct Credentials {
    pub token: String,
    pub login: String,
    pub commit_email: String,
}

pub(crate) async fn mint(state: &State, app: &App, grant: &Grant) -> HttpResult<Credentials> {
    tokio::time::timeout(Duration::from_secs(90), issue(state, app, grant))
        .await
        .map_err(|_| Failure::upstream())?
}

async fn issue(state: &State, app: &App, grant: &Grant) -> HttpResult<Credentials> {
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
    let installation = check_installations(grant, &installations)?;
    // Use metadata-only service credentials to confirm coverage and get stable IDs.
    let available = github.repositories(&bearer, installation.id).await?;
    let scope = narrow(grant, &available)?;
    let commit_email = crate::storage::bot_email(state, app).await?;
    let minted = github
        .station_token(&bearer, installation.id, &scope)
        .await?;
    Ok(Credentials {
        token: minted.token,
        login: format!("{}[bot]", app.identity().slug),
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
    fn a_station_declares_at_most_fifty_repositories() {
        let declare = |count: usize| {
            let repositories: Vec<_> = (0..count).map(|n| format!("team/repo-{n}")).collect();
            Grant::parse(
                &json!({"repositories": repositories, "permissions": {"contents": "read"}}),
            )
        };
        assert!(declare(50).is_ok());
        assert_eq!(
            declare(51).err().unwrap().1,
            "Declare 1–50 repositories and at least one repository permission."
        );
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
