use std::{env, fs};

use anyhow::{Context, Result, bail};
use jsonwebtoken::EncodingKey;
use serde::{Deserialize, Serialize};
use serde_json::json;

use crate::{Failure, HttpResult, State, extension::Matara, github::GitHub};

const IDENTITY: &str = "app";
const PRIVATE_KEY: &str = "private_key";

#[derive(Clone, Deserialize, Serialize)]
pub(crate) struct Identity {
    pub id: u64,
    pub slug: String,
    pub name: String,
}

#[derive(Deserialize)]
pub(crate) struct ManifestConversion {
    #[serde(flatten)]
    identity: Identity,
    pem: String,
}

#[derive(Clone)]
pub(crate) struct App {
    pub identity: Identity,
    key: EncodingKey,
}

impl App {
    pub fn new(identity: Identity, pem: &str) -> Result<Self> {
        let key = EncodingKey::from_rsa_pem(pem.as_bytes())
            .context("invalid GitHub App RSA private key")?;
        Ok(Self { identity, key })
    }

    pub fn jwt(&self) -> Result<String> {
        crate::github::jwt(self.identity.id, &self.key)
    }
}

pub(crate) async fn configured(github: &GitHub) -> Result<Option<App>> {
    let (id, file) = match (
        env::var("MATARA_GITHUB_APP_ID"),
        env::var("MATARA_GITHUB_APP_PRIVATE_KEY_FILE"),
    ) {
        (Err(env::VarError::NotPresent), Err(env::VarError::NotPresent)) => return Ok(None),
        (Ok(id), Ok(file)) => (id.parse().context("invalid GitHub App ID")?, file),
        _ => bail!("configure both MATARA_GITHUB_APP_ID and MATARA_GITHUB_APP_PRIVATE_KEY_FILE"),
    };
    let pem = fs::read_to_string(file).context("cannot read configured GitHub App private key")?;
    let key =
        EncodingKey::from_rsa_pem(pem.as_bytes()).context("invalid GitHub App RSA private key")?;
    let identity = github
        .app_identity(&crate::github::jwt(id, &key)?)
        .await
        .map_err(|_| anyhow::anyhow!("could not verify the configured GitHub App"))?;
    Ok(Some(App { identity, key }))
}

pub(crate) async fn connected(state: &State, matara: &Matara) -> HttpResult<Option<App>> {
    if let Some(app) = &state.configured_app {
        return Ok(Some(app.clone()));
    }
    let Some(identity) = matara.stored(IDENTITY).await? else {
        return Ok(None);
    };
    let Some(pem) = matara.stored::<String>(PRIVATE_KEY).await? else {
        return Ok(None);
    };
    let app = App::new(identity, &pem).map_err(|_| Failure::internal())?;
    Ok(Some(app))
}

pub(crate) async fn store(matara: &Matara, conversion: ManifestConversion) -> HttpResult<()> {
    matara
        .store(PRIVATE_KEY, json!(conversion.pem), true)
        .await?;
    matara
        .store(IDENTITY, json!(conversion.identity), false)
        .await?;
    Ok(())
}
