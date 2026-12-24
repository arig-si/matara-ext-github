use std::time::Duration;

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use time::{OffsetDateTime, format_description::well_known::Rfc3339};

use crate::{
    Failure, State,
    app::{self, App},
    extension::{Matara, RpcError, UNKNOWN_WORKBENCH},
    grant::{self, Credentials, Grant},
};

const INSTALL_GH: &str = include_str!("workbench/install-gh.sh");
const LOGIN: &str = include_str!("workbench/login.sh");
const GIT: &str = include_str!("workbench/git.sh");

const INSTALL_TIMEOUT: Duration = Duration::from_secs(10 * 60);
const CONFIGURE_TIMEOUT: Duration = Duration::from_secs(2 * 60);
const ANSWER_MARGIN: Duration = Duration::from_secs(30);
const TIMER_TIMEOUT: Duration = Duration::from_secs(30);
const RENEW_AFTER: Duration = Duration::from_secs(50 * 60);
const ERROR_LINES: usize = 5;
const ERROR_CHARACTERS: usize = 1000;

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Prepare {
    workbench_id: String,
    work_item_id: String,
    floor: Floor,
    revision: Revision,
    station: String,
    configuration: Value,
}

#[derive(Deserialize)]
struct Floor {
    id: String,
    name: String,
}

#[derive(Deserialize)]
struct Revision {
    id: String,
    number: u64,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Fired {
    timer_id: String,
    payload: Payload,
}

#[derive(Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
struct Payload {
    workbench_id: String,
    configuration: Value,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Execution {
    exit_code: i64,
    stderr: String,
}

pub(crate) async fn prepare(
    state: &State,
    matara: &Matara,
    params: Value,
) -> Result<Value, RpcError> {
    let request: Prepare = serde_json::from_value(params)
        .map_err(|_| RpcError::invalid_params("Matara sent an unreadable workbench/prepare."))?;
    if request
        .configuration
        .as_object()
        .is_some_and(serde_json::Map::is_empty)
    {
        return Ok(json!({}));
    }
    set_up(state, matara, request).await.map_err(|error| {
        tracing::warn!(reason = %error.message, "Could not prepare the Workbench");
        RpcError::internal(error.message)
    })
}

async fn set_up(state: &State, matara: &Matara, request: Prepare) -> Result<Value, RpcError> {
    let grant = Grant::parse(&request.configuration)?;
    tracing::info!(
        workbench_id = %request.workbench_id, work_item_id = %request.work_item_id,
        floor_id = %request.floor.id, revision_id = %request.revision.id,
        revision_number = request.revision.number, station = ?request.station,
        repositories = ?grant.repositories, permissions = %json!(grant.permissions),
        "Preparing a Workbench for GitHub"
    );
    let app = app::connected(state, matara)
        .await?
        .ok_or_else(Failure::disconnected)?;
    let workbench = &request.workbench_id;
    let installed = exec(
        matara,
        workbench,
        INSTALL_GH.to_owned(),
        json!({}),
        INSTALL_TIMEOUT,
    )
    .await?;
    succeeded(installed, "Installing gh", None)?;

    let (credentials, renew_at) = mint(state, &app, &grant).await?;
    let name = commit_name(
        &request.floor.name,
        request.revision.number,
        &request.station,
    );
    let configured = exec(
        matara,
        workbench,
        [LOGIN, GIT].concat(),
        json!({
            "MATARA_GITHUB_TOKEN": credentials.token,
            "MATARA_GITHUB_LOGIN": credentials.login,
            "MATARA_GITHUB_COMMIT_NAME": name,
            "MATARA_GITHUB_COMMIT_EMAIL": credentials.commit_email,
        }),
        CONFIGURE_TIMEOUT,
    )
    .await?;
    succeeded(
        configured,
        "Setting up gh and Git",
        Some(&credentials.token),
    )?;

    create_timer(
        matara,
        renew_at,
        Payload {
            workbench_id: request.workbench_id,
            configuration: json!(grant),
        },
    )
    .await?;
    Ok(json!({}))
}

pub(crate) async fn renew(
    state: &State,
    matara: &Matara,
    params: Value,
) -> Result<Value, RpcError> {
    let fired: Fired = serde_json::from_value(params)
        .map_err(|_| RpcError::invalid_params("Matara sent an unreadable timer/fired."))?;
    let workbench_id = fired.payload.workbench_id.clone();
    let handled = state.timers.handled(&fired.timer_id);
    let mut handled = handled.lock().await;
    if *handled {
        return Ok(json!({}));
    }
    let renewed = match refresh(state, matara, fired.payload).await {
        Ok(()) => {
            tracing::info!(%workbench_id, "Renewed the GitHub token");
            Ok(json!({}))
        }
        Err(error) if error.code == UNKNOWN_WORKBENCH => {
            tracing::info!(%workbench_id, "The Workbench is gone; stopped renewing its GitHub token");
            Ok(json!({}))
        }
        Err(error) => {
            tracing::warn!(%workbench_id, reason = %error.message, "Could not renew the GitHub token");
            Err(error)
        }
    };
    *handled = renewed.is_ok();
    renewed
}

async fn refresh(state: &State, matara: &Matara, payload: Payload) -> Result<(), RpcError> {
    let grant = Grant::parse(&payload.configuration)?;
    let app = app::connected(state, matara)
        .await?
        .ok_or_else(Failure::disconnected)?;
    let (credentials, renew_at) = mint(state, &app, &grant).await?;
    let written = exec(
        matara,
        &payload.workbench_id,
        LOGIN.to_owned(),
        json!({
            "MATARA_GITHUB_TOKEN": credentials.token,
            "MATARA_GITHUB_LOGIN": credentials.login,
        }),
        CONFIGURE_TIMEOUT,
    )
    .await?;
    succeeded(
        written,
        "Writing the GitHub token",
        Some(&credentials.token),
    )?;
    create_timer(matara, renew_at, payload).await
}

async fn mint(
    state: &State,
    app: &App,
    grant: &Grant,
) -> Result<(Credentials, OffsetDateTime), RpcError> {
    let renew_at = OffsetDateTime::now_utc() + RENEW_AFTER;
    Ok((grant::mint(state, app, grant).await?, renew_at))
}

async fn exec(
    matara: &Matara,
    workbench_id: &str,
    script: String,
    env: Value,
    timeout: Duration,
) -> Result<Execution, RpcError> {
    let reply = matara
        .request(
            "workbench/exec",
            json!({
                "workbenchId": workbench_id,
                "command": ["sh", "-s"],
                "stdin": script,
                "env": env,
                "timeoutMs": timeout.as_millis() as u64,
            }),
            timeout + ANSWER_MARGIN,
        )
        .await
        .map_err(|error| failed("workbench/exec", error))?;
    serde_json::from_value(reply)
        .map_err(|_| RpcError::internal("Matara sent an unreadable workbench/exec result."))
}

async fn create_timer(
    matara: &Matara,
    at: OffsetDateTime,
    payload: Payload,
) -> Result<(), RpcError> {
    let at = at
        .replace_nanosecond(0)
        .ok()
        .and_then(|at| at.format(&Rfc3339).ok())
        .ok_or_else(|| RpcError::internal("Could not work out when to renew the GitHub token."))?;
    matara
        .request(
            "timer/create",
            json!({"at": at, "payload": payload}),
            TIMER_TIMEOUT,
        )
        .await
        .map_err(|error| failed("timer/create", error))?;
    Ok(())
}

fn failed(method: &str, error: RpcError) -> RpcError {
    RpcError {
        code: error.code,
        message: format!("{method} failed: {}", error.message),
    }
}

fn succeeded(execution: Execution, what: &str, token: Option<&str>) -> Result<(), RpcError> {
    if execution.exit_code == 0 {
        return Ok(());
    }
    let stderr = match token {
        Some(token) => execution.stderr.replace(token, "[token]"),
        None => execution.stderr,
    };
    let mut lines: Vec<_> = stderr
        .lines()
        .rev()
        .filter(|line| !line.trim().is_empty())
        .take(ERROR_LINES)
        .collect();
    lines.reverse();
    let tail = lines.join("\n");
    let skipped = tail.chars().count().saturating_sub(ERROR_CHARACTERS);
    let tail: String = tail.chars().skip(skipped).collect();
    Err(RpcError::internal(if tail.is_empty() {
        format!(
            "{what} failed in the Workbench with exit code {}.",
            execution.exit_code
        )
    } else {
        format!("{what} failed in the Workbench: {tail}")
    }))
}

fn commit_name(floor: &str, revision: u64, station: &str) -> String {
    let slug = floor
        .to_ascii_lowercase()
        .split(|character: char| !character.is_ascii_alphanumeric())
        .filter(|part| !part.is_empty())
        .collect::<Vec<_>>()
        .join("-");
    let slug = if slug.is_empty() { "floor" } else { &slug };
    format!("{slug}-r{revision}-{station}")
}

#[cfg(test)]
mod payload_tests {
    use super::*;

    #[test]
    fn the_largest_grant_fits_in_a_timer_payload() {
        let repositories: Vec<_> = (0..50)
            .map(|n| format!("{}/{n:0>100}", "o".repeat(100)))
            .collect();
        let grant = Grant::parse(&json!({
            "repositories": repositories,
            "permissions": {
                "actions": "write", "checks": "write", "contents": "write", "issues": "write",
                "metadata": "read", "pull_requests": "write", "workflows": "write"
            }
        }))
        .ok()
        .unwrap();
        let payload = Payload {
            workbench_id: "wb_01h455vb4pex5vsknk084sn02q".into(),
            configuration: json!(grant),
        };
        let bytes = serde_json::to_vec(&payload).unwrap().len();
        println!("{bytes}");
        assert!(bytes < 16 * 1024, "{bytes}");
    }
}

#[cfg(test)]
mod tests;
