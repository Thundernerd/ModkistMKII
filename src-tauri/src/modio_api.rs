//! Minimal mod.io v1 REST client built on `reqwest` + `serde`.
//!
//! Replaces the `modio` crate so we control headers, error handling, logging
//! and rate-limit behavior directly. All requests target a single host
//! (`https://g-{game_id}.modapi.io/v1` by default). Mod metadata and dependency
//! reads try the game `api_key` first; when that fails and a bearer token is
//! available, the same request is retried with OAuth (e.g. private subscribed
//! mods). A failed bearer retry is marked inaccessible unless it is a 5xx, 429,
//! 401, or transport error. Failures on the api-key attempt are logged at debug
//! level when a bearer retry is planned, except a 401 (see below). Other OAuth-only endpoints always use
//! the bearer token.
//!
//! A 401 on a bearer request goes to the token-rejected hook (sign out, prompt
//! re-login) and is not reported to Sentry; later requests with that token fail
//! locally without calling mod.io. A 401 on an api_key request means the game
//! API key itself was refused: it is reported once per client, then logged at
//! info, and the api-key-refused hook is called once so the app can tell the
//! user to update.

use std::collections::HashSet;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use serde::de::DeserializeOwned;
use serde::Deserialize;

use crate::mod_ids::{FileId, ModId};

const PLATFORM_HEADER: &str = "windows";
const DEFAULT_HOST: &str = "api.mod.io";
const TEST_HOST: &str = "api.test.mod.io";
const USER_AGENT: &str = concat!("Modkist/", env!("CARGO_PKG_VERSION"));

/// Minimum spacing between any two mod.io requests. mod.io enforces a global
/// "too many requests in a short period" limiter (error_ref 11008) that trips on
/// bursts even when the per-minute quota is fine, so we pace every call.
const MIN_REQUEST_INTERVAL: Duration = Duration::from_millis(110);

/// How long to hold off every request after a rate limit when mod.io sends no
/// `Retry-After`. Its limits reset after a minute.
pub(crate) const DEFAULT_RETRY_AFTER_SECS: u64 = 60;

/// mod.io `error_ref` codes that every caller checking them treats as a benign
/// no-op (already in the desired state) rather than a real failure: "not
/// subscribed" (15005, from unsubscribe) and "rating already applied/no
/// rating to retract" (15028/15043, from rate). Logged at debug level
/// instead of warn/error so they don't get reported as crashes. Checked both
/// from the parsed `ApiError` (see `ApiError::is_expected_no_op`) and
/// straight off the `X-Modio-Error-Ref` response header in `log_response`,
/// which runs before the body is read.
const EXPECTED_NO_OP_ERROR_REFS: [u32; 3] = [15005, 15028, 15043];

/// mod.io `error_ref` for "The mod ID you have included in your request could
/// not be found." mod.io returns it as HTTP 403 (not 404) for mods that were
/// deleted or hidden, e.g. when an installed mod is later removed. Callers treat
/// it like a 404 ("mod unavailable"), so it is logged at info level instead of
/// warn/error to keep it out of Sentry.
const MOD_NOT_FOUND_ERROR_REF: u32 = 15024;

/// mod.io `error_ref` for "The requested file id could not be found." Returned
/// (HTTP 404) when a mod author deletes a file that is still installed locally,
/// e.g. while resolving the installed version label. Callers already handle it
/// gracefully, so it is logged at info level instead of error to keep it out of
/// Sentry.
const MODFILE_NOT_FOUND_ERROR_REF: u32 = 14000;

/// mod.io `error_ref` codes meaning the requested mod or file no longer exists.
/// Logged at info level since callers treat them as "unavailable".
const NOT_FOUND_ERROR_REFS: [u32; 2] = [MOD_NOT_FOUND_ERROR_REF, MODFILE_NOT_FOUND_ERROR_REF];

/// mod.io `error_ref` for an expired, revoked or malformed access token.
const TOKEN_REJECTED_ERROR_REF: u32 = 11005;

/// mod.io `error_ref` codes meaning the game API key itself was refused
/// (missing, malformed or invalid). Every public read then fails the same way,
/// so the first refusal per client is reported and later ones logged at info.
const API_KEY_REFUSED_ERROR_REFS: [u32; 3] = [11000, 11001, 11002];

/// mod.io `error_ref` codes `/oauth/emailexchange` returns (HTTP 401) for a
/// security code the user got wrong: already redeemed (11011), expired (11012),
/// invalid (11014) or used up (11147). The user is told and can request a new
/// code, so these are logged at info level instead of being reported.
const SECURITY_CODE_REFUSED_ERROR_REFS: [u32; 4] = [11011, 11012, 11014, 11147];

/// Error returned by any mod.io API call. Captures the HTTP status, the mod.io
/// `error_ref`, the server message and the `Retry-After` value (seconds) so the
/// caller can distinguish rate limits, auth failures and missing resources.
#[derive(Debug, Clone)]
pub struct ApiError {
    pub status: Option<u16>,
    pub error_ref: Option<u32>,
    pub message: String,
    pub retry_after_secs: Option<u64>,
    /// Set when an api-key GET failed and the bearer retry also failed with a
    /// response that means the caller cannot access the mod (not 5xx / 429 / 401
    /// / transport). Callers treat this as "mod unavailable".
    pub inaccessible_after_bearer_retry: bool,
    /// Set when the connection failed: mod.io could not be reached, or it hung
    /// up before the whole response arrived.
    pub(crate) connection_failed: bool,
    /// Set when `ApiClient` reported this failure to Sentry (logged at error).
    /// Callers then log it at info: a second report would carry their ids,
    /// and Sentry would open one issue per mod.
    pub(crate) reported: bool,
}

impl ApiError {
    fn connection_failed(message: String) -> Self {
        Self {
            connection_failed: true,
            ..Self::unparsable(message)
        }
    }

    /// The error for a complete response that is not the JSON we expect.
    fn unparsable(message: String) -> Self {
        Self {
            status: None,
            error_ref: None,
            message,
            retry_after_secs: None,
            inaccessible_after_bearer_retry: false,
            connection_failed: false,
            reported: false,
        }
    }

    /// The error a request fails with, without reaching mod.io, when its
    /// session token was already rejected earlier.
    fn token_already_rejected() -> Self {
        Self {
            status: Some(401),
            error_ref: Some(TOKEN_REJECTED_ERROR_REF),
            message: "Your mod.io session has expired. Sign in again.".to_string(),
            retry_after_secs: None,
            inaccessible_after_bearer_retry: false,
            connection_failed: false,
            reported: false,
        }
    }

    /// True when mod.io is rate limiting us (HTTP 429, or the global/per-endpoint
    /// `error_ref` codes 11008/11009).
    pub fn is_rate_limited(&self) -> bool {
        self.status == Some(429) || matches!(self.error_ref, Some(11008 | 11009))
    }

    pub fn is_auth(&self) -> bool {
        matches!(self.status, Some(401 | 403))
    }

    /// True for HTTP 404, and for mod.io's "mod could not be found" error_ref,
    /// which it returns as HTTP 403.
    pub fn is_not_found(&self) -> bool {
        self.status == Some(404) || self.error_ref == Some(MOD_NOT_FOUND_ERROR_REF)
    }

    /// True when mod.io reports, via `error_ref`, that the requested mod or file
    /// no longer exists.
    fn is_known_not_found(&self) -> bool {
        self.error_ref
            .is_some_and(|error_ref| NOT_FOUND_ERROR_REFS.contains(&error_ref))
    }

    pub fn is_conflict(&self) -> bool {
        self.status == Some(409)
    }

    /// True when mod.io reports the user is not subscribed to the mod
    /// (error_ref 15005, returned as HTTP 400 by the unsubscribe endpoint).
    /// Unsubscribing is then a no-op, so callers can treat it as success.
    pub fn is_not_subscribed(&self) -> bool {
        self.error_ref == Some(15005)
    }

    /// True when the user already submitted this exact rating (error_ref 15028)
    /// or tried to retract a rating that does not exist (error_ref 15043).
    /// Both mean the desired rating state is already reached.
    pub fn is_rating_already_applied(&self) -> bool {
        matches!(self.error_ref, Some(15028 | 15043))
    }

    /// True for error codes every caller that checks them treats as a benign
    /// no-op (already in the desired state), not a real failure. Logged at
    /// debug level instead of error so they don't get reported as crashes.
    fn is_expected_no_op(&self) -> bool {
        self.error_ref
            .is_some_and(|error_ref| EXPECTED_NO_OP_ERROR_REFS.contains(&error_ref))
    }

    pub fn is_unauthorized(&self) -> bool {
        self.status == Some(401)
    }

    /// True when mod.io refused the game API key itself (see
    /// `API_KEY_REFUSED_ERROR_REFS`), as opposed to a session token.
    pub fn is_api_key_refused(&self) -> bool {
        self.is_unauthorized()
            && self
                .error_ref
                .is_some_and(|error_ref| API_KEY_REFUSED_ERROR_REFS.contains(&error_ref))
    }

    /// True when mod.io refused an email security code the user entered (see
    /// `SECURITY_CODE_REFUSED_ERROR_REFS`).
    fn is_security_code_refused(&self) -> bool {
        self.is_unauthorized()
            && self
                .error_ref
                .is_some_and(|error_ref| SECURITY_CODE_REFUSED_ERROR_REFS.contains(&error_ref))
    }

    pub fn is_forbidden(&self) -> bool {
        self.status == Some(403)
    }

    pub fn is_server_error(&self) -> bool {
        self.status
            .is_some_and(|status| (500..600).contains(&status))
    }

    /// True when the request failed because of the user's connection or a mod.io
    /// outage: no complete response, or a gateway in front of mod.io answered
    /// (502, 503, 504). The app cannot do anything about these and the user is
    /// told, so they are logged at info and kept out of Sentry. A 500 is not
    /// one of them: our own request may have caused it.
    pub(crate) fn is_outage(&self) -> bool {
        self.connection_failed || matches!(self.status, Some(502..=504))
    }

    /// True when a failed bearer retry should be treated as "this mod is gone
    /// or inaccessible", rather than a transient or session problem.
    fn should_mark_inaccessible_after_bearer_retry(&self) -> bool {
        if self.status.is_none()
            || self.is_rate_limited()
            || self.is_unauthorized()
            || self.is_server_error()
        {
            return false;
        }
        true
    }

    fn mark_inaccessible_after_bearer_retry(mut self) -> Self {
        self.inaccessible_after_bearer_retry = self.should_mark_inaccessible_after_bearer_retry();
        self
    }

    /// Logs a failed request and reports it to Sentry (see [`Self::log`]),
    /// marking it reported, so callers log it at info. An outage (see
    /// [`Self::is_outage`]) only reaches the log file.
    fn report(mut self, method: &str, path: &str) -> Self {
        if self.is_outage() {
            self.log_details(method, path);
        } else {
            self.log(method, path);
            self.reported = true;
        }
        self
    }

    /// Logs a failed request. The details (path, mod.io's message, retry
    /// window) go to the log file at info. The report (error) holds only what
    /// does not vary per request, as Sentry groups message events by their
    /// text: the method, the route template, the status and `error_ref`.
    /// Without a status the response could not be parsed: every other failure
    /// without one is an outage.
    fn log(&self, method: &str, path: &str) {
        self.log_details(method, path);
        let route = route_template(path);
        match self.status {
            Some(status) => log::error!(
                "mod.io API error: {method} {route} returned status={status}, error_ref={:?}",
                self.error_ref
            ),
            None => {
                log::error!(
                    "mod.io API error: {method} {route} returned a response that could not be parsed"
                )
            }
        }
    }

    /// A response whose body could not be read or parsed, reported unless the
    /// request is quiet: a quiet read is retried, and the retry decides what
    /// to report.
    fn unreadable_response(self, method: &str, path: &str, on_failure: OnFailure) -> Self {
        if on_failure.is_quiet() {
            log::debug!(
                "mod.io <- {method} {path} unreadable response: {}",
                self.message
            );
            self
        } else {
            self.report(method, path)
        }
    }

    /// The details of a failed request, for the log file only.
    fn log_details(&self, method: &str, path: &str) {
        log::info!(
            "mod.io API error [{method} {path}]: {} (status={:?}, error_ref={:?}, retry_after_secs={:?})",
            self.message,
            self.status,
            self.error_ref,
            self.retry_after_secs
        );
    }

    fn log_not_found(&self, context: &str) {
        log::info!(
            "mod.io API error [{context}] (not found, treated as unavailable): {} (status={:?}, error_ref={:?})",
            self.message,
            self.status,
            self.error_ref
        );
    }

    fn log_forbidden(&self, context: &str) {
        log::info!(
            "mod.io API error [{context}] (forbidden without a session token, private or hidden mod): {} (status={:?}, error_ref={:?})",
            self.message,
            self.status,
            self.error_ref
        );
    }

    fn log_token_rejected(&self, context: &str) {
        log::info!(
            "mod.io API error [{context}] (session token rejected, signing out): {} (status={:?}, error_ref={:?})",
            self.message,
            self.status,
            self.error_ref
        );
    }

    /// A refused game API key fails every public read the same way. Every
    /// refusal logs at info with its path and mod.io's message; the first per
    /// client is also reported (error) with neither: Sentry groups message
    /// events by their text, and the first refused request differs from run to
    /// run. The report keeps `error_ref`, which says why the key was refused.
    fn log_api_key_rejected(&self, context: &str, first: bool) {
        log::info!(
            "mod.io API error [{context}] (game API key refused): {} (status={:?}, error_ref={:?})",
            self.message,
            self.status,
            self.error_ref
        );
        if first {
            log::error!(
                "mod.io API error (game API key refused, later refusals logged at info): status={:?}, error_ref={:?}",
                self.status,
                self.error_ref
            );
        }
    }

    fn log_security_code_refused(&self, context: &str) {
        log::info!(
            "mod.io API error [{context}] (email security code refused): {} (status={:?}, error_ref={:?})",
            self.message,
            self.status,
            self.error_ref
        );
    }

    fn log_expected(&self, context: &str) {
        log::debug!(
            "mod.io API error [{context}] (expected, treated as no-op): {} (status={:?}, error_ref={:?})",
            self.message,
            self.status,
            self.error_ref
        );
    }

    fn log_suppressed(&self, context: &str) {
        log::debug!(
            "mod.io API error [{context}] (api key attempt, retrying with bearer): {} (status={:?}, error_ref={:?})",
            self.message,
            self.status,
            self.error_ref
        );
    }
}

impl std::fmt::Display for ApiError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.message)
    }
}

#[derive(Deserialize)]
struct ErrorEnvelope {
    error: ErrorBody,
}

#[derive(Deserialize)]
struct ErrorBody {
    #[serde(default)]
    error_ref: Option<u32>,
    #[serde(default)]
    message: String,
}

/// Standard paginated mod.io list response.
#[derive(Deserialize)]
pub struct ListResponse<T> {
    #[serde(default = "Vec::new")]
    pub data: Vec<T>,
    #[serde(default)]
    pub result_total: u32,
}

#[derive(Deserialize, Default, Clone)]
pub struct Logo {
    #[serde(default)]
    pub original: String,
    #[serde(default)]
    pub thumb_320x180: String,
}

#[derive(Deserialize, Default, Clone)]
pub struct Avatar {
    #[serde(default)]
    pub thumb_100x100: String,
}

#[derive(Deserialize, Default, Clone)]
pub struct UserObject {
    #[serde(default)]
    pub username: String,
    #[serde(default)]
    pub profile_url: String,
    #[serde(default)]
    pub avatar: Option<Avatar>,
}

impl UserObject {
    /// Avatar thumbnail URL, or `None` when the user has no avatar (mod.io may
    /// return an empty avatar object).
    pub fn avatar_thumb(&self) -> Option<String> {
        self.avatar
            .as_ref()
            .map(|avatar| avatar.thumb_100x100.clone())
            .filter(|url| !url.is_empty())
    }
}

#[derive(Deserialize, Default, Clone)]
pub struct Media {
    #[serde(default)]
    pub images: Vec<MediaImage>,
}

#[derive(Deserialize, Clone)]
pub struct MediaImage {
    #[serde(default)]
    pub original: String,
}

#[derive(Deserialize, Clone)]
pub struct TagObject {
    #[serde(default)]
    pub name: String,
}

#[derive(Deserialize, Default, Clone)]
pub struct ModStats {
    #[serde(default)]
    pub downloads_today: u32,
    #[serde(default)]
    pub downloads_total: u32,
    #[serde(default)]
    pub subscribers_total: u32,
    #[serde(default)]
    pub popularity_rank_position: u32,
    #[serde(default)]
    pub ratings_positive: u32,
    #[serde(default)]
    pub ratings_negative: u32,
    #[serde(default)]
    pub ratings_percentage_positive: u32,
    #[serde(default)]
    pub ratings_display_text: String,
}

#[derive(Deserialize, Default, Clone)]
pub struct Download {
    #[serde(default, deserialize_with = "deserialize_null_string")]
    pub binary_url: String,
}

#[derive(Deserialize, Clone)]
pub struct Modfile {
    #[serde(default)]
    pub id: FileId,
    #[serde(default, deserialize_with = "deserialize_null_string")]
    pub filename: String,
    #[serde(default)]
    pub filesize: u64,
    #[serde(default)]
    pub date_added: i64,
    #[serde(default, deserialize_with = "deserialize_null_string")]
    pub version: String,
    #[serde(default, deserialize_with = "deserialize_null_string")]
    pub changelog: String,
    #[serde(default, deserialize_with = "deserialize_null_download")]
    pub download: Download,
}

fn deserialize_null_string<'de, D>(deserializer: D) -> Result<String, D::Error>
where
    D: serde::Deserializer<'de>,
{
    let value = Option::<String>::deserialize(deserializer)?;
    Ok(value.unwrap_or_default())
}

fn deserialize_null_download<'de, D>(deserializer: D) -> Result<Download, D::Error>
where
    D: serde::Deserializer<'de>,
{
    let value = Option::<Download>::deserialize(deserializer)?;
    Ok(value.unwrap_or_default())
}

/// mod.io returns `modfile` as `null` (no published file) or occasionally as an
/// empty object `{}`. Treat both as "no file" so callers only ever see a real
/// modfile with a non-zero id.
fn deserialize_modfile<'de, D>(deserializer: D) -> Result<Option<Modfile>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    let modfile = Option::<Modfile>::deserialize(deserializer)?;
    Ok(modfile.filter(|file| file.id != FileId(0)))
}

/// mod.io admin status: 3 = archived (only returned via `/me/*` endpoints).
/// See https://docs.mod.io/restapi/status-and-visibility
pub const MOD_STATUS_ARCHIVED: u8 = 3;

pub fn is_mod_archived(mod_: &ModObject) -> bool {
    mod_.status == MOD_STATUS_ARCHIVED
}

#[derive(Deserialize, Clone)]
pub struct ModObject {
    #[serde(default)]
    pub id: ModId,
    #[serde(default)]
    pub game_id: u64,
    /// Admin status: 0 = not accepted, 1 = accepted, 3 = archived.
    #[serde(default)]
    pub status: u8,
    #[serde(default)]
    pub visible: u8,
    #[serde(default)]
    pub name: String,
    #[serde(default)]
    pub summary: String,
    #[serde(default)]
    pub description: Option<String>,
    #[serde(default)]
    pub profile_url: String,
    #[serde(default)]
    pub homepage_url: Option<String>,
    #[serde(default)]
    pub dependencies: bool,
    #[serde(default)]
    pub date_added: i64,
    #[serde(default)]
    pub date_updated: i64,
    #[serde(default)]
    pub date_live: i64,
    #[serde(default)]
    pub logo: Logo,
    #[serde(default)]
    pub submitted_by: UserObject,
    #[serde(default)]
    pub media: Media,
    #[serde(default)]
    pub tags: Vec<TagObject>,
    #[serde(default)]
    pub stats: ModStats,
    #[serde(default, deserialize_with = "deserialize_modfile")]
    pub modfile: Option<Modfile>,
}

#[derive(Deserialize)]
pub struct DependencyObject {
    #[serde(default)]
    pub mod_id: ModId,
}

#[derive(Deserialize)]
pub struct GameTagOptionObject {
    #[serde(default)]
    pub name: String,
    #[serde(default)]
    pub tags: Vec<String>,
}

#[derive(Deserialize)]
pub struct AccessToken {
    #[serde(default)]
    pub access_token: String,
}

#[derive(Deserialize)]
pub struct Message {
    #[serde(default)]
    pub message: String,
}

#[derive(Deserialize, Clone)]
pub struct RatingObject {
    #[serde(default)]
    pub mod_id: ModId,
    #[serde(default)]
    pub rating: i8,
}

/// Builder for the `GET /games/{id}/mods` query string.
#[derive(Default, Clone)]
pub struct ModQuery {
    pub search: Option<String>,
    /// AND-combined tag filters (`tags=<value>` repeated).
    pub tags: Vec<String>,
    /// OR-combined tag filter (`tags-in=a,b`).
    pub tags_in: Vec<String>,
    /// Exclude mods that have any of these tags (`tags-not-in=a,b`).
    pub tags_not_in: Vec<String>,
    pub sort_field: Option<&'static str>,
    pub sort_desc: bool,
    pub limit: u32,
    pub offset: u32,
}

impl ModQuery {
    pub fn to_params(&self) -> Vec<(String, String)> {
        let mut params = Vec::new();
        if let Some(search) = &self.search {
            params.push(("_q".to_string(), search.clone()));
        }
        for tag in &self.tags {
            params.push(("tags".to_string(), tag.clone()));
        }
        if !self.tags_in.is_empty() {
            params.push(("tags-in".to_string(), self.tags_in.join(",")));
        }
        if !self.tags_not_in.is_empty() {
            params.push(("tags-not-in".to_string(), self.tags_not_in.join(",")));
        }
        if let Some(field) = self.sort_field {
            let value = if self.sort_desc {
                format!("-{field}")
            } else {
                field.to_string()
            };
            params.push(("_sort".to_string(), value));
        }
        params.push(("_limit".to_string(), self.limit.to_string()));
        params.push(("_offset".to_string(), self.offset.to_string()));
        params
    }
}

/// Called with the rejected token when mod.io answers a bearer request with
/// 401 (e.g. error_ref 11005: revoked, expired or malformed token).
pub type TokenRejectedHook = Arc<dyn Fn(&str) + Send + Sync>;

/// Called once per client when mod.io refuses the game API key on an api_key
/// request (see `API_KEY_REFUSED_ERROR_REFS`).
pub type ApiKeyRefusedHook = Arc<dyn Fn() + Send + Sync>;

/// How an `ApiClient` reports credential failures back to the app. Every hook
/// is optional; a new hook is a field here plus its call site in the client.
#[derive(Clone, Default)]
pub struct ApiClientHooks {
    pub on_token_rejected: Option<TokenRejectedHook>,
    pub on_api_key_refused: Option<ApiKeyRefusedHook>,
}

pub struct ApiClient {
    http: reqwest::Client,
    base_url: String,
    api_key: String,
    hooks: ApiClientHooks,
    /// Tokens mod.io already answered with 401. Later requests carrying one of
    /// them fail locally instead of firing another doomed request.
    rejected_tokens: std::sync::Mutex<HashSet<String>>,
    /// Set once a refused game API key (see `API_KEY_REFUSED_ERROR_REFS`) was
    /// reported and `hooks.on_api_key_refused` called. A refused key fails
    /// every public read the same way, so both happen only once.
    api_key_rejection_reported: AtomicBool,
    /// Earliest instant the next request may start. Guards both the steady-state
    /// pacing and the self-healing backoff after a `Retry-After` response.
    next_request_at: tokio::sync::Mutex<Instant>,
}

impl ApiClient {
    /// Builds a client, computing the API host the same way the previous `modio`
    /// crate did: test env, explicit host override, or the per-game host.
    pub fn new(
        api_key: String,
        game_id: Option<u64>,
        api_host: Option<&str>,
        use_test_env: bool,
    ) -> Result<Self, String> {
        let host = if use_test_env {
            TEST_HOST.to_string()
        } else if let Some(host) = api_host.filter(|host| !host.is_empty()) {
            host.to_string()
        } else if let Some(game_id) = game_id {
            format!("g-{game_id}.modapi.io")
        } else {
            DEFAULT_HOST.to_string()
        };

        let http = reqwest::Client::builder()
            .user_agent(USER_AGENT)
            .build()
            .map_err(|e| format!("Did not build HTTP client: {e}"))?;

        Ok(Self {
            http,
            base_url: format!("https://{host}/v1"),
            api_key,
            hooks: ApiClientHooks::default(),
            rejected_tokens: std::sync::Mutex::new(HashSet::new()),
            api_key_rejection_reported: AtomicBool::new(false),
            next_request_at: tokio::sync::Mutex::new(Instant::now()),
        })
    }

    /// Points the client at another server (tests run against a local fake).
    #[cfg(test)]
    pub(crate) fn with_base_url(mut self, base_url: String) -> Self {
        self.base_url = base_url;
        self
    }

    pub fn with_hooks(mut self, hooks: ApiClientHooks) -> Self {
        self.hooks = hooks;
        self
    }

    fn is_token_rejected(&self, token: &str) -> bool {
        self.rejected_tokens
            .lock()
            .is_ok_and(|rejected| rejected.contains(token))
    }

    fn remember_rejected_token(&self, token: &str) {
        if let Ok(mut rejected) = self.rejected_tokens.lock() {
            rejected.insert(token.to_string());
        }
    }

    /// Waits until this request is allowed to start, then reserves the next slot
    /// `MIN_REQUEST_INTERVAL` later. Concurrent callers chain correctly because
    /// the reservation happens under the lock before sleeping.
    async fn pace(&self) {
        let now = Instant::now();
        let wait = {
            let mut next = self.next_request_at.lock().await;
            let start = (*next).max(now);
            *next = start + MIN_REQUEST_INTERVAL;
            start.saturating_duration_since(now)
        };
        if !wait.is_zero() {
            tokio::time::sleep(wait).await;
        }
    }

    /// After a rate-limited response, hold off every subsequent request until the
    /// `Retry-After` window passes so we stop hammering mod.io during a block.
    async fn respect_retry_after(&self, retry_after_secs: u64) {
        let candidate = Instant::now() + Duration::from_secs(retry_after_secs);
        let mut next = self.next_request_at.lock().await;
        if candidate > *next {
            *next = candidate;
        }
    }

    async fn send_raw(
        &self,
        method: reqwest::Method,
        path: &str,
        token: Option<&str>,
        query: &[(String, String)],
        form: Option<&[(&str, &str)]>,
        on_failure: OnFailure,
    ) -> Result<Vec<u8>, ApiError> {
        self.pace().await;

        // Checked after pacing so requests queued behind the one that got the
        // 401 are dropped too, instead of each collecting its own 401.
        if token.is_some_and(|token| self.is_token_rejected(token)) {
            log::debug!("mod.io -> {method} {path} skipped: session token already rejected");
            return Err(ApiError::token_already_rejected());
        }

        let method_label = method.as_str().to_string();
        let url = format!("{}{}", self.base_url, path);
        let mut request = self
            .http
            .request(method, &url)
            .header(reqwest::header::ACCEPT, "application/json")
            .header("X-Modio-Platform", PLATFORM_HEADER);

        let mut params: Vec<(String, String)> = query.to_vec();
        let authenticated = token.is_some();
        if let Some(token) = token {
            request = request.bearer_auth(token);
        } else {
            params.push(("api_key".to_string(), self.api_key.clone()));
        }
        request = request.query(&params);

        // mod.io requires `Content-Type: application/x-www-form-urlencoded` on
        // every write, even bodyless ones like subscribe/unsubscribe. `reqwest`
        // only sets it when a form body is present, so add it manually otherwise.
        if let Some(form) = form {
            request = request.form(form);
        } else if matches!(method_label.as_str(), "POST" | "PUT" | "DELETE") {
            request = request.header(
                reqwest::header::CONTENT_TYPE,
                "application/x-www-form-urlencoded",
            );
        }

        log_request(&method_label, &url, &params, authenticated, form);

        let started = Instant::now();
        let response = request.send().await.map_err(|e| {
            // reqwest's text includes the URL, with the api_key query.
            let e = e.without_url();
            let error = ApiError::connection_failed(format!("mod.io request failed: {e}"));
            if on_failure.is_quiet() {
                log::debug!(
                    "mod.io <- {method_label} {path} transport error: {}",
                    error_chain(&e)
                );
                error
            } else {
                log::info!(
                    "mod.io <- {method_label} {path} transport error: {}",
                    error_chain(&e)
                );
                error.report(&method_label, path)
            }
        })?;

        let status = response.status();
        log_response(
            &method_label,
            path,
            status,
            response.headers(),
            started.elapsed(),
            on_failure,
            // send_raw logs these 401s itself, by the error_ref in the body: a
            // rejected token goes to the hook, a refused API key is reported
            // once, a wrong email code is logged at info, anything else at
            // error.
            !authenticated || self.hooks.on_token_rejected.is_some(),
        );

        let retry_after = response
            .headers()
            .get(reqwest::header::RETRY_AFTER)
            .and_then(|value| value.to_str().ok())
            .and_then(parse_retry_after_secs);

        let bytes = response
            .bytes()
            .await
            .map_err(|e| {
                ApiError::connection_failed(format!("Did not read mod.io response: {e}"))
                    .unreadable_response(&method_label, path, on_failure)
            })?
            .to_vec();

        if status.is_success() {
            return Ok(bytes);
        }

        let (error_ref, message) = match serde_json::from_slice::<ErrorEnvelope>(&bytes) {
            Ok(envelope) => (envelope.error.error_ref, envelope.error.message),
            Err(_) => (None, format!("mod.io returned HTTP {}", status.as_u16())),
        };
        let message = if message.is_empty() {
            format!("mod.io returned HTTP {}", status.as_u16())
        } else {
            message
        };

        let mut error = ApiError {
            status: Some(status.as_u16()),
            error_ref,
            message,
            retry_after_secs: retry_after,
            inaccessible_after_bearer_retry: false,
            connection_failed: false,
            reported: false,
        };
        // If mod.io rate limited us, pause all subsequent requests for the
        // advised window instead of immediately retrying into the same block.
        if error.is_rate_limited() {
            self.respect_retry_after(error.retry_after_secs.unwrap_or(DEFAULT_RETRY_AFTER_SECS))
                .await;
        }
        // An expired or revoked token is routine: the hook signs the user out
        // and the UI prompts them to log in again, so keep it out of Sentry.
        let mut token_rejected = false;
        if let Some(token) = token.filter(|_| error.is_unauthorized()) {
            self.remember_rejected_token(token);
            if let Some(hook) = self.hooks.on_token_rejected.as_ref() {
                hook(token);
                token_rejected = true;
            }
        }
        if token_rejected {
            error.log_token_rejected(path);
        } else if token.is_none() && error.is_api_key_refused() {
            let first = !self
                .api_key_rejection_reported
                .swap(true, Ordering::Relaxed);
            error.log_api_key_rejected(path, first);
            error.reported = first;
            if let Some(hook) = self.hooks.on_api_key_refused.as_ref().filter(|_| first) {
                hook();
            }
        } else if token.is_none() && error.is_security_code_refused() {
            error.log_security_code_refused(path);
        } else if on_failure.is_quiet() && !error.is_rate_limited() {
            error.log_suppressed(path);
        } else if error.is_expected_no_op() {
            error.log_expected(path);
        } else if error.is_known_not_found() {
            error.log_not_found(path);
        } else if error
            .status
            .is_some_and(|status| on_failure.expects(status))
        {
            error.log_forbidden(path);
        } else {
            error = error.report(&method_label, path);
        }
        Err(error)
    }

    async fn send<T: DeserializeOwned>(
        &self,
        method: reqwest::Method,
        path: &str,
        token: Option<&str>,
        query: &[(String, String)],
        form: Option<&[(&str, &str)]>,
    ) -> Result<T, ApiError> {
        self.send_with_options(method, path, token, query, form, OnFailure::Report)
            .await
    }

    async fn send_with_options<T: DeserializeOwned>(
        &self,
        method: reqwest::Method,
        path: &str,
        token: Option<&str>,
        query: &[(String, String)],
        form: Option<&[(&str, &str)]>,
        on_failure: OnFailure,
    ) -> Result<T, ApiError> {
        let method_label = method.as_str().to_string();
        let bytes = self
            .send_raw(method, path, token, query, form, on_failure)
            .await?;
        serde_json::from_slice(&bytes).map_err(|e| {
            ApiError::unparsable(format!("Did not parse mod.io response: {e}")).unreadable_response(
                &method_label,
                path,
                on_failure,
            )
        })
    }

    async fn send_empty(
        &self,
        method: reqwest::Method,
        path: &str,
        token: Option<&str>,
    ) -> Result<(), ApiError> {
        self.send_raw(method, path, token, &[], None, OnFailure::Report)
            .await
            .map(|_| ())
    }

    /// How the api_key read of a single mod logs a failure. With a session token
    /// it stays quiet: the bearer retry decides what to report. Without one, a
    /// private or hidden mod answers 403, which callers turn into "sign in to
    /// access private mods".
    fn api_key_read_on_failure(may_retry_with_bearer: bool) -> OnFailure {
        if may_retry_with_bearer {
            OnFailure::Quiet
        } else {
            OnFailure::ExpectForbidden
        }
    }

    /// When an api-key read fails, retry with OAuth unless mod.io is rate
    /// limiting us (a bearer retry would just consume more quota).
    fn should_retry_with_bearer(error: &ApiError) -> bool {
        !error.is_rate_limited()
    }

    async fn retry_with_bearer_after_api_key_failure<T, F, Fut>(
        &self,
        context: &str,
        api_key_error: ApiError,
        retry: F,
    ) -> Result<T, ApiError>
    where
        F: FnOnce() -> Fut,
        Fut: std::future::Future<Output = Result<T, ApiError>>,
    {
        log::debug!("{context} failed with api key, retrying with bearer token");
        match retry().await {
            Ok(value) => Ok(value),
            Err(bearer_error) => {
                let bearer_error = bearer_error.mark_inaccessible_after_bearer_retry();
                if bearer_error.inaccessible_after_bearer_retry {
                    // Every caller treats this as "mod unavailable" and moves on
                    // (see ModFetchOutcome::Unavailable), not a real failure, so
                    // keep it out of Sentry — still visible in the log file.
                    log::debug!(
                        "{context} not accessible with api key ({}) or bearer token ({}); treating as unavailable",
                        api_key_error.message, bearer_error.message
                    );
                } else if bearer_error.is_unauthorized() {
                    // The session token was rejected: send_raw already handed it
                    // to the token-rejected hook (sign out + re-login prompt).
                    log::info!(
                        "{context} not accessible with api key ({}); session token rejected ({})",
                        api_key_error.message,
                        bearer_error.message
                    );
                } else {
                    // 429/5xx/transport on the bearer retry is a failure the
                    // caller will propagate, so surface it once. send_raw
                    // already reported a 429, even when quiet.
                    api_key_error.log_details("GET", context);
                    if !bearer_error.is_rate_limited() {
                        return Err(bearer_error.report("GET", context));
                    }
                }
                Err(bearer_error)
            }
        }
    }

    pub async fn get_mods(
        &self,
        game_id: u64,
        query: &ModQuery,
    ) -> Result<ListResponse<ModObject>, ApiError> {
        let path = format!("/games/{game_id}/mods");
        self.send(reqwest::Method::GET, &path, None, &query.to_params(), None)
            .await
    }

    /// Fetches multiple mods in a single request via the `id-in` filter, instead
    /// of one `GET /mods/{id}` per mod. Callers should chunk `mod_ids` to stay
    /// well under mod.io's URL length limits (e.g. 100 ids per call).
    pub async fn get_mods_by_id(
        &self,
        game_id: u64,
        mod_ids: &[ModId],
    ) -> Result<ListResponse<ModObject>, ApiError> {
        let path = format!("/games/{game_id}/mods");
        let ids = mod_ids
            .iter()
            .map(ModId::to_string)
            .collect::<Vec<_>>()
            .join(",");
        let params = vec![
            ("id-in".to_string(), ids),
            ("_limit".to_string(), mod_ids.len().to_string()),
        ];
        self.send(reqwest::Method::GET, &path, None, &params, None)
            .await
    }

    pub async fn get_mod(
        &self,
        game_id: u64,
        mod_id: ModId,
        token: Option<&str>,
    ) -> Result<ModObject, ApiError> {
        let path = format!("/games/{game_id}/mods/{mod_id}");
        let may_retry_with_bearer = token.is_some();
        match self
            .send_with_options::<ModObject>(
                reqwest::Method::GET,
                &path,
                None,
                &[],
                None,
                Self::api_key_read_on_failure(may_retry_with_bearer),
            )
            .await
        {
            Ok(mod_) => Ok(mod_),
            Err(api_key_error)
                if may_retry_with_bearer && Self::should_retry_with_bearer(&api_key_error) =>
            {
                self.retry_with_bearer_after_api_key_failure(&path, api_key_error, || {
                    // Quiet here too: retry_with_bearer_after_api_key_failure
                    // itself logs a single, appropriately-leveled summary once
                    // it knows whether this becomes a real failure or just an
                    // inaccessible mod.
                    self.send_with_options(
                        reqwest::Method::GET,
                        &path,
                        token,
                        &[],
                        None,
                        OnFailure::Quiet,
                    )
                })
                .await
            }
            Err(error) => Err(error),
        }
    }

    pub async fn get_mod_files(
        &self,
        game_id: u64,
        mod_id: ModId,
        token: Option<&str>,
    ) -> Result<ListResponse<Modfile>, ApiError> {
        let path = format!("/games/{game_id}/mods/{mod_id}/files");
        let params = vec![
            ("_sort".to_string(), "-date_added".to_string()),
            ("_limit".to_string(), "100".to_string()),
        ];
        self.send(reqwest::Method::GET, &path, token, &params, None)
            .await
    }

    pub async fn get_mod_file(
        &self,
        game_id: u64,
        mod_id: ModId,
        file_id: FileId,
        token: Option<&str>,
    ) -> Result<Modfile, ApiError> {
        let path = format!("/games/{game_id}/mods/{mod_id}/files/{file_id}");
        self.send(reqwest::Method::GET, &path, token, &[], None)
            .await
    }

    pub async fn get_mod_dependencies(
        &self,
        game_id: u64,
        mod_id: ModId,
        token: Option<&str>,
    ) -> Result<ListResponse<DependencyObject>, ApiError> {
        let path = format!("/games/{game_id}/mods/{mod_id}/dependencies");
        let may_retry_with_bearer = token.is_some();
        match self
            .send_with_options::<ListResponse<DependencyObject>>(
                reqwest::Method::GET,
                &path,
                None,
                &[],
                None,
                Self::api_key_read_on_failure(may_retry_with_bearer),
            )
            .await
        {
            Ok(list) => Ok(list),
            Err(api_key_error)
                if may_retry_with_bearer && Self::should_retry_with_bearer(&api_key_error) =>
            {
                self.retry_with_bearer_after_api_key_failure(&path, api_key_error, || {
                    // Quiet here too: retry_with_bearer_after_api_key_failure
                    // itself logs a single, appropriately-leveled summary once
                    // it knows whether this becomes a real failure or just an
                    // inaccessible mod.
                    self.send_with_options(
                        reqwest::Method::GET,
                        &path,
                        token,
                        &[],
                        None,
                        OnFailure::Quiet,
                    )
                })
                .await
            }
            Err(error) => Err(error),
        }
    }

    pub async fn get_game_tags(
        &self,
        game_id: u64,
    ) -> Result<ListResponse<GameTagOptionObject>, ApiError> {
        let path = format!("/games/{game_id}/tags");
        self.send(reqwest::Method::GET, &path, None, &[], None)
            .await
    }

    pub async fn get_user_subscriptions(
        &self,
        token: &str,
        game_id: u64,
        query: &ModQuery,
    ) -> Result<ListResponse<ModObject>, ApiError> {
        let mut params = query.to_params();
        params.push(("game_id".to_string(), game_id.to_string()));
        self.send(
            reqwest::Method::GET,
            "/me/subscribed",
            Some(token),
            &params,
            None,
        )
        .await
    }

    pub async fn get_user_mods(
        &self,
        token: &str,
        game_id: u64,
        query: &ModQuery,
    ) -> Result<ListResponse<ModObject>, ApiError> {
        let mut params = query.to_params();
        params.push(("game_id".to_string(), game_id.to_string()));
        self.send(reqwest::Method::GET, "/me/mods", Some(token), &params, None)
            .await
    }

    pub async fn get_authenticated_user(&self, token: &str) -> Result<UserObject, ApiError> {
        self.send(reqwest::Method::GET, "/me", Some(token), &[], None)
            .await
    }

    pub async fn subscribe(
        &self,
        token: &str,
        game_id: u64,
        mod_id: ModId,
    ) -> Result<(), ApiError> {
        let path = format!("/games/{game_id}/mods/{mod_id}/subscribe");
        self.send_empty(reqwest::Method::POST, &path, Some(token))
            .await
    }

    pub async fn unsubscribe(
        &self,
        token: &str,
        game_id: u64,
        mod_id: ModId,
    ) -> Result<(), ApiError> {
        let path = format!("/games/{game_id}/mods/{mod_id}/subscribe");
        self.send_empty(reqwest::Method::DELETE, &path, Some(token))
            .await
    }

    /// Submit or clear a rating for a mod (`1` positive, `-1` negative, `0` retract).
    /// Treats "already applied" / "nothing to retract" as success.
    pub async fn add_mod_rating(
        &self,
        token: &str,
        game_id: u64,
        mod_id: ModId,
        rating: i8,
    ) -> Result<Message, ApiError> {
        let path = format!("/games/{game_id}/mods/{mod_id}/ratings");
        let rating_value = rating.to_string();
        let form = [("rating", rating_value.as_str())];
        match self
            .send::<Message>(reqwest::Method::POST, &path, Some(token), &[], Some(&form))
            .await
        {
            Ok(message) => Ok(message),
            Err(error) if error.is_rating_already_applied() => Ok(Message {
                message: error.message,
            }),
            Err(error) => Err(error),
        }
    }

    /// Returns the authenticated user's rating for a mod, if any.
    pub async fn get_my_rating(
        &self,
        token: &str,
        game_id: u64,
        mod_id: ModId,
    ) -> Result<Option<i8>, ApiError> {
        let params = [
            ("game_id".to_string(), game_id.to_string()),
            ("mod_id".to_string(), mod_id.to_string()),
            ("_limit".to_string(), "1".to_string()),
        ];
        let list = self
            .send::<ListResponse<RatingObject>>(
                reqwest::Method::GET,
                "/me/ratings",
                Some(token),
                &params,
                None,
            )
            .await?;
        Ok(list.data.first().map(|entry| entry.rating))
    }

    pub async fn request_email_code(&self, email: &str) -> Result<Message, ApiError> {
        let form = [("email", email)];
        self.send(
            reqwest::Method::POST,
            "/oauth/emailrequest",
            None,
            &[],
            Some(&form),
        )
        .await
    }

    pub async fn exchange_email_code(&self, security_code: &str) -> Result<AccessToken, ApiError> {
        let form = [("security_code", security_code)];
        self.send(
            reqwest::Method::POST,
            "/oauth/emailexchange",
            None,
            &[],
            Some(&form),
        )
        .await
    }
}

/// Parses the `Retry-After` header. mod.io returns whole seconds.
fn parse_retry_after_secs(value: &str) -> Option<u64> {
    value.trim().parse().ok()
}

/// Logs an outgoing mod.io request, redacting secrets (`api_key`, bearer token)
/// while still showing method, full query and the headers we attach.
fn log_request(
    method: &str,
    url: &str,
    params: &[(String, String)],
    authenticated: bool,
    form: Option<&[(&str, &str)]>,
) {
    let query: Vec<String> = params
        .iter()
        .map(|(key, value)| {
            if key == "api_key" {
                format!("{key}=***")
            } else {
                format!("{key}={value}")
            }
        })
        .collect();
    let query_string = if query.is_empty() {
        String::new()
    } else {
        format!("?{}", query.join("&"))
    };

    let mut headers = vec![
        "Accept: application/json".to_string(),
        format!("X-Modio-Platform: {PLATFORM_HEADER}"),
        format!("User-Agent: {USER_AGENT}"),
    ];
    if authenticated {
        headers.push("Authorization: Bearer ***".to_string());
    }
    if form.is_some() || matches!(method, "POST" | "PUT" | "DELETE") {
        headers.push("Content-Type: application/x-www-form-urlencoded".to_string());
    }
    let body = form.map(|fields| {
        let pairs: Vec<String> = fields
            .iter()
            .map(|(key, value)| format!("{key}={value}"))
            .collect();
        format!(" body=[{}]", pairs.join(", "))
    });

    log::info!(
        "mod.io -> {method} {url}{query_string} (auth={}) headers=[{}]{}",
        if authenticated { "bearer" } else { "api_key" },
        headers.join(", "),
        body.unwrap_or_default()
    );
}

/// How `ApiClient::send_raw` logs a failed request.
#[derive(Clone, Copy, PartialEq, Eq)]
enum OnFailure {
    /// warn/error, which `SentryLogWriter` forwards to Sentry.
    Report,
    /// debug, except a 429: the caller retries and logs the outcome itself.
    Quiet,
    /// Like `Report`, but a 403 is logged at info.
    ExpectForbidden,
}

impl OnFailure {
    fn is_quiet(self) -> bool {
        self == Self::Quiet
    }

    /// True when a response with `status` is an expected outcome, logged at info.
    fn expects(self, status: u16) -> bool {
        self == Self::ExpectForbidden && status == 403
    }
}

/// `error` followed by each of its causes, separated by colons.
fn error_chain(error: &dyn std::error::Error) -> String {
    let mut chain = error.to_string();
    let mut source = error.source();
    while let Some(cause) = source {
        chain.push_str(&format!(": {cause}"));
        source = cause.source();
    }
    chain
}

/// `path` with each numeric id replaced by a placeholder named after the
/// collection before it: `/games/3213/mods/44/files/9` becomes
/// `/games/{game}/mods/{mod}/files/{file}`.
fn route_template(path: &str) -> String {
    let mut previous = "";
    path.split('/')
        .map(|segment| {
            let templated =
                if !segment.is_empty() && segment.bytes().all(|byte| byte.is_ascii_digit()) {
                    match previous.strip_suffix('s') {
                        Some(singular) if !singular.is_empty() => format!("{{{singular}}}"),
                        _ => "{id}".to_string(),
                    }
                } else {
                    segment.to_string()
                };
            previous = segment;
            templated
        })
        .collect::<Vec<_>>()
        .join("/")
}

/// Logs the response status, elapsed time and all response headers.
fn log_response(
    method: &str,
    path: &str,
    status: reqwest::StatusCode,
    headers: &reqwest::header::HeaderMap,
    elapsed: std::time::Duration,
    on_failure: OnFailure,
    handles_unauthorized: bool,
) {
    let header_dump: Vec<String> = headers
        .iter()
        .map(|(name, value)| format!("{name}: {}", value.to_str().unwrap_or("<binary>")))
        .collect();
    let elapsed_ms = elapsed.as_millis();
    let line = format!(
        "mod.io <- {} {method} {path} ({elapsed_ms}ms) headers=[{}]",
        status.as_u16(),
        header_dump.join(", ")
    );
    let error_ref = headers
        .get("x-modio-error-ref")
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.parse::<u32>().ok());
    let expected_no_op =
        error_ref.is_some_and(|error_ref| EXPECTED_NO_OP_ERROR_REFS.contains(&error_ref));

    let known_not_found =
        error_ref.is_some_and(|error_ref| NOT_FOUND_ERROR_REFS.contains(&error_ref));

    let handled_unauthorized = handles_unauthorized && status.as_u16() == 401;
    let expected = on_failure.expects(status.as_u16());
    let expected_outcome =
        status.is_success() || known_not_found || handled_unauthorized || expected;

    // Never above info: the header dump differs on every response (`date`,
    // `cf-ray`, cookies) and is only for the log file. `send_raw` reports a
    // failure once, in text that does not depend on the request.
    if !expected_outcome && (expected_no_op || (on_failure.is_quiet() && status.as_u16() != 429)) {
        log::debug!("{line}");
    } else {
        log::info!("{line}");
    }
}

#[cfg(test)]
#[path = "modio_api_auth_tests.rs"]
pub(crate) mod auth_tests;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mod_query_serializes_all_params() {
        let query = ModQuery {
            search: Some("rogue".to_string()),
            tags: vec!["Plugin".to_string()],
            tags_in: vec!["A".to_string(), "B".to_string()],
            tags_not_in: vec!["C".to_string(), "D".to_string()],
            sort_field: Some("downloads_total"),
            sort_desc: true,
            limit: 20,
            offset: 40,
        };
        assert_eq!(
            query.to_params(),
            vec![
                ("_q".to_string(), "rogue".to_string()),
                ("tags".to_string(), "Plugin".to_string()),
                ("tags-in".to_string(), "A,B".to_string()),
                ("tags-not-in".to_string(), "C,D".to_string()),
                ("_sort".to_string(), "-downloads_total".to_string()),
                ("_limit".to_string(), "20".to_string()),
                ("_offset".to_string(), "40".to_string()),
            ]
        );
    }

    #[test]
    fn mod_query_ascending_sort_has_no_prefix() {
        let query = ModQuery {
            sort_field: Some("name"),
            sort_desc: false,
            limit: 10,
            offset: 0,
            ..Default::default()
        };
        let params = query.to_params();
        assert!(params.contains(&("_sort".to_string(), "name".to_string())));
    }

    #[test]
    fn mod_and_file_not_found_error_refs_are_known_not_found() {
        let error = |status, error_ref| ApiError {
            status: Some(status),
            error_ref: Some(error_ref),
            message: String::new(),
            retry_after_secs: None,
            inaccessible_after_bearer_retry: false,
            connection_failed: false,
            reported: false,
        };
        assert!(error(404, MODFILE_NOT_FOUND_ERROR_REF).is_known_not_found());
        assert!(error(403, MOD_NOT_FOUND_ERROR_REF).is_known_not_found());
        assert!(!error(404, 14001).is_known_not_found());
    }

    #[test]
    fn status_defaults_to_zero_when_missing() {
        let mod_: ModObject = serde_json::from_str(r#"{"id":1}"#).unwrap();
        assert_eq!(mod_.status, 0);
        assert!(!is_mod_archived(&mod_));
    }

    #[test]
    fn status_three_is_archived() {
        let mod_: ModObject = serde_json::from_str(r#"{"id":1,"status":3}"#).unwrap();
        assert_eq!(mod_.status, MOD_STATUS_ARCHIVED);
        assert!(is_mod_archived(&mod_));
    }

    #[test]
    fn status_accepted_is_not_archived() {
        let mod_: ModObject = serde_json::from_str(r#"{"id":1,"status":1}"#).unwrap();
        assert!(!is_mod_archived(&mod_));
    }

    #[test]
    fn modfile_null_deserializes_to_none() {
        let mod_: ModObject = serde_json::from_str(r#"{"id":1,"modfile":null}"#).unwrap();
        assert!(mod_.modfile.is_none());
    }

    #[test]
    fn empty_modfile_object_deserializes_to_none() {
        let mod_: ModObject = serde_json::from_str(r#"{"id":1,"modfile":{}}"#).unwrap();
        assert!(mod_.modfile.is_none());
    }

    #[test]
    fn populated_modfile_deserializes_to_some() {
        let mod_: ModObject = serde_json::from_str(
            r#"{"id":1,"modfile":{"id":42,"filename":"a.zip","filesize":10,"download":{"binary_url":"https://example.com/a.zip"}}}"#,
        )
        .unwrap();
        let file = mod_.modfile.expect("modfile should be present");
        assert_eq!(file.id, FileId(42));
        assert_eq!(file.filesize, 10);
        assert_eq!(file.download.binary_url, "https://example.com/a.zip");
    }

    #[test]
    fn modfile_null_string_fields_deserialize_to_empty() {
        let file: Modfile = serde_json::from_str(
            r#"{"id":7,"filename":"a.zip","version":null,"changelog":null,"download":{"binary_url":null}}"#,
        )
        .unwrap();
        assert_eq!(file.version, "");
        assert_eq!(file.changelog, "");
        assert_eq!(file.download.binary_url, "");
    }

    #[test]
    fn modfile_list_response_tolerates_null_fields() {
        let list: ListResponse<Modfile> = serde_json::from_str(
            r#"{"data":[{"id":1,"filename":"one.zip","version":null,"changelog":null,"download":null},{"id":2,"filename":"two.zip","version":"2.0","changelog":"fixes","download":{"binary_url":"https://example.com/two.zip"}}]}"#,
        )
        .unwrap();
        assert_eq!(list.data.len(), 2);
        assert_eq!(list.data[0].version, "");
        assert_eq!(list.data[1].version, "2.0");
    }

    #[test]
    fn parses_retry_after_seconds() {
        assert_eq!(parse_retry_after_secs("60"), Some(60));
        assert_eq!(parse_retry_after_secs(" 52 "), Some(52));
        assert_eq!(parse_retry_after_secs("soon"), None);
    }

    #[test]
    fn rate_limit_classification() {
        let err = ApiError {
            status: Some(429),
            error_ref: Some(11009),
            message: "slow down".to_string(),
            retry_after_secs: Some(60),
            inaccessible_after_bearer_retry: false,
            connection_failed: false,
            reported: false,
        };
        assert!(err.is_rate_limited());
        assert!(!err.is_auth());
    }

    #[test]
    fn not_subscribed_classification() {
        let err = ApiError {
            status: Some(400),
            error_ref: Some(15005),
            message: "not subscribed".to_string(),
            retry_after_secs: None,
            inaccessible_after_bearer_retry: false,
            connection_failed: false,
            reported: false,
        };
        assert!(err.is_not_subscribed());
        assert!(!err.is_not_found());
        assert!(!err.is_rate_limited());
    }

    #[test]
    fn mod_not_found_403_is_not_found() {
        let err = ApiError {
            status: Some(403),
            error_ref: Some(15024),
            message: "The mod ID you have included in your request could not be found.".to_string(),
            retry_after_secs: None,
            inaccessible_after_bearer_retry: false,
            connection_failed: false,
            reported: false,
        };
        assert!(err.is_not_found());

        let mut forbidden = err.clone();
        forbidden.error_ref = None;
        assert!(!forbidden.is_not_found());
    }

    fn test_error(status: Option<u16>) -> ApiError {
        ApiError {
            status,
            error_ref: None,
            message: "test".to_string(),
            retry_after_secs: None,
            inaccessible_after_bearer_retry: false,
            connection_failed: false,
            reported: false,
        }
    }

    #[test]
    fn bearer_retry_marks_client_errors_inaccessible() {
        let err = test_error(Some(403)).mark_inaccessible_after_bearer_retry();
        assert!(err.inaccessible_after_bearer_retry);

        let err = test_error(Some(404)).mark_inaccessible_after_bearer_retry();
        assert!(err.inaccessible_after_bearer_retry);

        let err = test_error(Some(400)).mark_inaccessible_after_bearer_retry();
        assert!(err.inaccessible_after_bearer_retry);
    }

    #[test]
    fn bearer_retry_does_not_mark_transient_or_session_errors() {
        assert!(
            !test_error(Some(500))
                .mark_inaccessible_after_bearer_retry()
                .inaccessible_after_bearer_retry
        );
        assert!(
            !test_error(Some(503))
                .mark_inaccessible_after_bearer_retry()
                .inaccessible_after_bearer_retry
        );
        assert!(
            !test_error(Some(429))
                .mark_inaccessible_after_bearer_retry()
                .inaccessible_after_bearer_retry
        );
        assert!(
            !test_error(Some(401))
                .mark_inaccessible_after_bearer_retry()
                .inaccessible_after_bearer_retry
        );
        assert!(
            !test_error(None)
                .mark_inaccessible_after_bearer_retry()
                .inaccessible_after_bearer_retry
        );

        let rate_limited = ApiError {
            status: Some(400),
            error_ref: Some(11008),
            message: "too many requests".to_string(),
            retry_after_secs: None,
            inaccessible_after_bearer_retry: false,
            connection_failed: false,
            reported: false,
        };
        assert!(
            !rate_limited
                .mark_inaccessible_after_bearer_retry()
                .inaccessible_after_bearer_retry
        );
    }
}
