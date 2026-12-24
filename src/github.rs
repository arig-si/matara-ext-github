use std::{
    collections::{BTreeMap, BTreeSet},
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use jsonwebtoken::{Algorithm, EncodingKey, Header};
use reqwest::{Client, Response, StatusCode, Url, header};
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use time::{OffsetDateTime, format_description::well_known::Rfc3339};

use crate::{
    Failure, HttpResult,
    app::{Identity, ManifestConversion},
    grant::{Permissions, Scope},
};

pub(crate) const API: &str = "https://api.github.com";
const MAX_PAGES: usize = 100;

#[derive(Serialize)]
struct Claims {
    iat: u64,
    exp: u64,
    iss: String,
}

pub(crate) fn jwt(app_id: u64, key: &EncodingKey) -> anyhow::Result<String> {
    let now = SystemTime::now().duration_since(UNIX_EPOCH)?.as_secs();
    let claims = Claims {
        iat: now.saturating_sub(60),
        exp: now + 9 * 60,
        iss: app_id.to_string(),
    };
    Ok(jsonwebtoken::encode(
        &Header::new(Algorithm::RS256),
        &claims,
        key,
    )?)
}

pub(crate) struct GitHub {
    client: Client,
    api: String,
}

#[derive(Deserialize)]
pub(crate) struct Installation {
    pub id: u64,
    pub account: Option<Account>,
    pub target_type: String,
    pub suspended_at: Option<String>,
    pub permissions: BTreeMap<String, String>,
}

#[derive(Deserialize)]
pub(crate) struct Account {
    pub id: u64,
    pub login: String,
}

#[derive(Deserialize)]
pub(crate) struct Repository {
    pub id: u64,
    pub full_name: String,
}

#[derive(Deserialize)]
struct Repositories {
    repositories: Vec<Repository>,
}

#[derive(Deserialize)]
struct NumericId {
    id: u64,
}

#[derive(Deserialize)]
pub(crate) struct Minted {
    pub token: String,
    pub expires_at: String,
    permissions: Option<Permissions>,
    repositories: Option<Vec<NumericId>>,
}

impl GitHub {
    pub fn new(api: &str) -> anyhow::Result<Self> {
        let mut headers = header::HeaderMap::new();
        headers.insert(
            header::ACCEPT,
            header::HeaderValue::from_static("application/vnd.github+json"),
        );
        headers.insert(
            "x-github-api-version",
            header::HeaderValue::from_static("2022-11-28"),
        );
        let client = Client::builder()
            .default_headers(headers)
            .user_agent(concat!("matara-ext-github/", env!("CARGO_PKG_VERSION")))
            .redirect(reqwest::redirect::Policy::none())
            .retry(reqwest::retry::never())
            .connect_timeout(Duration::from_secs(5))
            .timeout(Duration::from_secs(15))
            .build()?;
        Ok(Self {
            client,
            api: api.to_owned(),
        })
    }

    pub async fn app_identity(&self, bearer: &str) -> HttpResult<Identity> {
        decode(
            self.client
                .get(self.url(&["app"]))
                .bearer_auth(bearer)
                .send()
                .await
                .map_err(|_| Failure::upstream())?,
        )
        .await
    }

    pub async fn convert_manifest(&self, code: &str) -> HttpResult<ManifestConversion> {
        decode(
            self.client
                .post(self.url(&["app-manifests", code, "conversions"]))
                .send()
                .await
                .map_err(|_| Failure::upstream())?,
        )
        .await
    }

    pub async fn bot_id(&self, token: &str, app: &Identity) -> HttpResult<u64> {
        let url = format!("{}/users/{}%5Bbot%5D", self.api, app.slug);
        let bot: NumericId = decode(
            self.client
                .get(url)
                .bearer_auth(token)
                .send()
                .await
                .map_err(|_| Failure::upstream())?,
        )
        .await?;
        Ok(bot.id)
    }

    pub async fn repository_installation(
        &self,
        bearer: &str,
        repository: &str,
    ) -> HttpResult<Installation> {
        let (owner, name) = repository.split_once('/').expect("validated repository");
        let response = self
            .client
            .get(self.url(&["repos", owner, name, "installation"]))
            .bearer_auth(bearer)
            .send()
            .await
            .map_err(|_| Failure::upstream())?;
        if response.status() == StatusCode::NOT_FOUND {
            return Err(Failure::conflict(format!(
                "Install the GitHub App and give it access to {repository}."
            )));
        }
        decode(response).await
    }

    pub async fn station_token(
        &self,
        bearer: &str,
        installation: u64,
        scope: &Scope<'_>,
    ) -> HttpResult<Minted> {
        let response = self
            .client
            .post(self.token_url(installation))
            .bearer_auth(bearer)
            .json(scope)
            .send()
            .await
            .map_err(|_| Failure::upstream())?;
        if matches!(
            response.status(),
            StatusCode::UNPROCESSABLE_ENTITY | StatusCode::NOT_FOUND
        ) {
            return Err(Failure::conflict(
                "GitHub refused the requested repository scope. Check the App installation and its repository permissions.",
            ));
        }
        let minted: Minted = decode(response).await?;
        // GitHub may include the effective selectors alongside the token.
        // Treat any reported scope that disagrees with the request as a failure.
        if !scope.matches_reported(
            minted.permissions.as_ref(),
            minted
                .repositories
                .as_ref()
                .map(|repos| repos.iter().map(|repo| repo.id)),
        ) || minted.token.trim().is_empty()
            || OffsetDateTime::parse(&minted.expires_at, &Rfc3339).is_err()
        {
            return Err(Failure::upstream());
        }
        Ok(minted)
    }

    pub async fn installations(&self, bearer: &str) -> HttpResult<Vec<Installation>> {
        self.pages(
            self.page_url(&["app", "installations"]),
            bearer,
            |page: Vec<Installation>| page,
        )
        .await
    }

    pub async fn repositories(
        &self,
        bearer: &str,
        installation: u64,
    ) -> HttpResult<Vec<Repository>> {
        // This broad repository selector is only for a service-internal
        // metadata token. The Station mint always has explicit repository IDs.
        let service_token: Minted = decode(
            self.client
                .post(self.token_url(installation))
                .bearer_auth(bearer)
                .json(&serde_json::json!({"permissions": {"metadata": "read"}}))
                .send()
                .await
                .map_err(|_| Failure::upstream())?,
        )
        .await?;
        self.pages(
            self.page_url(&["installation", "repositories"]),
            &service_token.token,
            |page: Repositories| page.repositories,
        )
        .await
    }

    async fn pages<P: DeserializeOwned, T>(
        &self,
        mut url: Url,
        bearer: &str,
        items: impl Fn(P) -> Vec<T>,
    ) -> HttpResult<Vec<T>> {
        let path = url.path().to_owned();
        let mut visited = BTreeSet::new();
        let mut results = Vec::new();
        for _ in 0..MAX_PAGES {
            if !visited.insert(url.clone()) {
                return Err(Failure::upstream());
            }
            let response = self
                .client
                .get(url)
                .bearer_auth(bearer)
                .send()
                .await
                .map_err(|_| Failure::upstream())?;
            let response = check_status(response)?;
            let next = next_page(response.headers(), &self.api, &path)?;
            let page = response.json().await.map_err(|_| Failure::upstream())?;
            results.extend(items(page));
            match next {
                Some(next) => url = next,
                None => return Ok(results),
            }
        }
        Err(Failure::upstream())
    }

    fn url(&self, segments: &[&str]) -> Url {
        let mut url = Url::parse(&self.api).expect("GitHub API base");
        url.path_segments_mut()
            .expect("GitHub API uses paths")
            .extend(segments.iter().copied());
        url
    }

    fn token_url(&self, installation: u64) -> Url {
        self.url(&[
            "app",
            "installations",
            &installation.to_string(),
            "access_tokens",
        ])
    }

    fn page_url(&self, segments: &[&str]) -> Url {
        let mut url = self.url(segments);
        url.query_pairs_mut().append_pair("per_page", "100");
        url
    }
}

fn next_page(headers: &header::HeaderMap, api: &str, path: &str) -> HttpResult<Option<Url>> {
    let mut next = None;
    for value in headers.get_all(header::LINK) {
        let links = value.to_str().map_err(|_| Failure::upstream())?;
        for link in links.split(',') {
            let mut parts = link.split(';').map(str::trim);
            let Some(target) = parts.next() else { continue };
            if !parts.any(|parameter| matches!(parameter, "rel=\"next\"" | "rel=next")) {
                continue;
            }
            if next.is_some() {
                return Err(Failure::upstream());
            }
            let url = target
                .strip_prefix('<')
                .and_then(|target| target.strip_suffix('>'))
                .and_then(|target| Url::parse(target).ok())
                .filter(|url| {
                    url.origin().ascii_serialization() == api
                        && url.path() == path
                        && url.username().is_empty()
                        && url.password().is_none()
                        && url.fragment().is_none()
                })
                .ok_or_else(Failure::upstream)?;
            next = Some(url);
        }
    }
    Ok(next)
}

async fn decode<T: DeserializeOwned>(response: Response) -> HttpResult<T> {
    check_status(response)?
        .json()
        .await
        .map_err(|_| Failure::upstream())
}

fn check_status(response: Response) -> HttpResult<Response> {
    if response.status().is_success() {
        return Ok(response);
    }
    if response.status() == StatusCode::TOO_MANY_REQUESTS
        || response.status() == StatusCode::FORBIDDEN
            && (response
                .headers()
                .get("x-ratelimit-remaining")
                .is_some_and(|value| value == "0")
                || response.headers().contains_key(header::RETRY_AFTER))
    {
        return Err(Failure(
            StatusCode::BAD_GATEWAY,
            "GitHub is rate limiting requests. Try again later.".into(),
        ));
    }
    Err(Failure::upstream())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_jwt_names_the_app_and_lasts_ten_minutes() {
        let key = EncodingKey::from_rsa_pem(crate::tests::PEM.as_bytes()).unwrap();
        let jwt = jwt(48, &key).unwrap();
        let decoded = jsonwebtoken::dangerous::insecure_decode::<serde_json::Value>(jwt).unwrap();
        assert_eq!(decoded.header.alg, Algorithm::RS256);
        assert_eq!(decoded.claims["iss"], "48");
        let time = |claim: &str| decoded.claims[claim].as_u64().unwrap();
        assert_eq!(time("exp") - time("iat"), 600);
    }

    #[test]
    fn pagination_follows_only_expected_https_github_endpoint() {
        let path = "/installation/repositories";
        let mut headers = header::HeaderMap::new();
        headers.insert(header::LINK, header::HeaderValue::from_static(
            "<https://api.github.com/installation/repositories?page=4>; rel=\"last\", <https://api.github.com/installation/repositories?page=2>; rel=\"next\""
        ));
        assert_eq!(
            next_page(&headers, API, path)
                .ok()
                .flatten()
                .unwrap()
                .query(),
            Some("page=2")
        );
        for url in [
            "https://api.github.com.other.test/installation/repositories?page=2",
            "http://api.github.com/installation/repositories?page=2",
            "https://api.github.com:444/installation/repositories?page=2",
            "https://user@api.github.com/installation/repositories?page=2",
            "https://api.github.com/users?page=2",
        ] {
            headers.insert(
                header::LINK,
                format!("<{url}>; rel=\"next\"").parse().unwrap(),
            );
            assert!(next_page(&headers, API, path).is_err(), "{url}");
        }
    }
}
