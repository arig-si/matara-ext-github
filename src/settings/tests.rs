use std::{
    collections::BTreeMap,
    sync::{Arc, Mutex},
};

use axum::{
    Json, Router,
    routing::{get, post},
};
use futures_util::{SinkExt, StreamExt};
use reqwest::{Client, Response, redirect::Policy};
use serde_json::{Value, json};
use tokio_tungstenite::tungstenite::Message;

use crate::{
    Service,
    github::GitHub,
    router,
    tests::{EXTENSION_KEY, PEM, dial, serve},
};

type Storage = Arc<Mutex<BTreeMap<String, Value>>>;

struct Extension {
    address: String,
    nonce: String,
    storage: Storage,
}

impl Extension {
    async fn connected_to_matara() -> Self {
        let github = Router::new()
            .route(
                "/app-manifests/a-code/conversions",
                post(|| async {
                    Json(json!({
                        "id": 48, "slug": "matara-test", "name": "R&D <Matara>",
                        "pem": *PEM, "client_secret": "unused", "webhook_secret": "unused"
                    }))
                }),
            )
            .route(
                "/app/installations",
                get(|| async {
                    Json(json!([{
                        "id": 1, "account": {"id": 2, "login": "arig-si"},
                        "target_type": "Organization", "suspended_at": null, "permissions": {}
                    }]))
                }),
            );
        let github = GitHub::new(&format!("http://{}", serve(github).await)).unwrap();
        let state = Service::new(EXTENSION_KEY.into(), github, None).unwrap();
        let nonce = state.nonce.clone();
        let address = serve(router(Arc::new(state))).await;
        let storage = Storage::default();
        let mut matara = dial(&format!("ws://{address}/matara"), EXTENSION_KEY)
            .await
            .unwrap();
        let initialize = json!({"jsonrpc": "2.0", "id": 1, "method": "initialize", "params": {"protocolVersion": 1}});
        matara
            .send(Message::text(initialize.to_string()))
            .await
            .unwrap();
        matara.next().await.unwrap().unwrap();
        let stored = storage.clone();
        tokio::spawn(async move {
            while let Some(Ok(Message::Text(text))) = matara.next().await {
                let request: Value = serde_json::from_str(&text).unwrap();
                let answer = answer(&mut stored.lock().unwrap(), &request);
                matara
                    .send(Message::text(answer.to_string()))
                    .await
                    .unwrap();
            }
        });
        Self {
            address,
            nonce,
            storage,
        }
    }

    async fn get(&self, path: &str, role: &str) -> Response {
        Client::builder()
            .redirect(Policy::none())
            .build()
            .unwrap()
            .get(format!("http://{}{path}", self.address))
            .bearer_auth(EXTENSION_KEY)
            .header("matara-user-role", role)
            .header("matara-base-url", "https://matara.test/ext/github/")
            .send()
            .await
            .unwrap()
    }

    async fn text(&self, path: &str) -> String {
        self.get(path, "owner").await.text().await.unwrap()
    }
}

fn answer(storage: &mut BTreeMap<String, Value>, request: &Value) -> Value {
    let params = &request["params"];
    let key = params["key"].as_str().unwrap();
    let result = match request["method"].as_str().unwrap() {
        "storage/get" => storage.get(key).cloned().unwrap_or(Value::Null),
        "storage/set" => {
            let entry = json!({"value": params["value"], "secret": params["secret"]});
            storage.insert(key.into(), entry);
            json!({})
        }
        other => panic!("unexpected {other}"),
    };
    json!({"jsonrpc": "2.0", "id": request["id"], "result": result})
}

#[tokio::test]
async fn only_matara_and_owners_reach_the_routes() {
    let extension = Extension::connected_to_matara().await;
    for path in ["/settings", "/connect", "/callback", "/install"] {
        assert_eq!(extension.get(path, "admin").await.status(), 403);
        let without_key = reqwest::get(format!("http://{}{path}", extension.address));
        assert_eq!(without_key.await.unwrap().status(), 401);
    }
}

#[tokio::test]
async fn the_connect_page_posts_a_manifest_to_github() {
    let extension = Extension::connected_to_matara().await;
    let nonce = &extension.nonce;
    let page = extension.text("/connect").await;
    assert!(page.contains(&format!(
        "action=\"https://github.com/settings/apps/new?state={nonce}\""
    )));
    assert!(
        page.contains(
            "&quot;redirect_url&quot;:&quot;https://matara.test/ext/github/callback&quot;"
        )
    );

    let page = extension.text("/connect?organization=arig-si").await;
    assert!(page.contains(&format!(
        "action=\"https://github.com/organizations/arig-si/settings/apps/new?state={nonce}\""
    )));
}

#[tokio::test]
async fn an_owner_connects_an_app_and_installs_it() {
    let extension = Extension::connected_to_matara().await;
    let card = extension.text("/settings").await;
    assert!(card.contains("<button-link href=\"/connect\">"), "{card}");
    assert_eq!(extension.get("/install", "owner").await.status(), 409);

    let forged = "/callback?code=a-code&state=forged";
    assert_eq!(extension.get(forged, "owner").await.status(), 403);
    assert!(extension.storage.lock().unwrap().is_empty());

    let callback = format!("/callback?code=a-code&state={}", extension.nonce);
    let answer = extension.get(&callback, "owner").await;
    assert_eq!(answer.headers()["location"], "/settings");
    assert_eq!(
        json!(*extension.storage.lock().unwrap()),
        json!({
            "app": {
                "value": {"id": 48, "slug": "matara-test", "name": "R&D <Matara>"},
                "secret": false
            },
            "private_key": {"value": *PEM, "secret": true}
        })
    );

    let card = extension.get("/settings", "owner").await;
    assert_eq!(
        card.headers()["content-type"],
        "application/vnd.matara.ui+xml"
    );
    assert_eq!(
        card.text().await.unwrap(),
        "<stack><facts><fact label=\"GitHub App\">R&amp;D &lt;Matara&gt;</fact>\
         <fact label=\"Installed on\">arig-si</fact></facts>\
         <button-link href=\"/install\">Install on more repositories</button-link></stack>"
    );
    let install = extension.get("/install", "owner").await;
    assert_eq!(
        install.headers()["location"],
        "https://github.com/apps/matara-test/installations/new"
    );
}
