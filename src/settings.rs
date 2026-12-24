use std::collections::BTreeMap;

use axum::{
    Router,
    extract::{Query, Request, State as ExtractState},
    http::{HeaderMap, header},
    middleware::{self, Next},
    response::{IntoResponse, Redirect, Response},
    routing::get,
};
use maud::{DOCTYPE, Html, html};
use reqwest::Url;
use serde::Deserialize;
use serde_json::json;

use crate::{Failure, HttpResult, State, app, grant::MANIFEST_WRITES};

pub(crate) fn routes() -> Router<State> {
    Router::new()
        .route("/settings", get(settings))
        .route("/connect", get(connect))
        .route("/callback", get(callback))
        .route("/install", get(install))
        .route_layer(middleware::from_fn(owners_only))
}

async fn owners_only(request: Request, next: Next) -> HttpResult<Response> {
    if request
        .headers()
        .get("matara-user-role")
        .is_none_or(|role| role != "owner")
    {
        return Err(Failure::forbidden());
    }
    Ok(next.run(request).await)
}

async fn settings(ExtractState(state): ExtractState<State>) -> HttpResult<impl IntoResponse> {
    let card = match app::connected(&state, &*state.matara()?).await? {
        None => html! {
            stack {
                text { "Connect a GitHub App to give Stations access to repositories." }
                button-link href="/connect" { "Connect a GitHub App" }
            }
        },
        Some(app) => {
            let bearer = app.jwt().map_err(|_| Failure::internal())?;
            let installations = state.github.installations(&bearer).await?;
            html! {
                stack {
                    facts {
                        fact label="GitHub App" { (app.identity.name) }
                        @for account in installations.iter().filter_map(|one| one.account.as_ref()) {
                            fact label="Installed on" { (account.login) }
                        }
                    }
                    button-link href="/install" { "Install on more repositories" }
                }
            }
        }
    };
    Ok((
        [(header::CONTENT_TYPE, "application/vnd.matara.ui+xml")],
        card.into_string(),
    ))
}

#[derive(Deserialize)]
struct Connect {
    organization: Option<String>,
}

async fn connect(
    ExtractState(state): ExtractState<State>,
    Query(Connect { organization }): Query<Connect>,
    headers: HeaderMap,
) -> HttpResult<Html> {
    let base = headers
        .get("matara-base-url")
        .and_then(|value| value.to_str().ok())
        .ok_or_else(|| Failure::bad("Open this page from Matara."))?;
    let manifest = json!({
        "url": base,
        "redirect_url": format!("{base}callback"),
        "public": false,
        "default_events": [],
        "default_permissions": MANIFEST_WRITES.iter().map(|name| (*name, "write")).collect::<BTreeMap<_, _>>(),
    });
    let mut action = Url::parse("https://github.com").expect("GitHub URL");
    action
        .path_segments_mut()
        .expect("GitHub URL has a path")
        .extend(
            organization
                .iter()
                .flat_map(|login| ["organizations", login]),
        )
        .extend(["settings", "apps", "new"]);
    action.query_pairs_mut().append_pair("state", &state.nonce);
    Ok(html! {
        (DOCTYPE)
        html lang="en" {
            head {
                meta charset="utf-8";
                meta name="viewport" content="width=device-width, initial-scale=1";
                title { "Connect a GitHub App" }
                style { "body { font: 1rem/1.5 system-ui; max-width: 40rem; margin: 3rem auto; padding: 0 1rem }" }
            }
            body {
                h1 { "Connect a GitHub App" }
                p { "GitHub asks for the App's name and creates it. Then install it on the repositories your Stations use." }
                form method="post" action=(action) {
                    input type="hidden" name="manifest" value=(manifest);
                    button {
                        "Create the App in "
                        @if let Some(login) = &organization { (login) } @else { "your personal account" }
                    }
                }
                @if organization.is_none() {
                    form {
                        p {
                            label { "Or in an organization: " input name="organization" required; }
                            " "
                            button { "Continue" }
                        }
                    }
                }
            }
        }
    })
}

#[derive(Deserialize)]
struct Callback {
    code: String,
    state: String,
}

async fn callback(
    ExtractState(state): ExtractState<State>,
    Query(query): Query<Callback>,
) -> HttpResult<Redirect> {
    if query.state != state.nonce {
        return Err(Failure::forbidden());
    }
    let conversion = state.github.convert_manifest(&query.code).await?;
    app::store(&*state.matara()?, conversion).await?;
    Ok(Redirect::to("/settings"))
}

async fn install(ExtractState(state): ExtractState<State>) -> HttpResult<Redirect> {
    let app = app::connected(&state, &*state.matara()?)
        .await?
        .ok_or_else(Failure::disconnected)?;
    Ok(Redirect::to(&format!(
        "https://github.com/apps/{}/installations/new",
        app.identity.slug
    )))
}

#[cfg(test)]
mod tests;
