//! What callers log when mod.io answers with an expected failure: rejected
//! credentials mid-operation (issue #59), private mods while signed out (#68),
//! mod files the author deleted (#75) and rate limits (#138). `ApiClient`
//! already handles and reports these; the callers must not turn them into one
//! Sentry report per mod, or add a second report beside `ApiClient`'s. Runs
//! the real callers against a local fake mod.io and captures the
//! `warn`/`error` records `SentryLogWriter` would forward.

use std::collections::HashSet;
use std::sync::atomic::{AtomicBool, Ordering};

use super::*;
use crate::logging::report_capture::{capture_reports, log_lines, sentry_reports};
use crate::modio_api::auth_tests::{
    error_body, forbidden, token_expired, FakeModio, Received, GAME_ID, TOKEN,
};

const PRIVATE_MODS: [ModId; 3] = [ModId(101), ModId(102), ModId(103)];

/// Private mods: an api_key read is refused (403), and the bearer retry is
/// rejected because the session token expired.
fn private_mods_with_expired_token(request: &Received) -> (u16, Option<u32>, String) {
    if request.bearer {
        token_expired()
    } else {
        (
            403,
            None,
            r#"{"error":{"code":403,"message":"Forbidden"}}"#.to_string(),
        )
    }
}

fn bearer_requests(server: &FakeModio) -> usize {
    server
        .received()
        .iter()
        .filter(|request| request.bearer)
        .count()
}

#[tokio::test]
async fn an_expired_token_while_mapping_dependencies_is_not_reported_per_mod() {
    capture_reports();
    let server = FakeModio::start(private_mods_with_expired_token);
    let state = ModioState::signed_in_against(server.base_url.clone(), TOKEN);

    let installed: HashSet<ModId> = PRIVATE_MODS.into_iter().collect();
    let map = build_dependency_map(&state, &installed).await;

    assert_eq!(sentry_reports(), Vec::<String>::new());
    assert!(state.auth_status().session_expired);
    assert_eq!(map.len(), PRIVATE_MODS.len());
    assert!(map.values().all(Vec::is_empty));
    assert_eq!(
        server.received().len(),
        2,
        "only the first mod should be read before the session ended: {:#?}",
        server.received()
    );
    assert_eq!(bearer_requests(&server), 1);
}

fn server_error(_: &Received) -> (u16, Option<u32>, String) {
    (
        500,
        None,
        r#"{"error":{"code":500,"message":"Internal Server Error"}}"#.to_string(),
    )
}

/// True when `report` names any of `ids`: ids in a report would make Sentry
/// open one issue per mod.
fn names_an_id(report: &str, ids: &[impl ToString]) -> bool {
    ids.iter().any(|id| report.contains(&id.to_string()))
}

/// Builds the dependency map of the installed `PRIVATE_MODS`, checks that
/// every failed read was reported once, with the same text and no mod id, and
/// returns that text.
async fn the_one_id_free_report_per_dependency_read(state: &ModioState) -> String {
    capture_reports();
    let installed: HashSet<ModId> = PRIVATE_MODS.into_iter().collect();
    build_dependency_map(state, &installed).await;

    let reports = sentry_reports();
    assert_eq!(
        reports.len(),
        PRIVATE_MODS.len(),
        "one report per failed read: {reports:#?}"
    );
    assert!(
        reports.iter().all(|report| report == &reports[0]),
        "{reports:#?}"
    );
    assert!(!names_an_id(&reports[0], &PRIVATE_MODS), "{reports:#?}");
    reports[0].clone()
}

#[tokio::test]
async fn a_server_error_while_mapping_dependencies_is_reported_once_per_read_without_mod_ids() {
    let server = FakeModio::start(server_error);
    let state = ModioState::signed_in_against(server.base_url.clone(), TOKEN);

    the_one_id_free_report_per_dependency_read(&state).await;

    assert!(!state.auth_status().session_expired);
}

/// mod.io answers 200 with a body that is not the JSON we expect.
fn unparsable_body(_: &Received) -> (u16, Option<u32>, String) {
    (200, None, "<html>Bad gateway</html>".to_string())
}

#[tokio::test]
async fn an_unparsable_response_while_mapping_dependencies_is_reported_once_per_read_without_mod_ids(
) {
    let server = FakeModio::start(unparsable_body);
    let signed_out = ModioState::signed_out_against(server.base_url.clone());
    let signed_in = ModioState::signed_in_against(server.base_url.clone(), TOKEN);

    let signed_out_report = the_one_id_free_report_per_dependency_read(&signed_out).await;
    let signed_in_report = the_one_id_free_report_per_dependency_read(&signed_in).await;

    assert_eq!(
        signed_in_report, signed_out_report,
        "the same failure should group as one Sentry issue"
    );
}

fn bad_gateway(_: &Received) -> (u16, Option<u32>, String) {
    (502, None, "<html>Bad gateway</html>".to_string())
}

/// `ApiClient` keeps a mod.io outage out of Sentry, so the callers must too:
/// their warnings name the mod.
#[tokio::test]
async fn a_gateway_error_is_not_reported_by_the_callers_either() {
    capture_reports();
    let server = FakeModio::start(bad_gateway);
    let signed_out = ModioState::signed_out_against(server.base_url.clone());
    let signed_in = ModioState::signed_in_against(server.base_url.clone(), TOKEN);
    let installed: HashSet<ModId> = PRIVATE_MODS.into_iter().collect();

    for state in [&signed_out, &signed_in] {
        build_dependency_map(state, &installed).await;
        resolve_installed_file_version(state, ModId(100), FileId(70_707), None).await;
    }

    assert_eq!(sentry_reports(), Vec::<String>::new());
}

const EMPTY_LIST: &str = r#"{"data":[],"result_total":0}"#;

/// The `id-in` batch read only returns public mods, so every private mod falls
/// back to its own read.
fn batch_omits_private_mods_with_expired_token(request: &Received) -> (u16, Option<u32>, String) {
    if request.path == format!("/games/{GAME_ID}/mods") {
        (200, None, EMPTY_LIST.to_string())
    } else {
        private_mods_with_expired_token(request)
    }
}

fn failed_on_rejected_credentials(outcome: Option<&ModFetchOutcome>) -> bool {
    matches!(outcome, Some(ModFetchOutcome::Failed(error)) if error.credentials_rejected())
}

#[tokio::test]
async fn an_expired_token_while_fetching_mods_stops_the_per_mod_fallback() {
    capture_reports();
    let server = FakeModio::start(batch_omits_private_mods_with_expired_token);
    let state = ModioState::signed_in_against(server.base_url.clone(), TOKEN);

    let outcomes = fetch_mod_outcomes_batch(&state, &PRIVATE_MODS).await;

    assert_eq!(sentry_reports(), Vec::<String>::new());
    assert!(PRIVATE_MODS
        .iter()
        .all(|mod_id| failed_on_rejected_credentials(outcomes.get(mod_id))));
    let paths: Vec<String> = server
        .received()
        .into_iter()
        .map(|request| request.path)
        .collect();
    let mods = format!("/games/{GAME_ID}/mods");
    assert_eq!(
        paths,
        [mods.clone(), format!("{mods}/101"), format!("{mods}/101")]
    );
}

/// mod.io `error_ref` for "api_key supplied is invalid".
const API_KEY_INVALID_ERROR_REF: u32 = 11002;

/// mod.io refuses the game API key; the session token still works, but these
/// mods were deleted, so the bearer read finds nothing either.
fn api_key_refused_and_mods_gone(request: &Received) -> (u16, Option<u32>, String) {
    if request.bearer {
        (
            404,
            None,
            r#"{"error":{"code":404,"message":"Not Found"}}"#.to_string(),
        )
    } else {
        let body = error_body(API_KEY_INVALID_ERROR_REF, "api_key supplied is invalid.");
        (401, Some(API_KEY_INVALID_ERROR_REF), body)
    }
}

#[tokio::test]
async fn a_refused_api_key_on_the_batch_mod_fetch_is_reported_once() {
    capture_reports();
    let server = FakeModio::start(api_key_refused_and_mods_gone);
    let state = ModioState::signed_in_against(server.base_url.clone(), TOKEN);

    let outcomes = fetch_mod_outcomes_batch(&state, &PRIVATE_MODS).await;

    let reports = sentry_reports();
    assert_eq!(
        reports.len(),
        1,
        "only the client's own report: {reports:#?}"
    );
    assert!(
        reports[0].contains("game API key refused"),
        "{}",
        reports[0]
    );
    assert!(PRIVATE_MODS
        .iter()
        .all(|mod_id| matches!(outcomes.get(mod_id), Some(ModFetchOutcome::Unavailable))));
}

#[tokio::test]
async fn a_refused_api_key_on_the_batch_mod_fetch_tells_the_user_to_update() {
    let server = FakeModio::start(api_key_refused_and_mods_gone);
    let state = ModioState::signed_in_against(server.base_url.clone(), TOKEN);

    fetch_mod_outcomes_batch(&state, &PRIVATE_MODS).await;

    assert!(state.status().api_key_refused);
}

#[tokio::test]
async fn an_expired_token_while_listing_dependencies_is_not_reported_per_dependency() {
    capture_reports();
    let server = FakeModio::start(batch_omits_private_mods_with_expired_token);
    let state = ModioState::signed_in_against(server.base_url.clone(), TOKEN);
    state.store_dependencies(ModId(100), PRIVATE_MODS.to_vec());

    let result = crate::modio_client::list_mod_dependencies_inner(&state, ModId(100))
        .await
        .expect("dependency list should load");

    assert_eq!(sentry_reports(), Vec::<String>::new());
    let ids: Vec<ModId> = result.mods.iter().map(|dependency| dependency.id).collect();
    assert_eq!(ids, PRIVATE_MODS);
}

/// A public mod whose read works with the api_key; the session token that
/// the rating read needs has expired.
fn public_mod_with_expired_token(request: &Received) -> (u16, Option<u32>, String) {
    if request.bearer {
        token_expired()
    } else {
        (200, None, r#"{"id":100,"name":"Public mod"}"#.to_string())
    }
}

#[tokio::test]
async fn an_expired_token_while_loading_the_user_rating_is_not_reported() {
    capture_reports();
    let server = FakeModio::start(public_mod_with_expired_token);
    let state = ModioState::signed_in_against(server.base_url.clone(), TOKEN);

    let detail = crate::modio_client::get_mod_inner(&state, ModId(100))
        .await
        .expect("mod detail should load without the rating");

    assert_eq!(sentry_reports(), Vec::<String>::new());
    assert_eq!(detail.id, ModId(100));
    assert!(state.auth_status().session_expired);
}

#[tokio::test]
async fn an_expired_token_while_installing_dependencies_is_not_reported_per_mod() {
    capture_reports();
    let server = FakeModio::start(private_mods_with_expired_token);
    let state = ModioState::signed_in_against(server.base_url.clone(), TOKEN);
    for mod_id in PRIVATE_MODS {
        state.store_latest_file_id(mod_id, FileId(1));
    }

    let result = install_targets_internal(
        None,
        &state,
        Path::new("/nonexistent-game-dir"),
        PRIVATE_MODS.to_vec(),
        &mut Vec::new(),
        &mut HashMap::new(),
        InstallTargetsOptions {
            auto_update: true,
            root_mod_id: Some(ModId(999)),
            ..Default::default()
        },
    )
    .await;

    assert_eq!(sentry_reports(), Vec::<String>::new());
    let Err(error) = result else {
        panic!("the install should stop once the session is rejected");
    };
    assert!(error.credentials_rejected(), "{error}");
    assert_eq!(
        server.received().len(),
        2,
        "only the first dependency should be read: {:#?}",
        server.received()
    );
}

/// Public mod 100 depends on the private mods; their dependency reads need the
/// session token, which has expired.
fn public_mod_with_private_dependencies(request: &Received) -> (u16, Option<u32>, String) {
    if request.path == format!("/games/{GAME_ID}/mods/100/dependencies") && !request.bearer {
        let body = r#"{"data":[{"mod_id":101},{"mod_id":102},{"mod_id":103}],"result_total":3}"#;
        (200, None, body.to_string())
    } else {
        private_mods_with_expired_token(request)
    }
}

#[tokio::test]
async fn an_expired_token_while_resolving_install_order_stops_reading_dependencies() {
    capture_reports();
    let server = FakeModio::start(public_mod_with_private_dependencies);
    let state = ModioState::signed_in_against(server.base_url.clone(), TOKEN);

    let order = collect_install_order(&state, ModId(100))
        .await
        .expect("install order");

    assert_eq!(sentry_reports(), Vec::<String>::new());
    assert!(order.contains(&ModId(100)));
    assert_eq!(
        server.received().len(),
        3,
        "the root and the first private dependency only: {:#?}",
        server.received()
    );
}

#[tokio::test]
async fn an_expired_token_while_subscribing_is_a_rejected_credential() {
    capture_reports();
    let server = FakeModio::start(private_mods_with_expired_token);
    let state = ModioState::signed_in_against(server.base_url.clone(), TOKEN);

    let result = install_targets_internal(
        None,
        &state,
        Path::new("/nonexistent-game-dir"),
        vec![ModId(101)],
        &mut Vec::new(),
        &mut HashMap::new(),
        InstallTargetsOptions {
            should_subscribe: true,
            auto_update: true,
            root_mod_id: Some(ModId(101)),
            ..Default::default()
        },
    )
    .await;

    let Err(error) = result else {
        panic!("subscribing with an expired token should fail");
    };
    assert!(error.credentials_rejected(), "{error}");
    assert_eq!(sentry_reports(), Vec::<String>::new());
}

// --- Private mods while signed out (issue #68) --------------------------------

/// Private mods read without a session token: mod.io refuses the api_key read.
fn private_mods_signed_out(request: &Received) -> (u16, Option<u32>, String) {
    if request.path == format!("/games/{GAME_ID}/mods") {
        (200, None, EMPTY_LIST.to_string())
    } else {
        forbidden()
    }
}

#[tokio::test]
async fn private_mods_while_signed_out_are_not_reported_per_mod() {
    capture_reports();
    let server = FakeModio::start(private_mods_signed_out);
    let state = ModioState::signed_out_against(server.base_url.clone());

    let outcomes = fetch_mod_outcomes_batch(&state, &PRIVATE_MODS).await;
    let installed: HashSet<ModId> = PRIVATE_MODS.into_iter().collect();
    let map = build_dependency_map(&state, &installed).await;

    assert_eq!(sentry_reports(), Vec::<String>::new());
    assert!(PRIVATE_MODS
        .iter()
        .all(|mod_id| matches!(outcomes.get(mod_id), Some(ModFetchOutcome::Failed(_)))));
    assert!(map.values().all(Vec::is_empty));
    assert_eq!(bearer_requests(&server), 0);
}

// --- Installed mod file deleted on mod.io (issue #75) ------------------------

/// mod.io `error_ref` for "The requested file id could not be found."
const MODFILE_NOT_FOUND_ERROR_REF: u32 = 14000;

/// Mod 100's installed file 7 was deleted or replaced by its author.
fn installed_file_deleted(_: &Received) -> (u16, Option<u32>, String) {
    let body = error_body(
        MODFILE_NOT_FOUND_ERROR_REF,
        "The requested file id could not be found.",
    );
    (404, Some(MODFILE_NOT_FOUND_ERROR_REF), body)
}

#[tokio::test]
async fn a_deleted_installed_file_is_not_reported_when_resolving_its_version() {
    capture_reports();
    let server = FakeModio::start(installed_file_deleted);
    let state = ModioState::signed_out_against(server.base_url.clone());

    let label = resolve_installed_file_version(&state, ModId(100), FileId(7), None).await;

    assert_eq!(sentry_reports(), Vec::<String>::new());
    assert_eq!(label, "");
}

#[tokio::test]
async fn a_server_error_when_resolving_an_installed_version_is_reported_once_without_ids() {
    capture_reports();
    let server = FakeModio::start(server_error);
    let state = ModioState::signed_out_against(server.base_url.clone());

    resolve_installed_file_version(&state, ModId(100), FileId(70_707), None).await;

    let reports = sentry_reports();
    assert_eq!(reports.len(), 1, "{reports:#?}");
    assert!(!names_an_id(&reports[0], &[100, 70_707]), "{reports:#?}");
}

#[tokio::test]
async fn a_deleted_installed_file_is_not_requested_again_on_the_next_refresh() {
    let server = FakeModio::start(installed_file_deleted);
    let state = ModioState::signed_out_against(server.base_url.clone());

    resolve_installed_file_version(&state, ModId(100), FileId(7), None).await;
    let label = resolve_installed_file_version(&state, ModId(100), FileId(7), None).await;

    assert_eq!(label, "");
    assert_eq!(server.received().len(), 1, "{:#?}", server.received());
}

/// Mod 100 still exists, but the version the user picked (file 7) was deleted.
fn picked_version_deleted(request: &Received) -> (u16, Option<u32>, String) {
    if request.path == format!("/games/{GAME_ID}/mods/100") {
        (200, None, r#"{"id":100,"name":"Some mod"}"#.to_string())
    } else {
        installed_file_deleted(request)
    }
}

async fn install_picked_version(
    state: &ModioState,
    file_id: FileId,
) -> Result<InstallModResult, ModioError> {
    install_targets_internal(
        None,
        state,
        Path::new("/nonexistent-game-dir"),
        vec![ModId(100)],
        &mut Vec::new(),
        &mut HashMap::new(),
        InstallTargetsOptions {
            auto_update: true,
            file_override: Some(FileOverride {
                mod_id: ModId(100),
                file_id,
            }),
            root_mod_id: Some(ModId(100)),
            ..Default::default()
        },
    )
    .await
}

#[tokio::test]
async fn installing_a_deleted_version_drops_the_stale_version_list() {
    let server = FakeModio::start(picked_version_deleted);
    let state = ModioState::signed_out_against(server.base_url.clone());
    state.store_latest_file_id(ModId(100), FileId(8));
    state.store_mod_files(ModId(100), Vec::new());

    let _ = install_picked_version(&state, FileId(7)).await;

    assert!(
        state.cached_mod_files(ModId(100)).is_none(),
        "the versions list should be fetched again"
    );
}

#[tokio::test]
async fn installing_a_deleted_version_tells_the_user_and_is_not_reported() {
    capture_reports();
    let server = FakeModio::start(picked_version_deleted);
    let state = ModioState::signed_out_against(server.base_url.clone());
    state.store_latest_file_id(ModId(100), FileId(8));

    let result = install_picked_version(&state, FileId(7)).await;

    assert_eq!(sentry_reports(), Vec::<String>::new());
    let Err(error) = result else {
        panic!("installing a deleted version should fail");
    };
    assert_eq!(
        error.message,
        "This version of Some mod is no longer on mod.io. Its author deleted or replaced it. Pick another version, or install the latest one."
    );
    assert_eq!(error.log_level(log::Level::Error), log::Level::Info);
    assert!(
        error.is_modfile_deleted(),
        "a restored profile falls back on this"
    );
}

// --- Rate-limited reads (issue #138) ------------------------------------------

/// mod.io `error_ref` for "too many requests in a short period".
const RATE_LIMITED_ERROR_REF: u32 = 11008;

/// The first request is rate limited (429); every later one answers 200 with
/// `body`.
fn rate_limited_once(
    body: &'static str,
) -> impl Fn(&Received) -> (u16, Option<u32>, String) + Send + Sync + 'static {
    let limited = AtomicBool::new(false);
    move |_| {
        if limited.swap(true, Ordering::SeqCst) {
            (200, None, body.to_string())
        } else {
            let body = format!(
                r#"{{"error":{{"code":429,"error_ref":{RATE_LIMITED_ERROR_REF},"message":"Too many requests."}}}}"#
            );
            (429, Some(RATE_LIMITED_ERROR_REF), body)
        }
    }
}

/// Checks that the one rate-limited read of `route` was reported once, by
/// `ApiClient`, that it was retried, and that the log file kept the caller's
/// `retry_line` at info.
fn assert_reported_once_and_retried(server: &FakeModio, route: &str, retry_line: &str) {
    let reports = sentry_reports();
    assert_eq!(
        reports.len(),
        1,
        "one report per rate-limited read: {reports:#?}"
    );
    assert!(
        reports[0].contains(&format!(
            "mod.io API error: GET {route} returned status=429"
        )),
        "{reports:#?}"
    );
    assert_eq!(
        server.received().len(),
        2,
        "the read should be retried: {:#?}",
        server.received()
    );
    let lines = log_lines();
    assert!(
        lines
            .iter()
            .any(|line| line.starts_with(&format!("INFO: {retry_line}"))),
        "the retry should still be in the log file: {lines:#?}"
    );
}

#[tokio::test(start_paused = true)]
async fn a_rate_limited_dependency_read_is_reported_once_by_the_api_client() {
    capture_reports();
    let server = FakeModio::start(rate_limited_once(EMPTY_LIST));
    let state = ModioState::signed_out_against(server.base_url.clone());

    let installed: HashSet<ModId> = [ModId(100)].into_iter().collect();
    let map = build_dependency_map(&state, &installed).await;

    assert_reported_once_and_retried(
        &server,
        "/games/{game}/mods/{mod}/dependencies",
        "mod.io rate limit hit, retrying, mod.io gave no Retry-After",
    );
    assert_eq!(map.get(&ModId(100)), Some(&Vec::new()));
}

#[tokio::test(start_paused = true)]
async fn a_rate_limited_batch_mod_read_is_reported_once_by_the_api_client() {
    capture_reports();
    let server = FakeModio::start(rate_limited_once(
        r#"{"data":[{"id":100,"name":"Some mod"}],"result_total":1}"#,
    ));
    let state = ModioState::signed_out_against(server.base_url.clone());

    let outcomes = fetch_mod_outcomes_batch(&state, &[ModId(100)]).await;

    assert_reported_once_and_retried(
        &server,
        "/games/{game}/mods",
        "mod.io rate limit hit on batch mod fetch, retrying, mod.io gave no Retry-After",
    );
    assert!(matches!(
        outcomes.get(&ModId(100)),
        Some(ModFetchOutcome::Found(_))
    ));
}

// --- Bounded rate-limit retries (issue #143) ----------------------------------

fn always_rate_limited(_: &Received) -> (u16, Option<u32>, String) {
    let body = format!(
        r#"{{"error":{{"code":429,"error_ref":{RATE_LIMITED_ERROR_REF},"message":"Too many requests."}}}}"#
    );
    (429, Some(RATE_LIMITED_ERROR_REF), body)
}

#[tokio::test(start_paused = true)]
async fn a_mod_read_under_a_sustained_rate_limit_fails_after_one_retry() {
    capture_reports();
    let server = FakeModio::start(always_rate_limited);
    let state = ModioState::signed_out_against(server.base_url.clone());

    let outcome = crate::modio_client::fetch_mod_outcome(&state, ModId(100)).await;

    assert!(
        matches!(outcome, ModFetchOutcome::Failed(_)),
        "the read should give up"
    );
    assert_eq!(
        server.received().len(),
        2,
        "one retry: {:#?}",
        server.received()
    );
    let reports = sentry_reports();
    assert_eq!(
        reports.len(),
        2,
        "one ApiClient report per request: {reports:#?}"
    );
    assert!(reports.iter().all(|report| report
        .contains("mod.io API error: GET /games/{game}/mods/{mod} returned status=429")));
    let lines = log_lines();
    assert!(
        lines.iter().any(|line| line.starts_with(
            "INFO: mod.io rate limit hit on mod fetch, retrying, mod.io gave no Retry-After"
        )),
        "the retry should be in the log file: {lines:#?}"
    );
}

// --- Rate-limited batch reads skip the per-mod fallback (issue #147) ----------

fn failed_on_rate_limit(outcome: Option<&ModFetchOutcome>) -> bool {
    matches!(outcome, Some(ModFetchOutcome::Failed(error)) if error.is_rate_limited())
}

#[tokio::test(start_paused = true)]
async fn a_batch_mod_read_under_a_sustained_rate_limit_fails_without_per_mod_reads() {
    capture_reports();
    let server = FakeModio::start(always_rate_limited);
    let state = ModioState::signed_out_against(server.base_url.clone());

    let outcomes = fetch_mod_outcomes_batch(&state, &PRIVATE_MODS).await;

    assert!(PRIVATE_MODS
        .iter()
        .all(|mod_id| failed_on_rate_limit(outcomes.get(mod_id))));
    let paths: Vec<String> = server
        .received()
        .into_iter()
        .map(|request| request.path)
        .collect();
    let mods = format!("/games/{GAME_ID}/mods");
    assert_eq!(
        paths,
        [mods.clone(), mods],
        "the batch and its one retry only"
    );
    let reports = sentry_reports();
    assert_eq!(
        reports.len(),
        2,
        "one ApiClient report per request: {reports:#?}"
    );
    assert!(reports
        .iter()
        .all(|report| report
            .contains("mod.io API error: GET /games/{game}/mods returned status=429")));
    let lines = log_lines();
    assert!(
        lines.iter().any(
            |line| line.starts_with("INFO: Batch mod fetch still rate limited after its retry")
        ),
        "the final failure should be in the log file at info: {lines:#?}"
    );
}

#[tokio::test(start_paused = true)]
async fn a_batch_still_rate_limited_after_its_retry_fails_the_later_chunks_without_requests() {
    let server = FakeModio::start(always_rate_limited);
    let state = ModioState::signed_out_against(server.base_url.clone());
    // More ids than one `id-in` request takes (100), so the read needs two chunks.
    let mod_ids: Vec<ModId> = (1..=150).map(ModId).collect();

    let outcomes = fetch_mod_outcomes_batch(&state, &mod_ids).await;

    assert!(mod_ids
        .iter()
        .all(|mod_id| failed_on_rate_limit(outcomes.get(mod_id))));
    let paths: Vec<String> = server
        .received()
        .into_iter()
        .map(|request| request.path)
        .collect();
    assert_eq!(
        paths.len(),
        2,
        "the first chunk and its one retry only: {paths:#?}"
    );
}

// --- The retry waits for mod.io's Retry-After (issue #149) --------------------

const ONE_MOD: &str = r#"{"id":100,"name":"Some mod"}"#;

/// Reads mod 100 from `server`, which rate limits the first request, checks
/// that the one retry found it, and returns how long the read took.
async fn time_the_retried_mod_read(server: &FakeModio) -> Duration {
    let state = ModioState::signed_out_against(server.base_url.clone());

    let started = tokio::time::Instant::now();
    let outcome = crate::modio_client::fetch_mod_outcome(&state, ModId(100)).await;
    let waited = started.elapsed();

    assert!(
        matches!(outcome, ModFetchOutcome::Found(_)),
        "the retry should find the mod"
    );
    assert_eq!(
        server.received().len(),
        2,
        "one retry: {:#?}",
        server.received()
    );
    waited
}

#[tokio::test(start_paused = true)]
async fn a_rate_limited_mod_read_is_retried_once_its_retry_after_window_ends() {
    capture_reports();
    let server = FakeModio::start_with_retry_after(5, rate_limited_once(ONE_MOD));

    let waited = time_the_retried_mod_read(&server).await;

    assert!(
        waited >= Duration::from_secs(5) && waited < Duration::from_secs(10),
        "the retry should wait out the 5 s Retry-After, not 61 s: waited {waited:?}"
    );
    let lines = log_lines();
    assert!(
        lines.iter().any(|line| line
            .starts_with("INFO: mod.io rate limit hit on mod fetch, retrying after the 5 seconds mod.io asked for")),
        "the retry should name mod.io's wait: {lines:#?}"
    );
}

#[tokio::test(start_paused = true)]
async fn a_rate_limited_mod_read_without_retry_after_is_retried_after_a_minute() {
    capture_reports();
    let server = FakeModio::start(rate_limited_once(ONE_MOD));

    let waited = time_the_retried_mod_read(&server).await;

    assert!(
        waited >= Duration::from_secs(60) && waited < Duration::from_secs(65),
        "with no Retry-After the retry should wait about a minute: waited {waited:?}"
    );
}
