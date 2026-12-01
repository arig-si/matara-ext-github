use std::{
    env, fs,
    io::Write,
    num::NonZeroU64,
    os::unix::fs::{DirBuilderExt, PermissionsExt},
    path::{Path, PathBuf},
    sync::Arc,
};

use anyhow::{Context, Result, bail, ensure};
use jsonwebtoken::EncodingKey;
use serde::{Deserialize, Serialize};
use tokio::sync::Mutex;

use crate::{Failure, State, station::TokenCache};

#[derive(Clone, Deserialize, Serialize)]
pub(crate) struct Identity {
    pub id: u64,
    pub slug: String,
    pub name: String,
}

impl Identity {
    fn validate(&self) -> Result<()> {
        ensure!(
            self.id != 0
                && !self.name.trim().is_empty()
                && !self.slug.is_empty()
                && self.slug.len() <= 100
                && self
                    .slug
                    .bytes()
                    .all(|byte| byte.is_ascii_alphanumeric() || byte == b'-'),
            "invalid GitHub App identity"
        );
        Ok(())
    }
}

#[derive(Clone, Deserialize, Serialize)]
struct Credentials {
    #[serde(flatten)]
    pub identity: Identity,
    pem: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    bot_id: Option<u64>,
}

#[derive(Deserialize)]
pub(crate) struct ManifestConversion {
    #[serde(flatten)]
    identity: Identity,
    pem: String,
}

#[derive(Clone)]
pub(crate) struct App {
    credentials: Arc<Credentials>,
    key: Arc<EncodingKey>,
    pub connection: Arc<Connection>,
}

#[derive(Default)]
pub(crate) struct Connection {
    pub tokens: TokenCache,
    bot_lookup: Mutex<()>,
}

impl App {
    pub fn from_conversion(conversion: ManifestConversion) -> Result<Self> {
        Self::from_credentials(Credentials {
            identity: conversion.identity,
            pem: conversion.pem,
            bot_id: None,
        })
    }

    fn from_credentials(credentials: Credentials) -> Result<Self> {
        credentials.identity.validate()?;
        ensure!(credentials.bot_id != Some(0), "invalid GitHub bot identity");
        let key = EncodingKey::from_rsa_pem(credentials.pem.as_bytes())
            .context("invalid GitHub App RSA private key")?;
        let app = Self {
            credentials: Arc::new(credentials),
            key: Arc::new(key),
            connection: Arc::default(),
        };
        // Parsing the PEM alone does not prove that it contains a usable private key.
        app.jwt().context("invalid GitHub App RSA private key")?;
        Ok(app)
    }

    pub fn jwt(&self) -> Result<String> {
        crate::github::jwt(self.identity().id, &self.key)
    }

    pub fn identity(&self) -> &Identity {
        &self.credentials.identity
    }

    pub fn bot_id(&self) -> Option<u64> {
        self.credentials.bot_id
    }
}

pub(crate) struct Store(PathBuf);

impl Store {
    pub fn open(path: impl AsRef<Path>) -> Result<Self> {
        let path = path.as_ref();
        if !path.exists() {
            fs::DirBuilder::new().mode(0o700).create(path)?;
        }
        let metadata = fs::symlink_metadata(path)?;
        ensure!(metadata.is_dir(), "the data path must be a directory");
        fs::set_permissions(path, fs::Permissions::from_mode(0o700))
            .context("cannot secure the Extension data directory")?;
        Ok(Self(path.to_owned()))
    }

    fn path(&self) -> PathBuf {
        self.0.join("app.json")
    }

    pub fn load(&self) -> Result<Option<App>> {
        let metadata = match fs::symlink_metadata(self.path()) {
            Ok(metadata) => metadata,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(error) => return Err(error.into()),
        };
        ensure!(
            metadata.is_file() && metadata.permissions().mode() & 0o777 == 0o600,
            "the GitHub App credentials must be a private regular file (0600)"
        );
        let file = fs::File::open(self.path())?;
        let credentials = serde_json::from_reader(file)
            .map_err(|_| anyhow::anyhow!("invalid stored GitHub App credentials"))?;
        Ok(Some(App::from_credentials(credentials)?))
    }

    pub fn save(&self, app: &App) -> Result<()> {
        let mut temporary = tempfile::NamedTempFile::new_in(&self.0)?;
        temporary
            .as_file()
            .set_permissions(fs::Permissions::from_mode(0o600))?;
        serde_json::to_writer(&mut temporary, &*app.credentials)?;
        temporary.flush()?;
        temporary.as_file().sync_all()?;
        temporary.persist(self.path())?;
        // The renamed file is already authoritative. Report a directory sync
        // failure without allowing a second App to overwrite it in this process.
        if fs::File::open(&self.0)
            .and_then(|directory| directory.sync_all())
            .is_err()
        {
            tracing::error!("Could not sync the Extension data directory");
        }
        Ok(())
    }
}

pub(crate) async fn configure_existing(state: &State) -> Result<()> {
    let (id, file) = match (
        env::var("MATARA_GITHUB_APP_ID"),
        env::var_os("MATARA_GITHUB_APP_PRIVATE_KEY_FILE"),
    ) {
        (Err(env::VarError::NotPresent), None) => return Ok(()),
        (Ok(id), Some(file)) => (
            id.parse::<NonZeroU64>()
                .context("invalid GitHub App ID")?
                .get(),
            file,
        ),
        _ => bail!("configure both MATARA_GITHUB_APP_ID and MATARA_GITHUB_APP_PRIVATE_KEY_FILE"),
    };
    let pem = fs::read_to_string(file).context("cannot read configured GitHub App private key")?;
    let mut current = state.app.lock().await;
    if let Some(app) = current.as_ref() {
        ensure!(
            app.identity().id == id,
            "configured and stored App IDs disagree"
        );
        if app.credentials.pem == pem {
            return Ok(());
        }
    }

    let key =
        EncodingKey::from_rsa_pem(pem.as_bytes()).context("invalid GitHub App RSA private key")?;
    let bearer = crate::github::jwt(id, &key).context("invalid GitHub App RSA private key")?;
    let identity = state
        .github
        .app_identity(&bearer)
        .await
        .map_err(|_| anyhow::anyhow!("could not verify the configured GitHub App"))?;
    ensure!(
        identity.id == id,
        "configured and authenticated App IDs disagree"
    );
    if let Some(app) = current.as_ref() {
        ensure!(
            app.identity().slug == identity.slug,
            "stored and authenticated App slugs disagree"
        );
    }
    let app = App::from_credentials(Credentials {
        identity,
        pem,
        bot_id: current.as_ref().and_then(App::bot_id),
    })?;
    state.store.save(&app)?;
    *current = Some(app);
    Ok(())
}

pub(crate) fn commit_email(slug: &str, bot_id: u64) -> String {
    format!("{bot_id}+{slug}[bot]@users.noreply.github.com")
}

pub(crate) async fn bot_email(state: &State, app: &App) -> Result<String, Failure> {
    let slug = &app.identity().slug;
    if let Some(id) = app.bot_id() {
        return Ok(commit_email(slug, id));
    }

    // Only the first bot ID lookup for this connection needs coordination.
    let _lookup = app.connection.bot_lookup.lock().await;
    let current = state.app.lock().await;
    let connected = |current: &App| Arc::ptr_eq(&app.connection, &current.connection);
    let current_app = current
        .as_ref()
        .filter(|current| connected(current))
        .ok_or_else(crate::station::disconnected)?;
    if let Some(id) = current_app.bot_id() {
        return Ok(commit_email(slug, id));
    }
    drop(current);

    let id = state.github.bot_id(app.identity()).await?;
    let mut current = state.app.lock().await;
    let current_app = current
        .as_mut()
        .filter(|current| connected(current))
        .ok_or_else(crate::station::disconnected)?;
    let mut updated = current_app.clone();
    Arc::make_mut(&mut updated.credentials).bot_id = Some(id);
    state
        .store
        .save(&updated)
        .map_err(|_| Failure::internal())?;
    *current_app = updated;
    Ok(commit_email(slug, id))
}

#[cfg(test)]
mod tests {
    use super::*;
    use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
    use rand::{SeedableRng, rngs::StdRng};
    use rsa::{RsaPrivateKey, pkcs1::EncodeRsaPrivateKey};

    #[test]
    fn credentials_and_bot_identity_survive_restart_with_private_modes() {
        let directory = tempfile::tempdir().unwrap();
        let store = Store::open(directory.path().join("data")).unwrap();
        assert!(store.load().unwrap().is_none());
        let mut rng = StdRng::seed_from_u64(37);
        let pem = RsaPrivateKey::new(&mut rng, 2048)
            .unwrap()
            .to_pkcs1_pem(Default::default())
            .unwrap()
            .to_string();
        let identity_json = serde_json::json!({
            "id": 48, "slug": "matara-test", "name": "Matara Test"
        });
        let existing_identity: Identity = serde_json::from_value(identity_json.clone()).unwrap();
        assert_eq!(existing_identity.name, "Matara Test");
        let mut conversion_json = identity_json;
        conversion_json["pem"] = serde_json::Value::String(pem);
        let mut app =
            App::from_conversion(serde_json::from_value(conversion_json).unwrap()).unwrap();
        Arc::make_mut(&mut app.credentials).bot_id = Some(79);
        store.save(&app).unwrap();
        assert_eq!(
            fs::metadata(store.path()).unwrap().permissions().mode() & 0o777,
            0o600
        );
        assert_eq!(
            fs::metadata(&store.0).unwrap().permissions().mode() & 0o777,
            0o700
        );

        let loaded = Store::open(&store.0).unwrap().load().unwrap().unwrap();
        assert_eq!(loaded.identity().id, 48);
        assert_eq!(loaded.identity().name, "Matara Test");
        assert_eq!(
            commit_email(&loaded.identity().slug, loaded.bot_id().unwrap()),
            "79+matara-test[bot]@users.noreply.github.com"
        );
        let jwt = loaded.jwt().unwrap();
        let mut segments = jwt.split('.');
        let decoded = |part: &str| -> serde_json::Value {
            serde_json::from_slice(&URL_SAFE_NO_PAD.decode(part).unwrap()).unwrap()
        };
        assert_eq!(decoded(segments.next().unwrap())["alg"], "RS256");
        let claims = decoded(segments.next().unwrap());
        assert_eq!(claims["iss"], "48");
        assert_eq!(
            claims["exp"].as_u64().unwrap() - claims["iat"].as_u64().unwrap(),
            600
        );
    }
}
