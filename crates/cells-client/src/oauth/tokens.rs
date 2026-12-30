use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use serde::Deserialize;
use tokio::time::Instant;

use super::{CLIENT_ID, SCOPE};
use crate::http::body_limited;
use crate::{CellsError, Result, ServerUrl, TlsTrust};

/// A value that must never reach a log line.
#[derive(Clone, PartialEq, Eq)]
pub struct Secret(String);

impl Secret {
    pub fn new(value: impl Into<String>) -> Self {
        Self(value.into())
    }

    pub fn expose(&self) -> &str {
        &self.0
    }
}

impl std::fmt::Debug for Secret {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("***")
    }
}

#[derive(Debug, Clone)]
pub struct TokenSet {
    pub access_token: Secret,
    pub refresh_token: Secret,
    pub expires_in: Duration,
}

/// Keeps the refresh token. Calls block.
pub trait TokenStore: Send + Sync {
    fn load(&self, account: &str) -> Result<Option<Secret>>;
    fn save(&self, account: &str, refresh_token: &Secret) -> Result<()>;
    fn delete(&self, account: &str) -> Result<()>;
}

/// The credential store of the operating system.
pub struct KeyringStore;

fn store_error(e: keyring::Error) -> CellsError {
    CellsError::server("credential_store", e.to_string())
}

fn entry(account: &str) -> Result<keyring::Entry> {
    keyring::Entry::new("better-cells", account).map_err(store_error)
}

impl TokenStore for KeyringStore {
    fn load(&self, account: &str) -> Result<Option<Secret>> {
        match entry(account)?.get_password() {
            Ok(token) => Ok(Some(Secret(token))),
            Err(keyring::Error::NoEntry) => Ok(None),
            Err(e) => Err(store_error(e)),
        }
    }

    fn save(&self, account: &str, refresh_token: &Secret) -> Result<()> {
        entry(account)?
            .set_password(refresh_token.expose())
            .map_err(store_error)
    }

    fn delete(&self, account: &str) -> Result<()> {
        match entry(account)?.delete_credential() {
            Ok(()) | Err(keyring::Error::NoEntry) => Ok(()),
            Err(e) => Err(store_error(e)),
        }
    }
}

/// Keeps nothing beyond the process. Used by the probe tool and tests.
#[derive(Default)]
pub struct MemoryStore(Mutex<HashMap<String, Secret>>);

impl TokenStore for MemoryStore {
    fn load(&self, account: &str) -> Result<Option<Secret>> {
        Ok(self.0.lock().ok().and_then(|m| m.get(account).cloned()))
    }

    fn save(&self, account: &str, refresh_token: &Secret) -> Result<()> {
        if let Ok(mut m) = self.0.lock() {
            m.insert(account.to_string(), refresh_token.clone());
        }
        Ok(())
    }

    fn delete(&self, account: &str) -> Result<()> {
        if let Ok(mut m) = self.0.lock() {
            m.remove(account);
        }
        Ok(())
    }
}

#[derive(Deserialize)]
pub(super) struct TokenResponse {
    access_token: String,
    pub(super) id_token: Option<String>,
    refresh_token: Option<String>,
    expires_in: Option<u64>,
}

impl TokenResponse {
    fn lifetime(&self) -> Duration {
        Duration::from_secs(self.expires_in.unwrap_or(300))
    }

    pub(super) fn into_set(self) -> Result<TokenSet> {
        let expires_in = self.lifetime();
        let refresh_token = self.refresh_token.ok_or_else(|| {
            CellsError::server("no_refresh_token", "server sent no refresh token")
        })?;
        Ok(TokenSet {
            access_token: Secret(self.access_token),
            refresh_token: Secret(refresh_token),
            expires_in,
        })
    }
}

pub(super) async fn token_request(
    http: &reqwest::Client,
    token_url: &str,
    form: &[(&str, &str)],
) -> Result<TokenResponse> {
    let body = url::form_urlencoded::Serializer::new(String::new())
        .extend_pairs(form)
        .finish();
    let response = http
        .post(token_url)
        .header(
            reqwest::header::CONTENT_TYPE,
            "application/x-www-form-urlencoded",
        )
        .body(body)
        .timeout(Duration::from_secs(30))
        .send()
        .await?;
    let status = response.status().as_u16();
    let body = body_limited(response, 1 << 20).await?;
    match status {
        200 => serde_json::from_slice(&body)
            .map_err(|_| CellsError::server("token_response", "unreadable token answer")),
        400 | 401 => Err(CellsError::AuthRequired),
        // The body of a failed token request is not passed on, it may echo parameters.
        _ => Err(CellsError::from_status(status, "token request failed")),
    }
}

struct State {
    access: Option<(Secret, Instant)>,
    refresh: Option<Secret>,
    rejected: bool,
}

struct Inner {
    http: reqwest::Client,
    token_url: String,
    account: String,
    store: Arc<dyn TokenStore>,
    state: Arc<tokio::sync::Mutex<State>>,
    unsaved: AtomicBool,
}

/// Hands out access tokens and refreshes them, one refresh at a time.
#[derive(Clone)]
pub struct TokenManager(Arc<Inner>);

async fn blocking<T: Send + 'static>(f: impl FnOnce() -> Result<T> + Send + 'static) -> Result<T> {
    tokio::task::spawn_blocking(f)
        .await
        .map_err(|e| CellsError::server("internal", e.to_string()))?
}

impl TokenManager {
    /// Uses the stored refresh token of `account`, if there is one.
    pub async fn open(
        url: &ServerUrl,
        trust: &TlsTrust,
        account: &str,
        store: Arc<dyn TokenStore>,
    ) -> Result<Self> {
        let (s, a) = (store.clone(), account.to_string());
        let refresh = blocking(move || s.load(&a)).await?;
        Ok(Self(Arc::new(Inner {
            http: crate::http::client(trust)?,
            token_url: url.join("/oidc/oauth2/token"),
            account: account.to_string(),
            store,
            state: Arc::new(tokio::sync::Mutex::new(State {
                access: None,
                refresh,
                rejected: false,
            })),
            unsaved: AtomicBool::new(false),
        })))
    }

    /// Takes over the tokens of a fresh sign-in, also after `AuthRequired`.
    pub async fn sign_in(&self, tokens: TokenSet) {
        let mut state = self.0.state.lock().await;
        self.persist(&tokens.refresh_token).await;
        state.access = Some((tokens.access_token, Instant::now() + tokens.expires_in));
        state.refresh = Some(tokens.refresh_token);
        state.rejected = false;
    }

    /// Forgets the tokens here and in the credential store.
    pub async fn sign_out(&self) -> Result<()> {
        let mut state = self.0.state.lock().await;
        *state = State {
            access: None,
            refresh: None,
            rejected: true,
        };
        let (store, account) = (self.0.store.clone(), self.0.account.clone());
        blocking(move || store.delete(&account)).await
    }

    /// True if the current refresh token could not be written to the credential store.
    pub fn credentials_unsaved(&self) -> bool {
        self.0.unsaved.load(Ordering::Relaxed)
    }

    async fn persist(&self, refresh: &Secret) {
        let (store, account, token) = (
            self.0.store.clone(),
            self.0.account.clone(),
            refresh.clone(),
        );
        let failed = blocking(move || store.save(&account, &token)).await;
        if let Err(e) = &failed {
            tracing::warn!("refresh token not saved: {e}");
        }
        self.0.unsaved.store(failed.is_err(), Ordering::Relaxed);
    }

    /// A token that is valid for at least another minute, if the server's lifetime allows that.
    pub async fn access_token(&self) -> Result<Secret> {
        let mut state = self.0.state.clone().lock_owned().await;
        if state.rejected {
            return Err(CellsError::AuthRequired);
        }
        if let Some((token, expires)) = &state.access
            && *expires > Instant::now() + Duration::from_secs(60)
        {
            return Ok(token.clone());
        }
        let this = self.clone();
        // A task of its own: the server rotates the refresh token, so a caller that gives up
        // must not abort the exchange halfway.
        tokio::spawn(async move {
            let Some(refresh) = state.refresh.clone() else {
                return Err(CellsError::AuthRequired);
            };
            let form = [
                ("grant_type", "refresh_token"),
                ("client_id", CLIENT_ID),
                ("refresh_token", refresh.expose()),
                ("scope", SCOPE),
            ];
            match token_request(&this.0.http, &this.0.token_url, &form).await {
                Ok(answer) => {
                    let lifetime = answer.lifetime();
                    if let Some(new) = answer.refresh_token.map(Secret) {
                        // Saved before the new access token is used.
                        this.persist(&new).await;
                        state.refresh = Some(new);
                    }
                    let access = Secret(answer.access_token);
                    state.access = Some((access.clone(), Instant::now() + lifetime));
                    Ok(access)
                }
                Err(CellsError::AuthRequired) => {
                    state.rejected = true;
                    state.access = None;
                    Err(CellsError::AuthRequired)
                }
                Err(e) => Err(e),
            }
        })
        .await
        .map_err(|e| CellsError::server("internal", e.to_string()))?
    }

    /// Called when the server refused `token`: the next request gets a fresh one.
    pub async fn invalidate(&self, token: &Secret) {
        let mut state = self.0.state.lock().await;
        if state
            .access
            .as_ref()
            .is_some_and(|(current, _)| current == token)
        {
            state.access = None;
        }
    }
}

#[cfg(test)]
mod tests {
    use wiremock::matchers::{method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    use super::*;

    async fn manager(server: &MockServer) -> (TokenManager, Arc<MemoryStore>) {
        let store = Arc::new(MemoryStore::default());
        store.save("a", &Secret::new("r1")).unwrap();
        let url = ServerUrl::parse(&server.uri()).unwrap();
        let manager = TokenManager::open(&url, &TlsTrust::default(), "a", store.clone())
            .await
            .unwrap();
        (manager, store)
    }

    async fn respond(server: &MockServer, response: ResponseTemplate) {
        Mock::given(method("POST"))
            .and(path("/oidc/oauth2/token"))
            .respond_with(response)
            .expect(1)
            .mount(server)
            .await;
    }

    #[tokio::test]
    async fn concurrent_callers_share_one_refresh_and_the_rotated_token_is_saved() {
        let server = MockServer::start().await;
        let body =
            serde_json::json!({"access_token": "a2", "refresh_token": "r2", "expires_in": 3600});
        respond(&server, ResponseTemplate::new(200).set_body_json(body)).await;
        let (manager, store) = manager(&server).await;

        let calls = (0..20).map(|_| manager.access_token());
        for token in futures::future::join_all(calls).await {
            assert_eq!(token.unwrap().expose(), "a2");
        }
        assert_eq!(store.load("a").unwrap().unwrap().expose(), "r2");
    }

    #[tokio::test]
    async fn a_refused_refresh_is_remembered() {
        let server = MockServer::start().await;
        respond(&server, ResponseTemplate::new(400)).await;
        let (manager, _) = manager(&server).await;
        for _ in 0..2 {
            assert!(matches!(
                manager.access_token().await,
                Err(CellsError::AuthRequired)
            ));
        }
    }

    #[tokio::test]
    async fn an_unreachable_server_is_no_logout() {
        let server = MockServer::start().await;
        respond(&server, ResponseTemplate::new(503)).await;
        let (manager, store) = manager(&server).await;
        assert!(matches!(
            manager.access_token().await,
            Err(CellsError::Offline(_))
        ));
        assert!(store.load("a").unwrap().is_some());
    }

    #[test]
    fn secrets_are_not_printed() {
        let set = TokenSet {
            access_token: Secret::new("visible1"),
            refresh_token: Secret::new("visible2"),
            expires_in: Duration::ZERO,
        };
        assert!(!format!("{set:?}").contains("visible"));
    }
}
