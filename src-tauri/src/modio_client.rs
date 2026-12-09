use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};
use tauri::{AppHandle, Emitter, Manager, State};
use tauri_plugin_store::StoreExt;

use crate::mod_api_cache::{ApiCache, PersistedCache};
use crate::mod_ids::{FileId, ModId};
use std::collections::{HashMap, HashSet};

use crate::modio_api::{
    is_mod_archived, ApiClient, ApiClientHooks, ApiError, ListResponse, ModObject, ModQuery,
    Modfile,
};

pub const AUTH_STORE_PATH: &str = "modio-auth.json";
/// Emitted when mod.io rejects the stored token and the session is cleared.
pub const SESSION_EXPIRED_EVENT: &str = "modio-session-expired";
/// Emitted once when mod.io refuses the game API key this build embeds. Only
/// a newer Modkist release (with a valid key) can fix it.
pub const API_KEY_REFUSED_EVENT: &str = "modio-api-key-refused";
const ACCESS_TOKEN_KEY: &str = "accessToken";
const USERNAME_KEY: &str = "username";

const CACHE_STORE_PATH: &str = "modio-cache.json";
const CACHE_PERSIST_KEY: &str = "cache";
const CACHE_SAVED_AT_KEY: &str = "savedAtUnix";
/// Persisted dependency cache is reused for a day before being re-fetched,
/// matching the in-memory dependency TTL.
const CACHE_PERSIST_TTL_SECS: u64 = 24 * 60 * 60;

fn now_unix_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

struct SessionData {
    token: Option<String>,
    username: Option<String>,
}

#[derive(Clone)]
struct ModioConfig {
    game_id: Option<u64>,
    api_host: Option<String>,
    use_test_env: bool,
}

impl ModioConfig {
    fn from_env() -> Self {
        let game_id = crate::modio_env::modio_game_id();
        let api_host = std::env::var("MODIO_API_HOST")
            .ok()
            .map(|value| value.trim().trim_start_matches("https://").to_string())
            .filter(|value| !value.is_empty());
        let use_test_env = std::env::var("MODIO_USE_TEST_ENV")
            .ok()
            .is_some_and(|value| matches!(value.trim(), "1" | "true" | "yes"));

        Self {
            game_id,
            api_host,
            use_test_env,
        }
    }

    fn has_host(&self) -> bool {
        self.game_id.is_some() || self.api_host.is_some() || self.use_test_env
    }
}

pub struct ModioState {
    api_key: Option<String>,
    config: ModioConfig,
    api_client: Mutex<Option<Arc<ApiClient>>>,
    session: Mutex<SessionData>,
    api_cache: Mutex<ApiCache>,
    subscription_sync_cancelled: std::sync::atomic::AtomicBool,
    /// Hooks every API client built from now on reports credential failures to.
    api_client_hooks: OnceLock<ApiClientHooks>,
    /// Set when the session was cleared because mod.io rejected the token, so
    /// the UI can ask the user to sign in again. Cleared on sign-in or logout.
    session_expired: AtomicBool,
    /// Set when mod.io refused the game API key, so the UI can tell the user
    /// to update. Stays set for the rest of the run.
    api_key_refused: AtomicBool,
    /// Serializes OAuth reads/writes so subscription sync and subscribe/unsubscribe
    /// never hit mod.io concurrently (avoids spurious global rate limits).
    oauth_request: tokio::sync::Mutex<()>,
}

impl ModioState {
    pub fn from_env() -> Self {
        Self::new(crate::modio_env::modio_api_key(), ModioConfig::from_env())
    }

    fn new(api_key: Option<String>, config: ModioConfig) -> Self {
        Self {
            api_key,
            config,
            api_client: Mutex::new(None),
            session: Mutex::new(SessionData {
                token: None,
                username: None,
            }),
            api_cache: Mutex::new(ApiCache::default()),
            subscription_sync_cancelled: std::sync::atomic::AtomicBool::new(false),
            api_client_hooks: OnceLock::new(),
            session_expired: AtomicBool::new(false),
            api_key_refused: AtomicBool::new(false),
            oauth_request: tokio::sync::Mutex::new(()),
        }
    }

    /// A signed-in state whose API client talks to `base_url` (a fake mod.io in
    /// tests). A rejected token ends the session and a refused API key is
    /// recorded the way the app's hooks do, minus the disk and UI side effects
    /// that need an `AppHandle`.
    #[cfg(test)]
    pub(crate) fn signed_in_against(base_url: String, token: &str) -> Arc<Self> {
        Arc::new_cyclic(|state: &std::sync::Weak<Self>| {
            let refused_state = state.clone();
            let state = state.clone();
            let config = ModioConfig {
                game_id: Some(crate::modio_api::auth_tests::GAME_ID),
                api_host: None,
                use_test_env: false,
            };
            let client = ApiClient::new("game-key".into(), config.game_id, None, false)
                .unwrap()
                .with_base_url(base_url)
                .with_hooks(ApiClientHooks {
                    on_token_rejected: Some(Arc::new(move |token: &str| {
                        if let Some(state) = state.upgrade() {
                            state.end_rejected_session(token);
                        }
                    })),
                    on_api_key_refused: Some(Arc::new(move || {
                        if let Some(state) = refused_state.upgrade() {
                            state.note_api_key_refused();
                        }
                    })),
                });
            let state = Self::new(Some("game-key".into()), config);
            *state.api_client.lock().unwrap() = Some(Arc::new(client));
            *state.session.lock().unwrap() = SessionData {
                token: Some(token.to_string()),
                username: Some("tester".into()),
            };
            state
        })
    }

    /// Like [`Self::signed_in_against`], with no session token.
    #[cfg(test)]
    pub(crate) fn signed_out_against(base_url: String) -> Arc<Self> {
        let state = Self::signed_in_against(base_url, "unused");
        *state.session.lock().unwrap() = SessionData {
            token: None,
            username: None,
        };
        state
    }

    pub(crate) async fn with_oauth_request<T, E, F, Fut>(
        &self,
        label: &str,
        operation: F,
    ) -> Result<T, E>
    where
        F: FnOnce() -> Fut,
        Fut: std::future::Future<Output = Result<T, E>>,
    {
        let _guard = self.oauth_request.lock().await;
        log::debug!("OAuth request: {label}");
        operation().await
    }

    pub(crate) fn cached_subscribed_mod_ids(&self) -> Option<Vec<ModId>> {
        let ids = self
            .api_cache
            .lock()
            .ok()
            .and_then(|cache| cache.get_subscribed_mod_ids());
        if let Some(ref ids) = ids {
            log::info!("Cache hit: subscriptions ({} mod(s))", ids.len());
        }
        ids
    }

    pub(crate) fn store_subscribed_mod_ids(&self, mod_ids: Vec<ModId>) {
        if let Ok(mut cache) = self.api_cache.lock() {
            cache.store_subscribed_mod_ids(mod_ids);
        }
    }

    pub(crate) fn add_subscribed_mod_id(&self, mod_id: ModId) {
        if let Ok(mut cache) = self.api_cache.lock() {
            cache.add_subscribed_mod_id(mod_id);
        }
    }

    pub(crate) fn remove_subscribed_mod_id(&self, mod_id: ModId) {
        if let Ok(mut cache) = self.api_cache.lock() {
            cache.remove_subscribed_mod_id(mod_id);
        }
    }

    pub(crate) fn reset_subscription_sync_cancel(&self) {
        self.subscription_sync_cancelled
            .store(false, std::sync::atomic::Ordering::SeqCst);
    }

    pub(crate) fn cancel_subscription_sync(&self) {
        log::debug!("Subscription sync cancellation requested");
        self.subscription_sync_cancelled
            .store(true, std::sync::atomic::Ordering::SeqCst);
    }

    pub(crate) fn is_subscription_sync_cancelled(&self) -> bool {
        self.subscription_sync_cancelled
            .load(std::sync::atomic::Ordering::SeqCst)
    }

    pub(crate) fn clear_api_cache(&self) {
        if let Ok(mut cache) = self.api_cache.lock() {
            cache.clear();
            log::info!("Cleared mod.io API cache");
        }
    }

    pub(crate) fn invalidate_mod_cache(&self, mod_id: ModId) {
        if let Ok(mut cache) = self.api_cache.lock() {
            cache.invalidate_mod(mod_id);
        }
    }

    pub(crate) fn cached_mod_unavailable(&self, mod_id: ModId) -> bool {
        let hit = self
            .api_cache
            .lock()
            .ok()
            .is_some_and(|cache| cache.is_mod_unavailable(mod_id));
        if hit {
            log::info!("Cache hit: mod {mod_id} unavailable");
        }
        hit
    }

    pub(crate) fn mark_mod_unavailable(&self, mod_id: ModId) {
        if let Ok(mut cache) = self.api_cache.lock() {
            cache.mark_mod_unavailable(mod_id);
        }
    }

    pub(crate) fn cached_mod_file_deleted(&self, mod_id: ModId, file_id: FileId) -> bool {
        let hit = self
            .api_cache
            .lock()
            .ok()
            .is_some_and(|cache| cache.is_mod_file_deleted(mod_id, file_id));
        if hit {
            log::info!("Cache hit: mod {mod_id} file {file_id} deleted on mod.io");
        }
        hit
    }

    pub(crate) fn mark_mod_file_deleted(&self, mod_id: ModId, file_id: FileId) {
        if let Ok(mut cache) = self.api_cache.lock() {
            cache.mark_mod_file_deleted(mod_id, file_id);
        }
    }

    pub(crate) fn cached_dependency_fetch_failed(&self, mod_id: ModId) -> bool {
        let hit = self
            .api_cache
            .lock()
            .ok()
            .is_some_and(|cache| cache.is_dependency_fetch_failed(mod_id));
        if hit {
            log::info!("Cache hit: mod {mod_id} dependency fetch failed");
        }
        hit
    }

    pub(crate) fn mark_dependency_fetch_failed(&self, mod_id: ModId) {
        if let Ok(mut cache) = self.api_cache.lock() {
            cache.mark_dependency_fetch_failed(mod_id);
        }
    }

    pub(crate) fn cached_dependencies(&self, mod_id: ModId) -> Option<Vec<ModId>> {
        let cache = self.api_cache.lock().ok()?;
        let dependencies = cache.get_dependencies(mod_id);
        if let Some(ref dependencies) = dependencies {
            log::info!(
                "Cache hit: mod {mod_id} dependencies ({} id(s))",
                dependencies.len()
            );
        }
        dependencies
    }

    pub(crate) fn store_dependencies(&self, mod_id: ModId, dependencies: Vec<ModId>) {
        if let Ok(mut cache) = self.api_cache.lock() {
            cache.store_dependencies(mod_id, dependencies);
        }
    }

    pub(crate) fn cached_latest_file_id(&self, mod_id: ModId) -> Option<FileId> {
        let file_id = self
            .api_cache
            .lock()
            .ok()
            .and_then(|cache| cache.get_latest_file_id(mod_id));
        if let Some(file_id) = file_id {
            log::info!("Cache hit: mod {mod_id} latest file id {file_id}");
        }
        file_id
    }

    pub(crate) fn store_latest_file_id(&self, mod_id: ModId, file_id: FileId) {
        if let Ok(mut cache) = self.api_cache.lock() {
            cache.store_latest_file_id(mod_id, file_id);
        }
    }

    pub(crate) fn cached_mod(&self, mod_id: ModId) -> Option<ModObject> {
        let mod_ = self
            .api_cache
            .lock()
            .ok()
            .and_then(|cache| cache.get_mod(mod_id));
        if mod_.is_some() {
            log::info!("Cache hit: mod {mod_id}");
        }
        mod_
    }

    pub(crate) fn store_mod(&self, mod_: ModObject) {
        if let Ok(mut cache) = self.api_cache.lock() {
            cache.store_mod(mod_);
        }
    }

    pub(crate) fn cached_mod_files(&self, mod_id: ModId) -> Option<Vec<Modfile>> {
        let files = self
            .api_cache
            .lock()
            .ok()
            .and_then(|cache| cache.get_mod_files(mod_id));
        if let Some(ref files) = files {
            log::info!("Cache hit: mod {mod_id} files ({} file(s))", files.len());
        }
        files
    }

    pub(crate) fn store_mod_files(&self, mod_id: ModId, files: Vec<Modfile>) {
        if let Ok(mut cache) = self.api_cache.lock() {
            cache.store_mod_files(mod_id, files);
        }
    }

    /// Loads the persisted dependency cache from disk (if recent enough). Called
    /// once at startup so a cold launch does not re-fetch dependencies.
    pub fn load_persisted_cache(&self, app: &AppHandle) {
        let Ok(store) = app.store(CACHE_STORE_PATH) else {
            return;
        };
        let saved_at = store
            .get(CACHE_SAVED_AT_KEY)
            .and_then(|value| value.as_u64())
            .unwrap_or(0);
        if saved_at == 0 || now_unix_secs().saturating_sub(saved_at) > CACHE_PERSIST_TTL_SECS {
            return;
        }
        let Some(value) = store.get(CACHE_PERSIST_KEY) else {
            return;
        };
        let Ok(snapshot) = serde_json::from_value::<PersistedCache>(value) else {
            return;
        };
        if let Ok(mut cache) = self.api_cache.lock() {
            cache.restore_persisted(snapshot);
        }
        log::debug!("Restored persisted dependency cache");
    }

    /// Writes the dependency cache to disk so the next launch can skip re-fetching.
    pub fn persist_cache(&self, app: &AppHandle) {
        let snapshot = match self.api_cache.lock() {
            Ok(cache) => cache.dependency_snapshot(),
            Err(_) => return,
        };
        let Ok(store) = app.store(CACHE_STORE_PATH) else {
            return;
        };
        store.set(CACHE_PERSIST_KEY, serde_json::json!(snapshot));
        store.set(CACHE_SAVED_AT_KEY, serde_json::json!(now_unix_secs()));
        if let Err(error) = store.save() {
            log::warn!("Did not persist dependency cache: {error}");
        }
    }

    pub fn status(&self) -> ModioStatus {
        if self.api_key.is_none() {
            return ModioStatus {
                configured: false,
                api_key_refused: false,
                message: Some(
                    "Set MODIO_API_KEY in .env (use your game's API key from mod.io).".into(),
                ),
            };
        }

        if !self.config.has_host() {
            return ModioStatus {
                configured: false,
                api_key_refused: false,
                message: Some(
                    "Set MODIO_GAME_ID in .env (found on your game's mod.io dashboard).".into(),
                ),
            };
        }

        ModioStatus {
            configured: true,
            message: None,
            api_key_refused: self.api_key_refused.load(Ordering::Relaxed),
        }
    }

    /// Shared REST client (built lazily once mod.io is configured). Used for all
    /// reads and writes; OAuth-authenticated calls pass the session token.
    pub(crate) fn api(&self) -> Result<Arc<ApiClient>, String> {
        let status = self.status();
        if !status.configured {
            return Err(status
                .message
                .unwrap_or_else(|| "mod.io is not configured".into()));
        }

        let mut guard = self
            .api_client
            .lock()
            .map_err(|_| "API client lock poisoned".to_string())?;

        if let Some(client) = guard.as_ref() {
            return Ok(client.clone());
        }

        let api_key = self.api_key.as_deref().unwrap();
        let mut client = ApiClient::new(
            api_key.to_string(),
            self.config.game_id,
            self.config.api_host.as_deref(),
            self.config.use_test_env,
        )?;
        if let Some(hooks) = self.api_client_hooks.get() {
            client = client.with_hooks(hooks.clone());
        }
        let client = Arc::new(client);
        *guard = Some(client.clone());
        Ok(client)
    }

    pub(crate) fn session_token(&self) -> Option<String> {
        self.session
            .lock()
            .ok()
            .and_then(|session| session.token.clone())
    }

    pub(crate) fn require_token(&self) -> Result<String, String> {
        self.session_token()
            .ok_or_else(|| "Not logged in".to_string())
    }

    pub fn auth_status(&self) -> AuthStatus {
        let session = self.session.lock().unwrap();
        AuthStatus {
            logged_in: session.token.is_some(),
            username: session.username.clone(),
            session_expired: self.session_expired.load(Ordering::Relaxed),
        }
    }

    /// Makes every API client built from now on report credential failures
    /// back to this state: a rejected token expires the session, a refused game
    /// API key is recorded for the UI. Call once during setup, before any
    /// request is made.
    pub fn install_api_client_hooks(&self, app: &AppHandle) {
        let token_app = app.clone();
        let key_app = app.clone();
        let hooks = ApiClientHooks {
            on_token_rejected: Some(Arc::new(move |token| {
                token_app
                    .state::<ModioState>()
                    .expire_session(&token_app, token);
            })),
            on_api_key_refused: Some(Arc::new(move || {
                key_app.state::<ModioState>().mark_api_key_refused(&key_app);
            })),
        };
        let _ = self.api_client_hooks.set(hooks);
    }

    fn mark_api_key_refused(&self, app: &AppHandle) {
        if self.note_api_key_refused() {
            let _ = app.emit(API_KEY_REFUSED_EVENT, ());
        }
    }

    /// Records that mod.io refused the game API key. True the first time.
    fn note_api_key_refused(&self) -> bool {
        if self.api_key_refused.swap(true, Ordering::Relaxed) {
            return false;
        }
        log::info!("mod.io refused the game API key; asking the user to update Modkist");
        true
    }

    /// True when mod.io rejected `token`, the session an operation started
    /// with, and signed the user out. Loops over mods stop then: every later
    /// read would go out without the token and fail for private mods.
    pub(crate) fn session_rejected(&self, token: Option<&str>) -> bool {
        token.is_some()
            && self.session_expired.load(Ordering::Relaxed)
            && self.session_token().as_deref() != token
    }

    /// Checks the restored token with a cheap `/me` call. A 401 goes through the
    /// token-rejected hook, which clears the session; other failures (offline,
    /// rate limit) leave the session alone.
    pub async fn validate_restored_session(&self) {
        let Some(token) = self.session_token() else {
            return;
        };
        let Ok(api) = self.api() else {
            return;
        };
        if let Err(error) = api.get_authenticated_user(&token).await {
            if !error.is_unauthorized() {
                log::debug!("Did not validate restored mod.io session: {error}");
            }
        }
    }

    /// Clears the session after mod.io rejected `rejected_token`. A no-op when
    /// the session already moved on (logged out, or signed in with a new token),
    /// so late responses from in-flight requests cannot end a fresh session.
    fn expire_session(&self, app: &AppHandle, rejected_token: &str) {
        if !self.end_rejected_session(rejected_token) {
            return;
        }
        if let Err(error) = delete_stored_session(app) {
            log::warn!("Did not remove expired mod.io session from disk: {error}");
        }
        let _ = app.emit(SESSION_EXPIRED_EVENT, ());
    }

    /// The in-memory part of [`Self::expire_session`]. Returns false when the
    /// session already moved on and nothing was cleared.
    fn end_rejected_session(&self, rejected_token: &str) -> bool {
        let username = {
            let mut session = self.session.lock().unwrap();
            if session.token.as_deref() != Some(rejected_token) {
                return false;
            }
            session.token = None;
            session.username.take()
        };
        self.session_expired.store(true, Ordering::Relaxed);
        self.cancel_subscription_sync();
        self.clear_api_cache();
        log::info!(
            "mod.io rejected the session token for {}; signed out",
            username.as_deref().unwrap_or("user")
        );
        true
    }

    pub fn restore_from_store(&self, app: &AppHandle) -> Result<(), String> {
        let store = app.store(AUTH_STORE_PATH).map_err(|e| e.to_string())?;
        let token = store
            .get(ACCESS_TOKEN_KEY)
            .and_then(|value| value.as_str().map(str::to_string));
        let username = store
            .get(USERNAME_KEY)
            .and_then(|value| value.as_str().map(str::to_string));

        if token.is_some() {
            let mut session = self.session.lock().unwrap();
            session.token = token;
            session.username = username;
        }

        Ok(())
    }

    pub fn set_session(
        &self,
        app: &AppHandle,
        token: String,
        username: String,
    ) -> Result<(), String> {
        {
            let mut session = self.session.lock().unwrap();
            session.token = Some(token.clone());
            session.username = Some(username.clone());
        }
        self.session_expired.store(false, Ordering::Relaxed);

        let store = app.store(AUTH_STORE_PATH).map_err(|e| e.to_string())?;
        store.set(ACCESS_TOKEN_KEY, serde_json::json!(token));
        store.set(USERNAME_KEY, serde_json::json!(username));
        store.save().map_err(|e| e.to_string())?;

        log::info!("mod.io session started for {username}");
        Ok(())
    }

    pub fn clear_session(&self, app: &AppHandle) -> Result<(), String> {
        let username = self
            .auth_status()
            .username
            .unwrap_or_else(|| "user".to_string());
        {
            let mut session = self.session.lock().unwrap();
            session.token = None;
            session.username = None;
        }
        self.session_expired.store(false, Ordering::Relaxed);
        self.clear_api_cache();
        delete_stored_session(app)?;

        log::info!("mod.io session cleared for {username}");
        Ok(())
    }

    pub(crate) fn game_id(&self) -> Result<u64, String> {
        self.config
            .game_id
            .ok_or_else(|| "MODIO_GAME_ID is not set in .env".to_string())
    }

    pub(crate) fn api_key(&self) -> Result<&str, String> {
        self.api_key
            .as_deref()
            .ok_or_else(|| "MODIO_API_KEY is not set in .env".to_string())
    }
}

fn delete_stored_session(app: &AppHandle) -> Result<(), String> {
    let store = app.store(AUTH_STORE_PATH).map_err(|e| e.to_string())?;
    let _ = store.delete(ACCESS_TOKEN_KEY);
    let _ = store.delete(USERNAME_KEY);
    store.save().map_err(|e| e.to_string())
}

/// The level for logging `error` from a caller: `level`, or info when mod.io
/// rejected our credentials, the failure is an outage or `ApiClient` already
/// reported it (see [`ModioError`]).
pub(crate) fn caller_log_level(error: &ApiError, level: log::Level) -> log::Level {
    level_unless_already_handled(
        error.is_unauthorized() || error.is_outage() || error.reported,
        level,
    )
}

/// `level`, or info when `ApiClient` already logged and explained the failure.
fn level_unless_already_handled(already_handled: bool, level: log::Level) -> log::Level {
    if already_handled {
        log::Level::Info
    } else {
        level
    }
}

/// A failed mod.io operation as callers see it: the message for the UI, and
/// whether mod.io rejected our credentials (HTTP 401: an expired or revoked
/// session token, or a refused game API key). `ApiClient` already handles and
/// reports those once, so callers log them at info instead of warn/error,
/// which `SentryLogWriter` would forward to Sentry once per mod. The same goes
/// for a private mod read while signed out (HTTP 403): the message already asks
/// the user to sign in, and for a picked version whose file the author
/// deleted (HTTP 404): the message already tells the user. Any other failure
/// `ApiClient` reported (a 500, a 429) is likewise logged at info: its report
/// holds no ids, so it groups into one Sentry issue. An outage
/// (`ApiError::is_outage`) is logged at info and reported by nobody.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ModioError {
    pub message: String,
    handled: Handled,
    rate_limited: bool,
    /// The `Retry-After` mod.io sent with a rate limit, in seconds.
    retry_after_secs: Option<u64>,
}

/// Why a `ModioError` was already handled (reported or explained to the user)
/// before it reached the caller, if it was.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Handled {
    No,
    CredentialsRejected,
    SignInRequired,
    ModfileDeleted,
    /// The user's connection or mod.io itself was down.
    Outage,
    /// `ApiClient` reported it to Sentry.
    Reported,
}

impl ModioError {
    fn new(message: String, handled: Handled) -> Self {
        Self {
            message,
            handled,
            rate_limited: false,
            retry_after_secs: None,
        }
    }

    pub(crate) fn from_api(error: ApiError, logged_in: bool) -> Self {
        Self::from_api_with(error, logged_in, Handled::No)
    }

    /// `handled` unless mod.io rejected our credentials (HTTP 401); when
    /// nothing else handled it, whether it is an outage or `ApiClient` reported
    /// it.
    fn from_api_with(error: ApiError, logged_in: bool, handled: Handled) -> Self {
        let handled = if error.is_unauthorized() {
            Handled::CredentialsRejected
        } else if handled == Handled::No && error.is_outage() {
            Handled::Outage
        } else if handled == Handled::No && error.reported {
            Handled::Reported
        } else {
            handled
        };
        Self {
            rate_limited: error.is_rate_limited(),
            retry_after_secs: error.retry_after_secs,
            message: format_api_error_logged_in(error, logged_in),
            handled,
        }
    }

    /// True when mod.io rate limited the request.
    pub(crate) fn is_rate_limited(&self) -> bool {
        self.rate_limited
    }

    /// The version the user picked is gone: its author deleted or replaced
    /// the file on mod.io.
    pub(crate) fn modfile_deleted(mod_name: &str) -> Self {
        Self::new(
            format!(
                "This version of {mod_name} is no longer on mod.io. Its author deleted or replaced it. Pick another version, or install the latest one."
            ),
            Handled::ModfileDeleted,
        )
    }

    /// The failure of a single mod's read (`get_mod`, `get_mod_dependencies`).
    /// Without a session token, a 403 means a private or hidden mod, which
    /// `ApiClient` already logs at info.
    pub(crate) fn from_mod_read(error: ApiError, logged_in: bool, token_sent: bool) -> Self {
        // A 403 is never also a 401, so this never hides a rejected credential.
        let handled = if !token_sent && error.is_forbidden() {
            Handled::SignInRequired
        } else {
            Handled::No
        };
        Self::from_api_with(error, logged_in, handled)
    }

    /// True when mod.io rejected our credentials (HTTP 401), or the read was
    /// skipped because it already rejected the session.
    pub(crate) fn credentials_rejected(&self) -> bool {
        self.handled == Handled::CredentialsRejected
    }

    /// True when the picked version's file was deleted on mod.io.
    pub(crate) fn is_modfile_deleted(&self) -> bool {
        self.handled == Handled::ModfileDeleted
    }

    /// The failure of a read skipped because mod.io already rejected the
    /// session it would have used.
    pub(crate) fn session_rejected() -> Self {
        Self::new(
            "Your mod.io session has expired. Sign in again.".to_string(),
            Handled::CredentialsRejected,
        )
    }

    /// `level` for an ordinary failure; info when the failure was already
    /// handled: mod.io rejected our credentials, the user must sign in to
    /// read the mod, the picked version was deleted, it is an outage, or
    /// `ApiClient` reported it.
    pub(crate) fn log_level(&self, level: log::Level) -> log::Level {
        level_unless_already_handled(self.handled != Handled::No, level)
    }
}

impl std::fmt::Display for ModioError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.message)
    }
}

impl From<String> for ModioError {
    fn from(message: String) -> Self {
        Self::new(message, Handled::No)
    }
}

impl From<&str> for ModioError {
    fn from(message: &str) -> Self {
        message.to_string().into()
    }
}

impl From<ModioError> for String {
    fn from(error: ModioError) -> Self {
        error.message
    }
}

/// Converts an `ApiError` into a user-facing message, preserving the rate-limit
/// and auth hints we surfaced previously.
pub fn format_api_error(error: ApiError) -> String {
    format_api_error_logged_in(error, false)
}

pub fn format_api_error_logged_in(error: ApiError, logged_in: bool) -> String {
    if error.is_rate_limited() {
        let error_ref = error
            .error_ref
            .map(|code| format!(" (error_ref {code})"))
            .unwrap_or_default();
        return format!(
            "{}{error_ref} This applies to your mod.io login session (OAuth). Wait about a minute, then try again.",
            error.message
        );
    }
    if error.is_auth() {
        if logged_in {
            return format!(
                "{}. This mod can be private, or you are not subscribed to it on mod.io.",
                error.message
            );
        }
        return format!(
            "{}. Sign in to mod.io to access private mods you are subscribed to.",
            error.message
        );
    }
    error.message
}

/// True when mod.io reports the mod no longer exists, or a logged-in bearer
/// retry confirmed the caller cannot access it.
pub fn is_mod_unavailable(error: &ApiError) -> bool {
    error.is_not_found() || error.inaccessible_after_bearer_retry
}

pub fn should_cache_dependency_fetch_failure(error: &ApiError) -> bool {
    if error.is_rate_limited() || error.status.is_none() {
        return false;
    }
    error.is_not_found() || error.is_auth()
}

pub(crate) async fn fetch_mod_dependency_ids(
    state: &ModioState,
    mod_id: ModId,
) -> Result<Vec<ModId>, ModioError> {
    if let Some(cached) = state.cached_dependencies(mod_id) {
        return Ok(cached);
    }
    if state.cached_dependency_fetch_failed(mod_id) {
        return Err(format!("Dependencies for mod {mod_id} did not load (cached failure)").into());
    }

    let game_id = state.game_id()?;
    let api = state.api()?;
    let token = state.session_token();
    let logged_in = state.auth_status().logged_in;
    match api
        .get_mod_dependencies(game_id, mod_id, token.as_deref())
        .await
    {
        Ok(list) => {
            let dependency_ids: Vec<ModId> = list.data.into_iter().map(|dep| dep.mod_id).collect();
            state.store_dependencies(mod_id, dependency_ids.clone());
            Ok(dependency_ids)
        }
        Err(error) => {
            if should_cache_dependency_fetch_failure(&error) {
                state.mark_dependency_fetch_failed(mod_id);
            }
            Err(ModioError::from_mod_read(error, logged_in, token.is_some()))
        }
    }
}

/// Writes mod metadata and related cache entries from a list or detail response.
pub(crate) fn seed_mod_cache(state: &ModioState, mod_: &ModObject) {
    if let Some(file) = &mod_.modfile {
        state.store_latest_file_id(mod_.id, file.id);
    }
    if !mod_.dependencies {
        state.store_dependencies(mod_.id, Vec::new());
    }
    state.store_mod(mod_.clone());
}

// Short-lived and rarely moved; boxing `Found` would touch every call site for no gain.
#[allow(clippy::large_enum_variant)]
#[derive(Clone)]
pub(crate) enum ModFetchOutcome {
    Found(ModObject),
    Unavailable,
    Failed(ModioError),
}

pub(crate) async fn fetch_mod_outcome(state: &ModioState, mod_id: ModId) -> ModFetchOutcome {
    if state.cached_mod_unavailable(mod_id) {
        return ModFetchOutcome::Unavailable;
    }

    if let Some(mod_) = state.cached_mod(mod_id) {
        seed_mod_cache(state, &mod_);
        return ModFetchOutcome::Found(mod_);
    }

    let game_id = match state.game_id() {
        Ok(game_id) => game_id,
        Err(message) => return ModFetchOutcome::Failed(message.into()),
    };
    let api = match state.api() {
        Ok(api) => api,
        Err(message) => return ModFetchOutcome::Failed(message.into()),
    };
    let token = state.session_token();

    let outcome = match with_rate_limit_retry(Some("mod fetch"), || {
        api.get_mod(game_id, mod_id, token.as_deref())
    })
    .await
    {
        Ok(mod_) => {
            seed_mod_cache(state, &mod_);
            ModFetchOutcome::Found(mod_)
        }
        Err(error) => {
            if is_mod_unavailable(&error) {
                ModFetchOutcome::Unavailable
            } else {
                ModFetchOutcome::Failed(ModioError::from_mod_read(
                    error,
                    state.auth_status().logged_in,
                    token.is_some(),
                ))
            }
        }
    };

    if matches!(outcome, ModFetchOutcome::Unavailable) {
        state.mark_mod_unavailable(mod_id);
    }

    outcome
}

/// Ids per `id-in` batch request; keeps the query string well under typical URL
/// length limits.
const BATCH_FETCH_CHUNK_SIZE: usize = 100;

/// Fetches multiple mods with one `id-in` request per chunk of `mod_ids`
/// instead of one request per mod. Already-cached ids (found, unavailable) are
/// resolved from cache without any request. Any id the batch call doesn't
/// return — e.g. a private mod the api key alone can't see, or the whole batch
/// request failing — falls back to [`fetch_mod_outcome`], which retries with a
/// bearer token and handles rate limits/unavailability per mod. A rate-limited
/// batch request is retried once, after mod.io's `Retry-After` window (see
/// [`with_rate_limit_retry`]). A batch request still rate limited after that
/// retry is the exception: its ids and those of every later chunk fail with
/// that error, without any per-mod request, since those would only be rate
/// limited too.
pub(crate) async fn fetch_mod_outcomes_batch(
    state: &ModioState,
    mod_ids: &[ModId],
) -> HashMap<ModId, ModFetchOutcome> {
    let mut outcomes = HashMap::with_capacity(mod_ids.len());
    let mut pending = Vec::new();

    for &mod_id in mod_ids {
        if state.cached_mod_unavailable(mod_id) {
            outcomes.insert(mod_id, ModFetchOutcome::Unavailable);
            continue;
        }
        if let Some(mod_) = state.cached_mod(mod_id) {
            seed_mod_cache(state, &mod_);
            outcomes.insert(mod_id, ModFetchOutcome::Found(mod_));
            continue;
        }
        pending.push(mod_id);
    }

    if pending.is_empty() {
        return outcomes;
    }

    let game_id = match state.game_id() {
        Ok(game_id) => game_id,
        Err(message) => {
            for mod_id in pending {
                outcomes.insert(mod_id, ModFetchOutcome::Failed(message.clone().into()));
            }
            return outcomes;
        }
    };
    let api = match state.api() {
        Ok(api) => api,
        Err(message) => {
            for mod_id in pending {
                outcomes.insert(mod_id, ModFetchOutcome::Failed(message.clone().into()));
            }
            return outcomes;
        }
    };
    let session = state.session_token();

    // Set once a batch request is still rate limited after its retry: every
    // id left fails with that error, without further requests.
    let mut rate_limit_error: Option<ModioError> = None;

    for chunk in pending.chunks(BATCH_FETCH_CHUNK_SIZE) {
        let mut found_ids = HashSet::new();
        if rate_limit_error.is_none() {
            match with_rate_limit_retry(Some("batch mod fetch"), || {
                api.get_mods_by_id(game_id, chunk)
            })
            .await
            {
                Ok(list) => {
                    for mod_ in list.data {
                        found_ids.insert(mod_.id);
                        seed_mod_cache(state, &mod_);
                        outcomes.insert(mod_.id, ModFetchOutcome::Found(mod_));
                    }
                }
                Err(error) if error.is_rate_limited() => {
                    log::log!(
                        caller_log_level(&error, log::Level::Warn),
                        "Batch mod fetch still rate limited after its retry, skipping per-mod requests: {}",
                        error.message
                    );
                    rate_limit_error =
                        Some(ModioError::from_api(error, state.auth_status().logged_in));
                }
                Err(error) => {
                    log::log!(
                        caller_log_level(&error, log::Level::Warn),
                        "Batch mod fetch failed, falling back to per-mod requests: {}",
                        error.message
                    );
                }
            }
        }

        if let Some(error) = &rate_limit_error {
            for &mod_id in chunk {
                outcomes.insert(mod_id, ModFetchOutcome::Failed(error.clone()));
            }
            continue;
        }

        for &mod_id in chunk {
            if found_ids.contains(&mod_id) {
                continue;
            }
            let outcome = if state.session_rejected(session.as_deref()) {
                ModFetchOutcome::Failed(ModioError::session_rejected())
            } else {
                // fetch_mod_outcome already marks unavailable/caches as needed.
                fetch_mod_outcome(state, mod_id).await
            };
            outcomes.insert(mod_id, outcome);
        }
    }

    outcomes
}

pub(crate) async fn fetch_mod_object(
    state: &ModioState,
    mod_id: ModId,
) -> Result<ModObject, ModioError> {
    match fetch_mod_outcome(state, mod_id).await {
        ModFetchOutcome::Found(mod_) => Ok(mod_),
        ModFetchOutcome::Unavailable => {
            Err(format!("Mod {mod_id} is no longer available on mod.io.").into())
        }
        ModFetchOutcome::Failed(error) => Err(error),
    }
}

/// An error that can say whether mod.io rate limited the request, and how long
/// mod.io asked us to wait.
pub(crate) trait MaybeRateLimited: std::fmt::Display {
    fn is_rate_limited(&self) -> bool;
    /// The `Retry-After` mod.io sent with the rate limit, in seconds.
    fn retry_after_secs(&self) -> Option<u64>;
}

impl MaybeRateLimited for ApiError {
    fn is_rate_limited(&self) -> bool {
        ApiError::is_rate_limited(self)
    }

    fn retry_after_secs(&self) -> Option<u64> {
        self.retry_after_secs
    }
}

impl MaybeRateLimited for ModioError {
    fn is_rate_limited(&self) -> bool {
        ModioError::is_rate_limited(self)
    }

    fn retry_after_secs(&self) -> Option<u64> {
        self.retry_after_secs
    }
}

/// Runs `operation`; when mod.io rate limits it, logs the retry at info and
/// runs it once more, returning that result whatever it is. The retry does not
/// sleep itself: `operation` must send through the shared `ApiClient`, which
/// holds every request after a 429 until mod.io's `Retry-After` window ends
/// ([`DEFAULT_RETRY_AFTER_SECS`](crate::modio_api::DEFAULT_RETRY_AFTER_SECS)
/// when mod.io sends none). `request` names the request in the log line, e.g.
/// `Some("batch mod fetch")`.
pub(crate) async fn with_rate_limit_retry<T, E, F, Fut>(
    request: Option<&str>,
    mut operation: F,
) -> Result<T, E>
where
    E: MaybeRateLimited,
    F: FnMut() -> Fut,
    Fut: std::future::Future<Output = Result<T, E>>,
{
    match operation().await {
        Err(error) if error.is_rate_limited() => {
            let on_request = request
                .map(|request| format!(" on {request}"))
                .unwrap_or_default();
            let wait = match error.retry_after_secs() {
                Some(secs) => format!("retrying after the {secs} seconds mod.io asked for"),
                None => "retrying, mod.io gave no Retry-After".to_string(),
            };
            log::info!("mod.io rate limit hit{on_request}, {wait}: {error}");
            operation().await
        }
        result => result,
    }
}

pub(crate) async fn subscribe_to_mod(state: &ModioState, mod_id: ModId) -> Result<(), ModioError> {
    log::info!("Subscribing to mod {mod_id}");
    state
        .with_oauth_request("subscribe_to_mod", || async {
            let game_id = state.game_id()?;
            let api = state.api()?;
            let token = state.require_token()?;
            match api.subscribe(&token, game_id, mod_id).await {
                Ok(()) => {
                    state.add_subscribed_mod_id(mod_id);
                    log::info!("Subscribed to mod {mod_id}");
                    Ok(())
                }
                Err(error) if error.is_conflict() => {
                    state.add_subscribed_mod_id(mod_id);
                    log::debug!("Mod {mod_id} already subscribed");
                    Ok(())
                }
                Err(error) => Err(ModioError::from_api(error, false)),
            }
        })
        .await
}

pub(crate) async fn unsubscribe_from_mod(
    state: &ModioState,
    mod_id: ModId,
) -> Result<(), ModioError> {
    log::info!("Unsubscribing from mod {mod_id}");
    state
        .with_oauth_request("unsubscribe_from_mod", || async {
            let game_id = state.game_id()?;
            let api = state.api()?;
            let token = state.require_token()?;
            match api.unsubscribe(&token, game_id, mod_id).await {
                Ok(()) => {
                    state.remove_subscribed_mod_id(mod_id);
                    log::info!("Unsubscribed from mod {mod_id}");
                    Ok(())
                }
                Err(error) if error.is_not_found() || error.is_not_subscribed() => {
                    state.remove_subscribed_mod_id(mod_id);
                    log::debug!("Mod {mod_id} was not subscribed");
                    Ok(())
                }
                Err(error) => Err(ModioError::from_api(error, false)),
            }
        })
        .await
}

pub(crate) async fn fetch_subscribed_mod_ids(state: &ModioState) -> Result<Vec<ModId>, ModioError> {
    if let Some(cached) = state.cached_subscribed_mod_ids() {
        return Ok(cached);
    }

    let mod_ids = state
        .with_oauth_request("fetch_subscribed_mod_ids", || async {
            const PAGE_LIMIT: u32 = 100;
            let game_id = state.game_id()?;
            let api = state.api()?;
            let token = state.require_token()?;

            let mut mod_ids: Vec<ModId> = Vec::new();
            let mut offset: u32 = 0;
            loop {
                let query = ModQuery {
                    limit: PAGE_LIMIT,
                    offset,
                    ..ModQuery::default()
                };
                let list = api
                    .get_user_subscriptions(&token, game_id, &query)
                    .await
                    .map_err(|error| ModioError::from_api(error, false))?;
                let count = list.data.len() as u32;
                let total = list.result_total;
                // Seed the caches so browse, detail, and install flows can reuse
                // the mod objects without extra per-mod requests.
                for mod_ in list.data {
                    let mod_id = mod_.id;
                    mod_ids.push(mod_id);
                    seed_mod_cache(state, &mod_);
                }
                offset = offset.saturating_add(count);
                if count < PAGE_LIMIT || count == 0 || offset >= total {
                    break;
                }
            }

            mod_ids.sort_unstable();
            mod_ids.dedup();
            Ok::<_, ModioError>(mod_ids)
        })
        .await?;

    state.store_subscribed_mod_ids(mod_ids.clone());
    log::info!("Found {} subscribed mod(s)", mod_ids.len());
    Ok(mod_ids)
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ModioStatus {
    pub configured: bool,
    pub message: Option<String>,
    /// mod.io refused the game API key this build embeds; the user must update.
    pub api_key_refused: bool,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct AuthStatus {
    pub logged_in: bool,
    pub username: Option<String>,
    pub session_expired: bool,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ModSummary {
    pub id: ModId,
    pub name: String,
    pub summary: String,
    pub profile_url: String,
    pub logo_url: String,
    pub downloads_total: u32,
    pub subscribers_total: u32,
    pub popularity_rank: Option<u32>,
    pub tags: Vec<String>,
    pub date_updated: String,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ModDetail {
    pub id: ModId,
    pub name: String,
    pub summary: String,
    pub profile_url: String,
    pub logo_url: String,
    pub hero_image_url: String,
    pub downloads_total: u32,
    pub downloads_today: u32,
    pub subscribers_total: u32,
    pub popularity_rank: Option<u32>,
    pub tags: Vec<String>,
    pub date_added: String,
    pub date_updated: String,
    pub date_live: String,
    pub description_html: Option<String>,
    pub submitted_by_username: String,
    pub submitted_by_profile_url: String,
    pub submitted_by_avatar_url: Option<String>,
    pub ratings_display_text: String,
    pub ratings_percentage_positive: u32,
    pub ratings_positive: u32,
    pub ratings_negative: u32,
    /// Current user's rating for this mod: `1` positive, `-1` negative, `0` none.
    pub user_rating: i8,
    pub media_image_urls: Vec<String>,
    pub has_dependencies: bool,
    pub homepage_url: Option<String>,
    pub file_id: Option<FileId>,
    /// True when mod.io admin status is archived (3).
    pub is_archived: bool,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ModFileEntry {
    pub id: FileId,
    pub version: String,
    pub filename: String,
    pub filesize: u64,
    pub date_added: String,
    pub changelog: String,
    pub downloadable: bool,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ModFileListResult {
    pub files: Vec<ModFileEntry>,
    pub latest_file_id: Option<FileId>,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ModDependency {
    pub id: ModId,
    pub name: String,
    pub profile_url: String,
    pub logo_url: String,
    pub submitted_by_username: String,
    pub date_updated: String,
    pub downloads_total: u32,
    pub file_size_bytes: Option<u64>,
    pub unavailable: bool,
    pub unavailable_reason: Option<String>,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ModDependencyListResult {
    pub mods: Vec<ModDependency>,
    pub total: u32,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ModListResult {
    pub mods: Vec<ModSummary>,
    pub total: u32,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ListModsParams {
    pub search: Option<String>,
    #[serde(default)]
    pub mod_type: ModTypeFilter,
    #[serde(default)]
    pub category_tags_in: Vec<String>,
    #[serde(default)]
    pub category_tags_not_in: Vec<String>,
    #[serde(default)]
    pub sort: ModSort,
    #[serde(default)]
    pub sort_dir: SortDir,
    #[serde(default = "default_mod_limit")]
    pub limit: u32,
    #[serde(default)]
    pub offset: u32,
}

#[derive(Deserialize, Default, Copy, Clone)]
#[serde(rename_all = "camelCase")]
pub enum ModTypeFilter {
    #[default]
    All,
    Plugin,
    Blueprint,
}

fn mod_type_tag(filter: ModTypeFilter) -> Option<&'static str> {
    match filter {
        ModTypeFilter::All => None,
        ModTypeFilter::Plugin => Some("Plugin"),
        ModTypeFilter::Blueprint => Some("Blueprint"),
    }
}

fn default_mod_limit() -> u32 {
    20
}

#[derive(Deserialize, Default, Copy, Clone)]
#[serde(rename_all = "camelCase")]
pub enum ModSort {
    RecentlyAdded,
    LastUpdated,
    #[default]
    Trending,
    MostPopular,
    MostSubscribers,
    HighestRated,
    Alphabetical,
}

#[derive(Deserialize, Default, Copy, Clone)]
#[serde(rename_all = "camelCase")]
pub enum SortDir {
    #[default]
    Desc,
    Asc,
}

fn mod_sort_field(sort: ModSort) -> &'static str {
    match sort {
        // https://docs.mod.io/restapiref/#get-mods
        ModSort::RecentlyAdded => "date_live",
        ModSort::LastUpdated => "date_updated",
        ModSort::Trending => "downloads_today",
        ModSort::MostPopular => "downloads_total",
        ModSort::MostSubscribers => "subscribers_total",
        ModSort::HighestRated => "ratings_weighted_aggregate",
        ModSort::Alphabetical => "name",
    }
}

fn build_mod_query(params: &ListModsParams) -> ModQuery {
    let mut query = ModQuery {
        limit: params.limit.clamp(1, 100),
        offset: params.offset,
        sort_field: Some(mod_sort_field(params.sort)),
        sort_desc: matches!(params.sort_dir, SortDir::Desc),
        ..Default::default()
    };

    if let Some(search) = params
        .search
        .as_ref()
        .map(|value| value.trim())
        .filter(|value| !value.is_empty())
    {
        query.search = Some(search.to_string());
    }

    if let Some(tag) = mod_type_tag(params.mod_type) {
        query.tags.push(tag.to_string());
    }

    if !params.category_tags_in.is_empty() {
        query.tags_in = params.category_tags_in.clone();
    }

    if !params.category_tags_not_in.is_empty() {
        query.tags_not_in = params.category_tags_not_in.clone();
    }

    query
}

fn timestamp_to_iso(secs: i64) -> String {
    if secs <= 0 {
        return String::new();
    }
    time::OffsetDateTime::from_unix_timestamp(secs)
        .ok()
        .and_then(|dt| {
            dt.format(&time::format_description::well_known::Rfc3339)
                .ok()
        })
        .unwrap_or_default()
}

fn mod_to_summary(mod_: ModObject) -> ModSummary {
    ModSummary {
        id: mod_.id,
        name: mod_.name,
        summary: mod_.summary,
        profile_url: mod_.profile_url,
        logo_url: mod_.logo.thumb_320x180,
        downloads_total: mod_.stats.downloads_total,
        subscribers_total: mod_.stats.subscribers_total,
        popularity_rank: Some(mod_.stats.popularity_rank_position),
        tags: mod_.tags.into_iter().map(|tag| tag.name).collect(),
        date_updated: timestamp_to_iso(mod_.date_updated),
    }
}

fn mod_to_detail(mod_: ModObject) -> ModDetail {
    let media_image_urls: Vec<String> = mod_
        .media
        .images
        .iter()
        .map(|image| image.original.clone())
        .collect();
    let hero_image_url = media_image_urls
        .first()
        .cloned()
        .unwrap_or_else(|| mod_.logo.original.clone());
    let file_id = mod_.modfile.as_ref().map(|file| file.id);
    let submitted_by_avatar_url = mod_.submitted_by.avatar_thumb();
    let is_archived = is_mod_archived(&mod_);
    let tags: Vec<String> = mod_.tags.into_iter().map(|tag| tag.name).collect();

    ModDetail {
        id: mod_.id,
        name: mod_.name,
        summary: mod_.summary,
        profile_url: mod_.profile_url,
        logo_url: mod_.logo.thumb_320x180,
        hero_image_url,
        downloads_total: mod_.stats.downloads_total,
        downloads_today: mod_.stats.downloads_today,
        subscribers_total: mod_.stats.subscribers_total,
        popularity_rank: Some(mod_.stats.popularity_rank_position),
        tags,
        date_added: timestamp_to_iso(mod_.date_added),
        date_updated: timestamp_to_iso(mod_.date_updated),
        date_live: timestamp_to_iso(mod_.date_live),
        description_html: mod_.description,
        submitted_by_username: mod_.submitted_by.username,
        submitted_by_profile_url: mod_.submitted_by.profile_url,
        submitted_by_avatar_url,
        ratings_display_text: mod_.stats.ratings_display_text,
        ratings_percentage_positive: mod_.stats.ratings_percentage_positive,
        ratings_positive: mod_.stats.ratings_positive,
        ratings_negative: mod_.stats.ratings_negative,
        user_rating: 0,
        media_image_urls,
        has_dependencies: mod_.dependencies,
        homepage_url: mod_.homepage_url,
        file_id,
        is_archived,
    }
}

pub(crate) fn modfile_version_label(file: &Modfile) -> String {
    if file.version.trim().is_empty() {
        file.filename.clone()
    } else {
        file.version.clone()
    }
}

fn mod_file_to_entry(file: Modfile) -> ModFileEntry {
    ModFileEntry {
        id: file.id,
        version: modfile_version_label(&file),
        filename: file.filename,
        filesize: file.filesize,
        date_added: timestamp_to_iso(file.date_added),
        changelog: file.changelog,
        downloadable: !file.download.binary_url.is_empty(),
    }
}

fn mod_to_dependency(mod_: ModObject) -> ModDependency {
    if is_mod_archived(&mod_) {
        return ModDependency {
            id: mod_.id,
            name: mod_.name,
            profile_url: mod_.profile_url,
            logo_url: mod_.logo.thumb_320x180,
            submitted_by_username: mod_.submitted_by.username,
            date_updated: timestamp_to_iso(mod_.date_updated),
            downloads_total: mod_.stats.downloads_total,
            file_size_bytes: None,
            unavailable: true,
            unavailable_reason: Some("Archived on mod.io.".into()),
        };
    }
    let file_size_bytes = mod_.modfile.as_ref().map(|file| file.filesize);
    ModDependency {
        id: mod_.id,
        name: mod_.name,
        profile_url: mod_.profile_url,
        logo_url: mod_.logo.thumb_320x180,
        submitted_by_username: mod_.submitted_by.username,
        date_updated: timestamp_to_iso(mod_.date_updated),
        downloads_total: mod_.stats.downloads_total,
        file_size_bytes,
        unavailable: false,
        unavailable_reason: None,
    }
}

fn unavailable_dependency(id: ModId, reason: String) -> ModDependency {
    ModDependency {
        id,
        name: format!("Mod {id}"),
        profile_url: String::new(),
        logo_url: String::new(),
        submitted_by_username: String::new(),
        date_updated: String::new(),
        downloads_total: 0,
        file_size_bytes: None,
        unavailable: true,
        unavailable_reason: Some(reason),
    }
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct UserProfile {
    pub username: String,
    pub profile_url: String,
    pub avatar_url: Option<String>,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ModTagOptions {
    pub plugin_types: Vec<String>,
    pub blueprint_types: Vec<String>,
}

#[tauri::command]
pub fn modio_status(state: State<'_, ModioState>) -> ModioStatus {
    state.status()
}

#[tauri::command]
pub fn clear_mod_api_cache(state: State<'_, ModioState>) {
    state.clear_api_cache();
}

#[tauri::command]
pub async fn get_mod_tag_options(state: State<'_, ModioState>) -> Result<ModTagOptions, String> {
    let game_id = state.game_id()?;
    let api = state.api()?;
    let list = api.get_game_tags(game_id).await.map_err(format_api_error)?;

    let mut plugin_types = Vec::new();
    let mut blueprint_types = Vec::new();

    for option in list.data {
        match option.name.as_str() {
            "Plugin Type" => plugin_types = option.tags,
            "Blueprint Type" => blueprint_types = option.tags,
            _ => {}
        }
    }

    Ok(ModTagOptions {
        plugin_types,
        blueprint_types,
    })
}

fn mod_matches_game(mod_: &ModObject, game_id: u64) -> bool {
    mod_.game_id == 0 || mod_.game_id == game_id
}

/// Appends mods from a browse page, skipping duplicates, wrong-game, and archived entries.
fn append_mod_list_page(
    state: &ModioState,
    game_id: u64,
    seen: &mut HashSet<ModId>,
    mods: &mut Vec<ModSummary>,
    list: ListResponse<ModObject>,
) {
    for mod_ in list.data {
        if !mod_matches_game(&mod_, game_id) || is_mod_archived(&mod_) || !seen.insert(mod_.id) {
            continue;
        }
        seed_mod_cache(state, &mod_);
        mods.push(mod_to_summary(mod_));
    }
}

/// Merges a public browse page with authenticated `/me/mods` and `/me/subscribed` pages.
/// OAuth lists are only passed on the first browse page (`offset == 0`); later pages are public-only.
/// `total` is always the public catalog size so pagination is not inflated by first-page extras.
fn merge_mod_list_results(
    state: &ModioState,
    game_id: u64,
    public: ListResponse<ModObject>,
    user_mods: Option<ListResponse<ModObject>>,
    subscriptions: Option<ListResponse<ModObject>>,
) -> ModListResult {
    let total = public.result_total;
    let mut seen = HashSet::new();
    let mut mods = Vec::new();

    append_mod_list_page(state, game_id, &mut seen, &mut mods, public);

    if let Some(list) = user_mods {
        append_mod_list_page(state, game_id, &mut seen, &mut mods, list);
    }

    if let Some(list) = subscriptions {
        append_mod_list_page(state, game_id, &mut seen, &mut mods, list);
    }

    ModListResult { mods, total }
}

#[tauri::command]
pub async fn list_mods(
    state: State<'_, ModioState>,
    params: ListModsParams,
) -> Result<ModListResult, String> {
    let game_id = state.game_id()?;
    let api = state.api()?;
    let query = build_mod_query(&params);

    let public_list = api
        .get_mods(game_id, &query)
        .await
        .map_err(format_api_error)?;

    // Inject owned/subscribed extras only on the first page so later public pages
    // cannot reintroduce the same IDs as "extras" under a fresh per-request seen set.
    let (user_list, subscriptions) = if params.offset == 0 && state.session_token().is_some() {
        let token = state.require_token()?;
        let mut oauth_query = query.clone();
        oauth_query.offset = 0;
        log::debug!("Listing mods: merging first public page with /me/mods and /me/subscribed");
        let user_list = state
            .with_oauth_request("get_user_mods", || async {
                api.get_user_mods(&token, game_id, &oauth_query)
                    .await
                    .map_err(format_api_error)
            })
            .await?;
        let subscriptions = state
            .with_oauth_request("get_user_subscriptions", || async {
                api.get_user_subscriptions(&token, game_id, &oauth_query)
                    .await
                    .map_err(format_api_error)
            })
            .await?;
        // When this single page already covers every subscription (common
        // case: fewer subscriptions than the browse page size), seed the
        // subscribed-id cache so a subsequent sync doesn't re-fetch
        // /me/subscribed from scratch just to get the same full id list.
        if subscriptions.data.len() as u32 >= subscriptions.result_total {
            let subscribed_ids: Vec<ModId> =
                subscriptions.data.iter().map(|mod_| mod_.id).collect();
            state.store_subscribed_mod_ids(subscribed_ids);
        }
        (Some(user_list), Some(subscriptions))
    } else {
        (None, None)
    };

    Ok(merge_mod_list_results(
        &state,
        game_id,
        public_list,
        user_list,
        subscriptions,
    ))
}

#[tauri::command]
pub async fn get_mod(state: State<'_, ModioState>, mod_id: ModId) -> Result<ModDetail, String> {
    get_mod_inner(&state, mod_id).await
}

pub(crate) async fn get_mod_inner(state: &ModioState, mod_id: ModId) -> Result<ModDetail, String> {
    let mod_ = fetch_mod_object(state, mod_id).await?;
    let mut detail = mod_to_detail(mod_);
    if let Some(token) = state.session_token() {
        let game_id = state.game_id()?;
        let api = state.api()?;
        match api.get_my_rating(&token, game_id, mod_id).await {
            Ok(Some(rating)) => detail.user_rating = rating,
            Ok(None) => {}
            Err(error) => {
                log::log!(
                    caller_log_level(&error, log::Level::Warn),
                    "Did not load user rating for mod {mod_id}: {}",
                    format_api_error(error)
                );
            }
        }
    }
    Ok(detail)
}

#[tauri::command]
pub async fn rate_mod(
    state: State<'_, ModioState>,
    mod_id: ModId,
    rating: i8,
) -> Result<(), String> {
    if !matches!(rating, -1..=1) {
        return Err("Rating must be 1 (positive), -1 (negative), or 0 (clear)".to_string());
    }

    log::info!("Rating mod {mod_id} with {rating}");
    state
        .with_oauth_request("rate_mod", || async {
            let game_id = state.game_id()?;
            let api = state.api()?;
            let token = state.require_token()?;
            api.add_mod_rating(&token, game_id, mod_id, rating)
                .await
                .map_err(format_api_error)?;
            state.invalidate_mod_cache(mod_id);
            log::info!("Rated mod {mod_id} with {rating}");
            Ok(())
        })
        .await
}

#[tauri::command]
pub async fn list_mod_files(
    state: State<'_, ModioState>,
    mod_id: ModId,
) -> Result<ModFileListResult, String> {
    let game_id = state.game_id()?;
    let api = state.api()?;
    let token = state.session_token();

    let mut latest_file_id = state.cached_latest_file_id(mod_id).or_else(|| {
        state.cached_mod(mod_id).and_then(|mod_| {
            mod_.modfile.as_ref().map(|file| {
                state.store_latest_file_id(mod_id, file.id);
                file.id
            })
        })
    });

    if latest_file_id.is_none() {
        latest_file_id = fetch_mod_object(&state, mod_id)
            .await
            .ok()
            .and_then(|mod_| mod_.modfile.map(|file| file.id));
    }

    let files = if let Some(cached) = state.cached_mod_files(mod_id) {
        cached
    } else {
        let list = api
            .get_mod_files(game_id, mod_id, token.as_deref())
            .await
            .map_err(format_api_error)?;
        state.store_mod_files(mod_id, list.data.clone());
        list.data
    };

    let files = files.into_iter().map(mod_file_to_entry).collect();

    Ok(ModFileListResult {
        files,
        latest_file_id,
    })
}

#[tauri::command]
pub async fn list_mod_dependencies(
    state: State<'_, ModioState>,
    mod_id: ModId,
) -> Result<ModDependencyListResult, String> {
    list_mod_dependencies_inner(&state, mod_id).await
}

pub(crate) async fn list_mod_dependencies_inner(
    state: &ModioState,
    mod_id: ModId,
) -> Result<ModDependencyListResult, String> {
    let dependency_ids = fetch_mod_dependency_ids(state, mod_id).await?;

    let outcomes = fetch_mod_outcomes_batch(state, &dependency_ids).await;
    let mut mods = Vec::with_capacity(dependency_ids.len());
    for dependency_id in dependency_ids {
        let outcome = outcomes
            .get(&dependency_id)
            .cloned()
            .unwrap_or(ModFetchOutcome::Failed(
                format!("Mod {dependency_id} was not returned by the batch fetch").into(),
            ));
        match outcome {
            ModFetchOutcome::Found(mod_) => mods.push(mod_to_dependency(mod_)),
            ModFetchOutcome::Unavailable => mods.push(unavailable_dependency(
                dependency_id,
                format!("Mod {dependency_id} is no longer available on mod.io."),
            )),
            ModFetchOutcome::Failed(error) => {
                log::log!(
                    error.log_level(log::Level::Warn),
                    "Did not load dependency {dependency_id} for mod {mod_id}: {error}"
                );
                mods.push(unavailable_dependency(dependency_id, error.message));
            }
        }
    }

    Ok(ModDependencyListResult {
        total: mods.len() as u32,
        mods,
    })
}

#[tauri::command]
pub async fn get_user_profile(state: State<'_, ModioState>) -> Result<UserProfile, String> {
    let api = state.api()?;
    let token = state.require_token()?;
    let user = api
        .get_authenticated_user(&token)
        .await
        .map_err(format_api_error)?;

    Ok(UserProfile {
        avatar_url: user.avatar_thumb(),
        username: user.username,
        profile_url: user.profile_url,
    })
}

#[tauri::command]
pub async fn list_user_mods(state: State<'_, ModioState>) -> Result<ModListResult, String> {
    let game_id = state.game_id()?;
    let api = state.api()?;
    let token = state.require_token()?;
    let query = ModQuery {
        limit: 100,
        ..ModQuery::default()
    };
    let list = api
        .get_user_mods(&token, game_id, &query)
        .await
        .map_err(format_api_error)?;

    let mods = list
        .data
        .into_iter()
        .filter(|mod_| mod_matches_game(mod_, game_id) && !is_mod_archived(mod_))
        .map(|mod_| {
            seed_mod_cache(&state, &mod_);
            mod_to_summary(mod_)
        })
        .collect();
    let total = list.result_total;

    Ok(ModListResult { mods, total })
}

#[cfg(test)]
mod format_api_error_tests {
    use super::*;
    use crate::modio_api::ApiError;

    fn auth_error() -> ApiError {
        ApiError {
            status: Some(403),
            error_ref: None,
            message: "The mod ID you have included in your request could not be found.".to_string(),
            retry_after_secs: None,
            inaccessible_after_bearer_retry: false,
            connection_failed: false,
            reported: false,
        }
    }

    #[test]
    fn logged_out_auth_error_suggests_sign_in() {
        let message = format_api_error_logged_in(auth_error(), false);
        assert!(message.contains("Sign in to mod.io"));
    }

    #[test]
    fn logged_in_auth_error_explains_private_or_unsubscribed() {
        let message = format_api_error_logged_in(auth_error(), true);
        assert!(message.contains("private"));
        assert!(message.contains("not subscribed"));
        assert!(!message.contains("Sign in to mod.io"));
    }
}

#[cfg(test)]
mod is_mod_unavailable_tests {
    use super::*;
    use crate::modio_api::ApiError;

    fn error(status: Option<u16>, inaccessible_after_bearer_retry: bool) -> ApiError {
        ApiError {
            status,
            error_ref: None,
            message: "test".to_string(),
            retry_after_secs: None,
            inaccessible_after_bearer_retry,
            connection_failed: false,
            reported: false,
        }
    }

    #[test]
    fn treats_404_as_unavailable() {
        assert!(is_mod_unavailable(&error(Some(404), false)));
    }

    #[test]
    fn treats_bearer_retry_client_errors_as_unavailable() {
        assert!(is_mod_unavailable(&error(Some(403), true)));
        assert!(is_mod_unavailable(&error(Some(400), true)));
    }

    #[test]
    fn logged_out_403_is_not_unavailable() {
        assert!(!is_mod_unavailable(&error(Some(403), false)));
    }

    #[test]
    fn logged_out_mod_not_found_403_is_unavailable() {
        let mut err = error(Some(403), false);
        err.error_ref = Some(15024);
        assert!(is_mod_unavailable(&err));
    }

    #[test]
    fn transient_and_session_errors_are_not_unavailable() {
        assert!(!is_mod_unavailable(&error(Some(401), false)));
        assert!(!is_mod_unavailable(&error(Some(429), false)));
        assert!(!is_mod_unavailable(&error(Some(503), false)));
        assert!(!is_mod_unavailable(&error(None, false)));
    }
}

#[cfg(test)]
mod build_mod_query_tests {
    use super::*;

    fn base_params() -> ListModsParams {
        ListModsParams {
            search: None,
            mod_type: ModTypeFilter::Plugin,
            category_tags_in: vec![],
            category_tags_not_in: vec![],
            sort: ModSort::default(),
            sort_dir: SortDir::default(),
            limit: default_mod_limit(),
            offset: 0,
        }
    }

    #[test]
    fn single_category_tag_uses_tags_in() {
        let mut params = base_params();
        params.category_tags_in = vec!["Controls".to_string()];

        let query = build_mod_query(&params);

        assert_eq!(query.tags, vec!["Plugin".to_string()]);
        assert_eq!(query.tags_in, vec!["Controls".to_string()]);
        assert!(query.tags_not_in.is_empty());
    }

    #[test]
    fn multiple_category_tags_use_tags_in() {
        let mut params = base_params();
        params.category_tags_in = vec!["Controls".to_string(), "UI".to_string()];

        let query = build_mod_query(&params);

        assert_eq!(query.tags, vec!["Plugin".to_string()]);
        assert_eq!(
            query.tags_in,
            vec!["Controls".to_string(), "UI".to_string()]
        );
        assert!(query.tags_not_in.is_empty());
    }

    #[test]
    fn category_tags_not_in_uses_tags_not_in() {
        let mut params = base_params();
        params.category_tags_not_in = vec!["Gameplay".to_string()];

        let query = build_mod_query(&params);

        assert_eq!(query.tags, vec!["Plugin".to_string()]);
        assert!(query.tags_in.is_empty());
        assert_eq!(query.tags_not_in, vec!["Gameplay".to_string()]);
    }

    #[test]
    fn category_tags_in_and_not_in_combine() {
        let mut params = base_params();
        params.category_tags_in = vec!["Controls".to_string()];
        params.category_tags_not_in = vec!["UI".to_string(), "Audio".to_string()];

        let query = build_mod_query(&params);

        assert_eq!(query.tags, vec!["Plugin".to_string()]);
        assert_eq!(query.tags_in, vec!["Controls".to_string()]);
        assert_eq!(
            query.tags_not_in,
            vec!["UI".to_string(), "Audio".to_string()]
        );
    }
}

#[cfg(test)]
mod archived_mod_tests {
    use super::*;

    fn sample_mod(id: u64, status: u8) -> ModObject {
        serde_json::from_str(&format!(
            r#"{{"id":{id},"game_id":1,"status":{status},"name":"Mod {id}","modfile":null}}"#
        ))
        .unwrap()
    }

    #[test]
    fn append_mod_list_page_skips_archived() {
        let state = ModioState::from_env();
        let mut seen = HashSet::new();
        let mut mods = Vec::new();
        let list = ListResponse {
            data: vec![sample_mod(10, 1), sample_mod(20, 3), sample_mod(30, 1)],
            result_total: 3,
        };

        append_mod_list_page(&state, 1, &mut seen, &mut mods, list);

        assert_eq!(mods.len(), 2);
        assert_eq!(mods[0].id, ModId(10));
        assert_eq!(mods[1].id, ModId(30));
        assert!(!seen.contains(&ModId(20)));
    }

    #[test]
    fn mod_to_dependency_marks_archived_unavailable() {
        let dep = mod_to_dependency(sample_mod(42, 3));
        assert!(dep.unavailable);
        assert_eq!(
            dep.unavailable_reason.as_deref(),
            Some("Archived on mod.io.")
        );
        assert_eq!(dep.name, "Mod 42");
    }

    #[test]
    fn mod_to_detail_sets_is_archived() {
        let detail = mod_to_detail(sample_mod(7, 3));
        assert!(detail.is_archived);

        let accepted = mod_to_detail(sample_mod(8, 1));
        assert!(!accepted.is_archived);
    }
}
