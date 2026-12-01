use std::{
    collections::BTreeMap,
    future::Future,
    sync::{Arc, Mutex, Weak},
};

use time::{Duration, OffsetDateTime, format_description::well_known::Rfc3339};
use tokio::sync::OnceCell;

use super::{Grant, Permissions, RunIdentity, TokenResponse};
use crate::HttpResult;

const MIN_VALIDITY: Duration = Duration::minutes(30);
const MAX_TOKENS: usize = 128;
const MAX_RESPONSE_BYTES: usize = 8 * 1024;

#[derive(Clone, Eq, Ord, PartialEq, PartialOrd)]
pub(super) struct CacheKey {
    identity: RunIdentity,
    repositories: Vec<String>,
    permissions: Permissions,
}

impl CacheKey {
    pub(super) fn new(identity: RunIdentity, grant: &Grant) -> Self {
        let mut repositories: Vec<_> = grant
            .repositories
            .iter()
            .map(|name| name.to_ascii_lowercase())
            .collect();
        repositories.sort_unstable();
        Self {
            identity,
            repositories,
            permissions: grant.permissions.clone(),
        }
    }
}

#[derive(Default)]
pub(crate) struct TokenCache(Mutex<Entries>);

type Flight = OnceCell<HttpResult<TokenResponse>>;

#[derive(Default)]
struct Entries {
    tokens: BTreeMap<CacheKey, (OffsetDateTime, TokenResponse)>,
    flights: BTreeMap<CacheKey, Weak<Flight>>,
}

impl Entries {
    fn hit(&mut self, key: &CacheKey, now: OffsetDateTime) -> Option<TokenResponse> {
        self.tokens
            .retain(|_, (expiry, _)| *expiry > now + MIN_VALIDITY);
        self.tokens.get(key).map(|(_, token)| token.clone())
    }

    fn store(&mut self, key: CacheKey, token: &TokenResponse, now: OffsetDateTime) {
        if token.token.len() + token.expires_at.len() + token.commit_email.len()
            > MAX_RESPONSE_BYTES
        {
            return;
        }
        let Ok(expiry) = OffsetDateTime::parse(&token.expires_at, &Rfc3339) else {
            return;
        };
        if expiry <= now + MIN_VALIDITY {
            return;
        }
        if self.tokens.len() == MAX_TOKENS {
            let earliest = self
                .tokens
                .iter()
                .min_by_key(|(_, (expiry, _))| *expiry)
                .map(|(key, _)| key.clone())
                .expect("full token cache");
            self.tokens.remove(&earliest);
        }
        self.tokens.insert(key, (expiry, token.clone()));
    }
}

impl TokenCache {
    pub(super) async fn get_or_issue<F: Future<Output = HttpResult<TokenResponse>>>(
        &self,
        key: CacheKey,
        issue: impl FnOnce() -> F,
    ) -> HttpResult<TokenResponse> {
        let flight = {
            let mut entries = self.0.lock().expect("token cache lock");
            if let Some(token) = entries.hit(&key, OffsetDateTime::now_utc()) {
                return Ok(token);
            }
            // Request futures own active flights. An abandoned flight has no result to retain.
            entries
                .flights
                .retain(|_, flight| flight.strong_count() != 0);
            if let Some(flight) = entries.flights.get(&key).and_then(Weak::upgrade) {
                flight
            } else {
                let flight = Arc::new(Flight::new());
                entries.flights.insert(key.clone(), Arc::downgrade(&flight));
                flight
            }
        };

        flight
            .get_or_init(|| async {
                let result = issue().await;
                let mut entries = self.0.lock().expect("token cache lock");
                entries.flights.remove(&key);
                if let Ok(token) = &result {
                    entries.store(key, token, OffsetDateTime::now_utc());
                }
                result
            })
            .await
            .clone()
    }
}

#[cfg(test)]
mod tests;
