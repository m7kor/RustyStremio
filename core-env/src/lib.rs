use chrono::{DateTime, Utc};
use futures::{FutureExt, future};
use http::Request;
use serde::{Deserialize, Serialize};
use std::future::Future;
use std::ops::{Deref, DerefMut};
use std::pin::Pin;
use std::sync::{
    Arc, LazyLock, OnceLock, RwLock,
    atomic::{AtomicBool, Ordering},
    mpsc::{Receiver, SyncSender, TrySendError},
};
use tokio::runtime::Handle;
use tokio::sync::{OwnedSemaphorePermit, Semaphore};

use stremio_core::{
    constants::PROFILE_STORAGE_KEY,
    models::{ctx::Ctx, streaming_server::StreamingServer},
    runtime::{Env, EnvError, EnvFuture, TryEnvFuture},
};

pub mod addon_health;
mod http_cache;

static HTTP_CLIENT: OnceLock<reqwest::Client> = OnceLock::new();
static TOKIO_HANDLE: OnceLock<Handle> = OnceLock::new();
#[cfg(feature = "in-process")]
static IN_PROCESS_ROUTER: LazyLock<std::sync::Mutex<Option<(u64, axum::Router)>>> =
    LazyLock::new(|| std::sync::Mutex::new(None));
type SequentialFuture = Pin<Box<dyn Future<Output = ()> + Send + 'static>>;
const SEQUENTIAL_QUEUE_CAPACITY: usize = 64;
const SEQUENTIAL_WORKER_STACK_BYTES: usize = 512 * 1024;
static SEQUENTIAL_EXECUTOR: OnceLock<SyncSender<SequentialFuture>> = OnceLock::new();
static SEQUENTIAL_SATURATED: AtomicBool = AtomicBool::new(false);

/// Registers the application runtime so core work can be scheduled safely from
/// native callback threads such as the libmpv actor.
pub fn install_runtime_handle(handle: Handle) {
    let _ = TOKIO_HANDLE.set(handle.clone());
    let _ = SEQUENTIAL_EXECUTOR.get_or_init(|| start_sequential_executor(&handle));
}

pub fn spawn_on_runtime(future: impl Future<Output = ()> + Send + 'static) {
    if let Some(handle) = TOKIO_HANDLE.get() {
        drop(handle.spawn(future));
    } else if let Ok(handle) = Handle::try_current() {
        drop(handle.spawn(future));
    } else {
        tracing::error!("cannot schedule core future because no Tokio runtime is registered");
    }
}

fn start_sequential_executor(handle: &Handle) -> SyncSender<SequentialFuture> {
    let (sender, receiver) = std::sync::mpsc::sync_channel(SEQUENTIAL_QUEUE_CAPACITY);
    let handle = handle.clone();
    if let Err(error) = std::thread::Builder::new()
        .name("stremio-core-sequential".to_owned())
        .stack_size(SEQUENTIAL_WORKER_STACK_BYTES)
        .spawn(move || run_sequential(&handle, receiver))
    {
        tracing::error!(%error, "could not start sequential core executor");
    }
    sender
}

fn sequential_executor() -> Option<&'static SyncSender<SequentialFuture>> {
    if let Some(sender) = SEQUENTIAL_EXECUTOR.get() {
        return Some(sender);
    }

    let handle = TOKIO_HANDLE
        .get()
        .cloned()
        .or_else(|| Handle::try_current().ok())?;
    Some(SEQUENTIAL_EXECUTOR.get_or_init(|| start_sequential_executor(&handle)))
}

fn run_sequential(handle: &Handle, receiver: Receiver<SequentialFuture>) {
    while let Ok(future) = receiver.recv() {
        handle.block_on(future);
    }
}

fn submit_sequential(
    sender: &SyncSender<SequentialFuture>,
    future: SequentialFuture,
) -> Result<(), SequentialFuture> {
    match sender.try_send(future) {
        Ok(()) => Ok(()),
        Err(TrySendError::Full(future)) => {
            if SEQUENTIAL_SATURATED
                .compare_exchange(false, true, Ordering::AcqRel, Ordering::Relaxed)
                .is_ok()
            {
                tracing::warn!(
                    capacity = SEQUENTIAL_QUEUE_CAPACITY,
                    "sequential core executor saturated; applying producer backpressure"
                );
            }
            let result = sender.send(future).map_err(|error| error.0);
            SEQUENTIAL_SATURATED.store(false, Ordering::Release);
            result
        }
        Err(TrySendError::Disconnected(future)) => Err(future),
    }
}

static LOOPBACK_HTTP_CLIENT: std::sync::OnceLock<reqwest::Client> = std::sync::OnceLock::new();
static EMBEDDED_SERVER_AUTH: std::sync::OnceLock<(String, String)> = std::sync::OnceLock::new();

/// Registers the embedded streaming server's origin and per-run auth token so
/// loopback `stremio-core` requests omit the external `Origin` header and
/// attach `X-Stremio-Token` strictly to that exact origin.
pub fn set_embedded_server_auth(base_url: &str, token: String) {
    if let Ok(parsed) = url::Url::parse(base_url) {
        let origin = parsed.origin().ascii_serialization();
        let _ = EMBEDDED_SERVER_AUTH.set((origin, token));
    }
}

pub fn embedded_server_token_for(url_str: &str) -> Option<&'static str> {
    let (expected_origin, token) = EMBEDDED_SERVER_AUTH.get()?;
    let parsed = url::Url::parse(url_str).ok()?;
    (parsed.origin().ascii_serialization() == *expected_origin).then_some(token.as_str())
}

/// Returns the per-run token for the embedded server regardless of URL. Only
/// for the trusted in-process router path.
pub fn embedded_server_token() -> Option<&'static str> {
    EMBEDDED_SERVER_AUTH.get().map(|(_, token)| token.as_str())
}

pub fn embedded_server_origin() -> Option<&'static str> {
    EMBEDDED_SERVER_AUTH
        .get()
        .map(|(origin, _)| origin.as_str())
}

fn is_loopback_url(url_str: &str) -> bool {
    let Ok(parsed) = url::Url::parse(url_str) else {
        return false;
    };
    let Some(host) = parsed.host_str() else {
        return false;
    };
    let bare = host.trim_matches(['[', ']']);
    bare.eq_ignore_ascii_case("localhost")
        || bare
            .parse::<std::net::IpAddr>()
            .is_ok_and(|ip| ip.is_loopback())
}

fn get_http_client() -> &'static reqwest::Client {
    HTTP_CLIENT.get_or_init(|| {
        let mut headers = reqwest::header::HeaderMap::new();
        headers.insert(
            "Origin",
            reqwest::header::HeaderValue::from_static("https://app.strem.io"),
        );
        headers.insert(
            "Referer",
            reqwest::header::HeaderValue::from_static("https://app.strem.io/"),
        );

        reqwest::Client::builder()
            .user_agent("Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Stremio/4.4.168 Chrome/110.0.0.0 Safari/537.36")
            .default_headers(headers)
            .timeout(std::time::Duration::from_secs(15))
            .connect_timeout(std::time::Duration::from_secs(10))
            .pool_idle_timeout(std::time::Duration::from_secs(60))
            .pool_max_idle_per_host(8)
            .tcp_keepalive(std::time::Duration::from_secs(30))
            .build()
            .unwrap_or_else(|error| {
                tracing::warn!(%error, "failed to build configured HTTP client; using defaults");
                reqwest::Client::new()
            })
    })
}

fn get_loopback_http_client() -> &'static reqwest::Client {
    LOOPBACK_HTTP_CLIENT.get_or_init(|| {
        reqwest::Client::builder()
            .user_agent("Stremio-Native/1")
            .timeout(std::time::Duration::from_secs(15))
            .connect_timeout(std::time::Duration::from_secs(10))
            .pool_idle_timeout(std::time::Duration::from_secs(60))
            .pool_max_idle_per_host(8)
            .tcp_keepalive(std::time::Duration::from_secs(30))
            .build()
            .unwrap_or_else(|error| {
                tracing::warn!(%error, "failed to build loopback HTTP client; using defaults");
                reqwest::Client::new()
            })
    })
}

pub(crate) fn sanitized_url_for_log(raw: &str) -> String {
    let Ok(parsed) = url::Url::parse(raw) else {
        return "<invalid-url>".to_owned();
    };
    let origin = parsed.origin().ascii_serialization();
    if parsed.path() == "/" {
        format!("{origin}/")
    } else {
        format!("{origin}/<redacted>")
    }
}

pub struct DesktopEnv;

impl DesktopEnv {
    #[allow(unused)]
    async fn fetch_in_process<IN, OUT>(request: Request<IN>) -> Result<OUT, EnvError>
    where
        IN: Serialize + Send + 'static,
        for<'de> OUT: Deserialize<'de> + Send + 'static,
    {
        #[cfg(feature = "in-process")]
        {
            use tower::ServiceExt;

            let router = in_process_router()?;

            // Construct the Tower request
            let (mut parts, body) = request.into_parts();
            // The in-process router enforces the same token as the HTTP server.
            // Attach it here so trusted core requests do not 401.
            if let Some(token) = embedded_server_token()
                && let Ok(value) = http::HeaderValue::from_str(token)
            {
                parts
                    .headers
                    .insert(http::HeaderName::from_static("x-stremio-token"), value);
            }
            let body_bytes = if matches!(parts.method, http::Method::GET | http::Method::HEAD) {
                Vec::new()
            } else {
                serde_json::to_vec(&body).map_err(|e| EnvError::Serde(e.to_string()))?
            };
            let axum_req = Request::from_parts(parts, axum::body::Body::from(body_bytes));

            // Call the router in-memory
            let response = router
                .oneshot(axum_req)
                .await
                .map_err(|e| EnvError::Fetch(e.to_string()))?;

            // Extract the body
            const MAX_IN_PROCESS_RESPONSE_BYTES: usize = 64 * 1024 * 1024;
            let body_data =
                axum::body::to_bytes(response.into_body(), MAX_IN_PROCESS_RESPONSE_BYTES)
                    .await
                    .map_err(|e| EnvError::Fetch(e.to_string()))?;

            let result: OUT =
                serde_json::from_slice(&body_data).map_err(|e| EnvError::Serde(e.to_string()))?;

            Ok(result)
        }
        #[cfg(not(feature = "in-process"))]
        {
            Err(EnvError::Other(
                "in-process feature is not enabled".to_string(),
            ))
        }
    }

    async fn fetch_http<IN, OUT>(request: Request<IN>) -> Result<OUT, EnvError>
    where
        IN: Serialize + Send + 'static,
        for<'de> OUT: Deserialize<'de> + Send + 'static,
    {
        let (parts, body) = request.into_parts();
        let url_str = parts.uri.to_string();
        let client = if is_loopback_url(&url_str) {
            get_loopback_http_client()
        } else {
            get_http_client()
        };
        if let Some(cache_request) = http_cache::CacheRequest::classify(&parts) {
            return http_cache::fetch(cache_request, client.clone()).await;
        }
        let method = match parts.method {
            http::Method::GET => reqwest::Method::GET,
            http::Method::POST => reqwest::Method::POST,
            http::Method::PUT => reqwest::Method::PUT,
            http::Method::DELETE => reqwest::Method::DELETE,
            http::Method::HEAD => reqwest::Method::HEAD,
            _ => reqwest::Method::GET,
        };

        let log_url = sanitized_url_for_log(&url_str);
        tracing::debug!(method = ?parts.method, url = %log_url, "Sending Core API request");

        let mut req_builder = client.request(method, &url_str);

        for (key, val) in parts.headers.iter() {
            req_builder = req_builder.header(key.as_str(), val.as_bytes());
        }
        if let Some(token) = embedded_server_token_for(&url_str) {
            req_builder = req_builder.header("x-stremio-token", token);
        }

        if parts.method != http::Method::GET {
            req_builder = req_builder.json(&body);
        }

        let start = std::time::Instant::now();
        let resp = req_builder.send().await.map_err(|error| {
            let error = error.without_url();
            addon_health::record_addon_outcome(&url_str, None, start.elapsed().as_millis() as u64);
            tracing::error!(url = %log_url, error = %error, "Core API request failed");
            EnvError::Fetch(error.to_string())
        })?;

        let elapsed = start.elapsed().as_millis();
        let status_code = resp.status().as_u16();
        addon_health::record_addon_outcome(&url_str, Some(status_code), elapsed as u64);
        if resp.status().is_client_error() || resp.status().is_server_error() {
            tracing::warn!(
                url = %log_url,
                status = %resp.status(),
                elapsed_ms = elapsed,
                "Core API request returned error status"
            );
        } else if elapsed > 300 {
            tracing::warn!(
                url = %log_url,
                status = %resp.status(),
                elapsed_ms = elapsed,
                "Core API request took longer than threshold"
            );
        } else {
            tracing::debug!(
                url = %log_url,
                status = %resp.status(),
                elapsed_ms = elapsed,
                "Core API request completed"
            );
        }

        let val: OUT = resp
            .json()
            .await
            .map_err(|error| EnvError::Fetch(error.without_url().to_string()))?;

        Ok(val)
    }
}

static DB: OnceLock<RwLock<Option<turso::Database>>> = OnceLock::new();
static CORE_DB_SHUTTING_DOWN: AtomicBool = AtomicBool::new(false);
const CORE_DB_SLOTS: usize = 6;
static CORE_DB_SEMAPHORE: OnceLock<Arc<Semaphore>> = OnceLock::new();

pub(crate) struct CoreDbConnection {
    // `conn` is declared before `_permit` so the SQLite connection is dropped
    // before the concurrency slot is returned to the semaphore.
    conn: turso::Connection,
    _permit: OwnedSemaphorePermit,
}

impl Deref for CoreDbConnection {
    type Target = turso::Connection;

    fn deref(&self) -> &Self::Target {
        &self.conn
    }
}

impl DerefMut for CoreDbConnection {
    fn deref_mut(&mut self) -> &mut Self::Target {
        &mut self.conn
    }
}
static CREDENTIAL_STORE: OnceLock<Arc<dyn credential_store::CredentialStore>> = OnceLock::new();
static ACTIVE_PROFILE_ID: LazyLock<RwLock<String>> =
    LazyLock::new(|| RwLock::new("default".to_owned()));
const AUTH_VAULT_SENTINEL: &str = "__STREMIO_NATIVE_OS_VAULT__";

pub fn install_credential_store(store: Arc<dyn credential_store::CredentialStore>) {
    let _ = CREDENTIAL_STORE.set(store);
}

pub fn set_active_profile_scope(profile_id: impl Into<String>) {
    *ACTIVE_PROFILE_ID
        .write()
        .unwrap_or_else(|poisoned| poisoned.into_inner()) = profile_id.into();
}

pub async fn load_profile_scope(
    profile_id: &str,
) -> Result<Option<stremio_core::types::profile::Profile>, EnvError> {
    let mut conn = get_db_conn().await?;
    let mut rows = conn
        .query(
            "SELECT value FROM profile_core_storage WHERE profile_id = ? AND key = ?",
            (profile_id, PROFILE_STORAGE_KEY),
        )
        .await
        .map_err(|error| EnvError::StorageReadError(error.to_string()))?;
    let value = rows
        .next()
        .await
        .map_err(|error| EnvError::StorageReadError(error.to_string()))?
        .map(|row| row.get::<String>(0))
        .transpose()
        .map_err(|error| EnvError::StorageReadError(error.to_string()))?;
    drop(rows);
    let Some(value) = value else {
        return Ok(None);
    };
    let mut raw: serde_json::Value =
        serde_json::from_str(&value).map_err(|error| EnvError::Serde(error.to_string()))?;
    rehydrate_profile_from_vault(&mut conn, profile_id, &mut raw).await?;
    serde_json::from_value(raw)
        .map(Some)
        .map_err(|error| EnvError::Serde(error.to_string()))
}

fn active_profile_scope() -> String {
    ACTIVE_PROFILE_ID
        .read()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .clone()
}

fn credential_store() -> &'static Arc<dyn credential_store::CredentialStore> {
    CREDENTIAL_STORE.get_or_init(|| Arc::new(credential_store::PlatformCredentialStore::default()))
}

fn profile_auth_key(value: &mut serde_json::Value) -> Option<&mut serde_json::Value> {
    value
        .as_object_mut()?
        .get_mut("auth")?
        .as_object_mut()?
        .get_mut("key")
}

fn credential_error(operation: &str, error: credential_store::CredentialError) -> EnvError {
    let message = match error {
        credential_store::CredentialError::Missing => "profile credential is missing",
        credential_store::CredentialError::Locked => "operating-system credential vault is locked",
        credential_store::CredentialError::Unavailable => {
            "operating-system credential vault is unavailable"
        }
        _ => "operating-system credential vault operation failed",
    };
    EnvError::Other(format!("{operation}: {message}"))
}

fn vault_reference(profile_id: &str) -> Result<credential_store::CredentialRef, EnvError> {
    credential_store::CredentialRef::stremio_auth(profile_id)
        .map_err(|error| credential_error("credential reference", error))
}

pub async fn delete_profile_credential(profile_id: &str) -> Result<(), EnvError> {
    let reference = vault_reference(profile_id)?;
    match credential_store().delete(&reference).await {
        Ok(()) | Err(credential_store::CredentialError::Missing) => Ok(()),
        Err(error) => Err(credential_error("delete profile credential", error)),
    }
}

/// Migrates legacy plaintext Stremio auth keys stored in `profile_core_storage`
/// into the OS credential vault for every local profile, replacing the stored
/// key with the vault sentinel. Safe to call on every startup; already
/// migrated or signed-out profiles are left untouched.
pub async fn migrate_stored_profile_credentials() -> Result<usize, EnvError> {
    let mut conn = get_db_conn().await?;
    let mut rows = conn
        .query(
            "SELECT profile_id, value FROM profile_core_storage WHERE key = ?",
            [PROFILE_STORAGE_KEY],
        )
        .await
        .map_err(|error| EnvError::StorageReadError(error.to_string()))?;
    let mut pending = Vec::new();
    while let Some(row) = rows
        .next()
        .await
        .map_err(|error| EnvError::StorageReadError(error.to_string()))?
    {
        let profile_id: String = row
            .get(0)
            .map_err(|error| EnvError::StorageReadError(error.to_string()))?;
        let raw: String = row
            .get(1)
            .map_err(|error| EnvError::StorageReadError(error.to_string()))?;
        let Ok(mut profile) = serde_json::from_str::<serde_json::Value>(&raw) else {
            continue;
        };
        let Some(key) = profile_auth_key(&mut profile) else {
            continue;
        };
        if key.is_null() || key.as_str() == Some(AUTH_VAULT_SENTINEL) {
            continue;
        }
        let secret = serde_json::to_vec(key).map_err(|error| EnvError::Serde(error.to_string()))?;
        pending.push((profile_id, profile, secret));
    }
    drop(rows);
    let migrated = pending.len();
    for (profile_id, mut profile, secret) in pending {
        let reference = vault_reference(&profile_id)?;
        credential_store()
            .put(
                &reference,
                credential_store::SecretKind::StremioAuth,
                credential_store::SecretValue::new(secret),
            )
            .await
            .map_err(|error| credential_error("migrate profile credential", error))?;
        if let Some(key) = profile_auth_key(&mut profile) {
            *key = serde_json::Value::String(AUTH_VAULT_SENTINEL.to_owned());
        }
        persist_profile_row(&mut conn, &profile_id, &profile).await?;
    }
    Ok(migrated)
}

async fn prepare_profile_for_storage(
    profile_id: &str,
    value: &mut serde_json::Value,
) -> Result<(), EnvError> {
    let reference = vault_reference(profile_id)?;
    match profile_auth_key(value) {
        Some(key) if key.as_str() == Some(AUTH_VAULT_SENTINEL) => Ok(()),
        Some(key) => {
            let secret =
                serde_json::to_vec(key).map_err(|error| EnvError::Serde(error.to_string()))?;
            credential_store()
                .put(
                    &reference,
                    credential_store::SecretKind::StremioAuth,
                    credential_store::SecretValue::new(secret),
                )
                .await
                .map_err(|error| credential_error("store profile credential", error))?;
            *key = serde_json::Value::String(AUTH_VAULT_SENTINEL.to_owned());
            Ok(())
        }
        None => match credential_store().delete(&reference).await {
            Ok(()) | Err(credential_store::CredentialError::Missing) => Ok(()),
            Err(error) => Err(credential_error("delete profile credential", error)),
        },
    }
}

async fn persist_profile_row(
    conn: &mut CoreDbConnection,
    profile_id: &str,
    raw: &serde_json::Value,
) -> Result<(), EnvError> {
    let redacted =
        serde_json::to_string(raw).map_err(|error| EnvError::Serde(error.to_string()))?;
    let transaction = conn
        .transaction()
        .await
        .map_err(|error| EnvError::StorageWriteError(error.to_string()))?;
    transaction
        .execute(
            "UPDATE profile_core_storage SET value = ? WHERE profile_id = ? AND key = ?",
            (redacted.clone(), profile_id, PROFILE_STORAGE_KEY),
        )
        .await
        .map_err(|error| EnvError::StorageWriteError(error.to_string()))?;
    transaction
        .execute(
            "UPDATE core_storage SET value = ? WHERE key = ?",
            (redacted, PROFILE_STORAGE_KEY),
        )
        .await
        .map_err(|error| EnvError::StorageWriteError(error.to_string()))?;
    transaction
        .commit()
        .await
        .map_err(|error| EnvError::StorageWriteError(error.to_string()))?;
    Ok(())
}

async fn rehydrate_profile_from_vault(
    conn: &mut CoreDbConnection,
    profile_id: &str,
    raw: &mut serde_json::Value,
) -> Result<(), EnvError> {
    let is_sentinel = profile_auth_key(raw)
        .and_then(|key| key.as_str())
        .is_some_and(|value| value == AUTH_VAULT_SENTINEL);
    if profile_auth_key(raw).is_none() {
        return Ok(());
    }
    let reference = vault_reference(profile_id)?;
    if is_sentinel {
        let secret = match credential_store().get(&reference).await {
            Ok(secret) => secret,
            Err(credential_store::CredentialError::Missing) => {
                // The vault entry was removed outside the app (or on another
                // machine). Do not fail the whole profile load; normalize the
                // stored profile to a signed-out state and clear the stale
                // sentinel reference.
                tracing::warn!(
                    profile = %profile_id,
                    "Stored Stremio session is missing from the OS credential vault; continuing signed out"
                );
                if let Some(object) = raw.as_object_mut() {
                    object.insert("auth".to_owned(), serde_json::Value::Null);
                }
                persist_profile_row(conn, profile_id, raw).await?;
                return Ok(());
            }
            Err(error) => {
                return Err(credential_error("read profile credential", error));
            }
        };
        if let Some(key) = profile_auth_key(raw) {
            *key = serde_json::from_slice(secret.expose())
                .map_err(|error| EnvError::Serde(error.to_string()))?;
        }
        return Ok(());
    }

    // One-time plaintext migration: write the native vault first, then replace
    // the SQLite value within a transaction before returning hydrated data.
    let plaintext = match profile_auth_key(raw) {
        Some(key) => key.clone(),
        None => return Ok(()),
    };
    let secret =
        serde_json::to_vec(&plaintext).map_err(|error| EnvError::Serde(error.to_string()))?;
    credential_store()
        .put(
            &reference,
            credential_store::SecretKind::StremioAuth,
            credential_store::SecretValue::new(secret),
        )
        .await
        .map_err(|error| credential_error("migrate profile credential", error))?;
    if let Some(key) = profile_auth_key(raw) {
        *key = serde_json::Value::String(AUTH_VAULT_SENTINEL.to_owned());
    }
    persist_profile_row(conn, profile_id, raw).await?;
    if let Some(key) = profile_auth_key(raw) {
        *key = plaintext;
    }
    Ok(())
}

#[cfg(feature = "in-process")]
fn cached_router_for_generation(
    cache: &std::sync::Mutex<Option<(u64, axum::Router)>>,
    generation: u64,
    build: impl FnOnce() -> Result<axum::Router, EnvError>,
) -> Result<axum::Router, EnvError> {
    let mut guard = cache
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    if let Some((cached_generation, router)) = guard.as_ref()
        && *cached_generation == generation
    {
        return Ok(router.clone());
    }
    let router = build()?;
    *guard = Some((generation, router.clone()));
    Ok(router)
}

#[cfg(feature = "in-process")]
fn in_process_router() -> Result<axum::Router, EnvError> {
    // Rebuild when the server state/security generation changes instead of
    // pinning the first router forever in a `OnceLock`.
    for _ in 0..3 {
        let generation = stream_server::state_generation();
        match cached_router_for_generation(&IN_PROCESS_ROUTER, generation, || {
            let app_state = {
                let guard = stream_server::GLOBAL_STATE.read().map_err(|e| {
                    EnvError::Other(format!("Failed to read GLOBAL_STATE lock: {e}"))
                })?;
                guard.clone().ok_or_else(|| {
                    EnvError::Other("stream-server AppState is not initialized".to_owned())
                })?
            };
            Ok(stream_server::build_router(app_state))
        }) {
            Ok(router) if stream_server::state_generation() == generation => return Ok(router),
            Err(error) if stream_server::state_generation() == generation => return Err(error),
            _ => continue,
        }
    }
    Err(EnvError::Other(
        "stream-server state kept changing while building the in-process router".to_owned(),
    ))
}

/// Returned when a database is installed after core storage has already
/// initialized its database handle.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct DatabaseAlreadyInstalled;

impl std::fmt::Display for DatabaseAlreadyInstalled {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("core database is already installed")
    }
}

impl std::error::Error for DatabaseAlreadyInstalled {}

/// Shares the application's Turso database and its internal connection pool
/// with the Stremio core storage environment.
pub fn install_database(database: turso::Database) -> Result<(), DatabaseAlreadyInstalled> {
    DB.set(RwLock::new(Some(database)))
        .map_err(|_| DatabaseAlreadyInstalled)
}

/// Reinstalls the shared database handle after an explicit
/// [`shutdown_database`] drain, allowing the session to continue after a
/// recoverable shutdown cycle (for example, a restore that failed before the
/// on-disk swap). Unlike [`install_database`], this replaces any retained
/// slot and clears the shutdown gate.
pub fn reactivate_database(database: turso::Database) {
    if let Some(slot) = DB.get() {
        *slot
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(database);
    } else {
        let _ = DB.set(RwLock::new(Some(database)));
    }
    CORE_DB_SHUTTING_DOWN.store(false, Ordering::Release);
}

pub(crate) async fn get_db_conn() -> Result<CoreDbConnection, EnvError> {
    if CORE_DB_SHUTTING_DOWN.load(Ordering::Acquire) {
        return Err(EnvError::Other(
            "application database is shutting down".to_owned(),
        ));
    }
    // Bound concurrent core connections: each connection carries its own page
    // cache, and catalog/meta bursts can otherwise open an unbounded number of
    // short-lived connections. Sharing one Turso connection is not an option
    // because concurrent use of the same connection is forbidden; a small
    // semaphore keeps connections independent while bounding memory/WAL
    // contention, and shutdown drains the slots before checkpointing.
    let semaphore = CORE_DB_SEMAPHORE
        .get_or_init(|| Arc::new(Semaphore::new(CORE_DB_SLOTS)))
        .clone();
    let permit = loop {
        if CORE_DB_SHUTTING_DOWN.load(Ordering::Acquire) {
            return Err(EnvError::Other(
                "application database is shutting down".to_owned(),
            ));
        }
        match tokio::time::timeout(
            std::time::Duration::from_millis(50),
            semaphore.clone().acquire_owned(),
        )
        .await
        {
            Ok(Ok(permit)) => break permit,
            Ok(Err(_)) => {
                return Err(EnvError::Other(
                    "application database is shutting down".to_owned(),
                ));
            }
            Err(_) => continue,
        }
    };
    if CORE_DB_SHUTTING_DOWN.load(Ordering::Acquire) {
        return Err(EnvError::Other(
            "application database is shutting down".to_owned(),
        ));
    }
    let db = DB.get().and_then(read_database_slot).ok_or_else(|| {
        EnvError::Other(
            "application database must be installed before core storage is used".to_owned(),
        )
    })?;
    let conn = db.connect().map_err(|e| EnvError::Other(e.to_string()))?;
    conn.execute_batch(
        "PRAGMA foreign_keys = ON;
         PRAGMA synchronous = NORMAL;
         PRAGMA temp_store = MEMORY;
         PRAGMA cache_size = -2000;
         PRAGMA busy_timeout = 5000;",
    )
    .await
    .map_err(|e| EnvError::Other(e.to_string()))?;
    Ok(CoreDbConnection {
        conn,
        _permit: permit,
    })
}

fn read_database_slot<T: Clone>(slot: &RwLock<Option<T>>) -> Option<T> {
    slot.read()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .clone()
}

/// Prevents new core-storage database work, drains in-flight connections, and
/// releases the retained database handle before the app checkpoints WAL.
pub async fn shutdown_database() {
    CORE_DB_SHUTTING_DOWN.store(true, Ordering::Release);
    // Wait briefly for all bounded connection slots to return. New callers
    // are already rejected by the atomic flag above, and waiting callers poll
    // the flag every 50ms, so this drain converges quickly.
    let drained = if let Some(semaphore) = CORE_DB_SEMAPHORE.get() {
        tokio::time::timeout(
            std::time::Duration::from_secs(3),
            semaphore.clone().acquire_many_owned(CORE_DB_SLOTS as u32),
        )
        .await
        .ok()
        .and_then(Result::ok)
    } else {
        None
    };
    let Some(database) = DB.get() else {
        drop(drained);
        return;
    };
    let taken = match database.try_write() {
        Ok(mut slot) => slot.take(),
        Err(std::sync::TryLockError::Poisoned(poisoned)) => poisoned.into_inner().take(),
        Err(std::sync::TryLockError::WouldBlock) => None,
    };
    // Drop the handle outside the write guard, then release drained slots.
    drop(taken);
    drop(drained);
}

/// Runs bounded age/LRU maintenance for the shared HTTP response cache.
pub async fn maintain_http_cache() -> Result<(), EnvError> {
    http_cache::maintain().await.map_err(EnvError::Other)
}

/// Fetches JSON directly from an add-on URL while bypassing the persistent
/// HTTP cache. Used by the add-on update checker so a recently cached manifest
/// cannot hide a newer published version.
pub async fn fetch_json_uncached<OUT>(url_str: &str) -> Result<OUT, EnvError>
where
    for<'de> OUT: Deserialize<'de>,
{
    const MAX_BODY_BYTES: usize = 8 * 1024 * 1024;
    const MAX_RETRIES: usize = 2;
    const RETRY_BASE_DELAY_MS: u64 = 250;

    let client = if is_loopback_url(url_str) {
        get_loopback_http_client()
    } else {
        get_http_client()
    };
    let log_url = sanitized_url_for_log(url_str);
    let mut retries = 0;
    loop {
        let started = std::time::Instant::now();
        let sent = client
            .get(url_str)
            .header(reqwest::header::CACHE_CONTROL, "no-cache")
            .header(reqwest::header::PRAGMA, "no-cache")
            .send()
            .await;
        let mut response = match sent {
            Ok(response) => response,
            Err(error) => {
                let error = error.without_url();
                addon_health::record_addon_outcome(
                    url_str,
                    None,
                    started.elapsed().as_millis() as u64,
                );
                if retries < MAX_RETRIES {
                    retries += 1;
                    tracing::debug!(
                        url = %log_url,
                        retry = retries,
                        error = %error,
                        "uncached fetch failed; retrying"
                    );
                    tokio::time::sleep(std::time::Duration::from_millis(
                        RETRY_BASE_DELAY_MS * (1_u64 << (retries - 1).min(2)),
                    ))
                    .await;
                    continue;
                }
                tracing::debug!(url = %log_url, error = %error, "uncached fetch failed");
                return Err(EnvError::Fetch(error.to_string()));
            }
        };
        let elapsed = started.elapsed().as_millis();
        let status = response.status();
        addon_health::record_addon_outcome(url_str, Some(status.as_u16()), elapsed as u64);
        if status.is_success() {
            if response
                .content_length()
                .is_some_and(|length| length > MAX_BODY_BYTES as u64)
            {
                return Err(EnvError::Fetch(
                    "HTTP response exceeded maximum allowed size".to_owned(),
                ));
            }
            let mut body = Vec::new();
            while let Some(chunk) = response.chunk().await.map_err(|error| {
                let error = error.without_url();
                tracing::debug!(url = %log_url, error = %error, "uncached response read failed");
                EnvError::Fetch(error.to_string())
            })? {
                if body.len().saturating_add(chunk.len()) > MAX_BODY_BYTES {
                    return Err(EnvError::Fetch(
                        "HTTP response exceeded maximum allowed size".to_owned(),
                    ));
                }
                body.extend_from_slice(&chunk);
            }
            return serde_json::from_slice::<OUT>(&body).map_err(|error| {
                tracing::debug!(url = %log_url, error = %error, "uncached JSON decode failed");
                EnvError::Serde(error.to_string())
            });
        }
        if http_cache::is_transient_http_status(status.as_u16()) && retries < MAX_RETRIES {
            retries += 1;
            tracing::debug!(
                url = %log_url,
                status = %status,
                retry = retries,
                "uncached fetch returned a transient status; retrying"
            );
            tokio::time::sleep(std::time::Duration::from_millis(
                RETRY_BASE_DELAY_MS * (1_u64 << (retries - 1).min(2)),
            ))
            .await;
            continue;
        }
        return Err(EnvError::Fetch(http_cache::http_status_message(
            status.as_u16(),
        )));
    }
}

impl Env for DesktopEnv {
    fn fetch<IN, OUT>(request: Request<IN>) -> TryEnvFuture<OUT>
    where
        IN: Serialize + Send + 'static,
        for<'de> OUT: Deserialize<'de> + Send + 'static,
    {
        let uri = request.uri().clone();
        let is_local = uri.host() == Some("127.0.0.1") || uri.host() == Some("localhost");

        if is_local && cfg!(feature = "in-process") {
            Self::fetch_in_process(request).boxed()
        } else {
            Self::fetch_http(request).boxed()
        }
    }

    fn get_storage<T: for<'de> Deserialize<'de> + Send + 'static>(
        key: &str,
    ) -> TryEnvFuture<Option<T>> {
        let key = key.to_owned();
        // Bind the profile scope at call creation time, not when the future is
        // first polled: an in-flight operation from the previous profile must
        // never read the newly selected profile's storage after a switch.
        let profile_id = active_profile_scope();
        async move {
            let mut conn = get_db_conn().await?;
            let mut rows = conn
                .query(
                    "SELECT value FROM profile_core_storage WHERE profile_id = ? AND key = ?",
                    (profile_id.as_str(), key.as_str()),
                )
                .await
                .map_err(|e| EnvError::StorageReadError(e.to_string()))?;

            let value_str = if let Some(row) = rows
                .next()
                .await
                .map_err(|e| EnvError::StorageReadError(e.to_string()))?
            {
                Some(
                    row.get::<String>(0)
                        .map_err(|e| EnvError::StorageReadError(e.to_string()))?,
                )
            } else {
                None
            };
            drop(rows);
            let Some(value_str) = value_str else {
                return Ok(None);
            };
            let mut json: serde_json::Value = serde_json::from_str(&value_str)
                .map_err(|error| EnvError::Serde(error.to_string()))?;
            if key == PROFILE_STORAGE_KEY {
                rehydrate_profile_from_vault(&mut conn, &profile_id, &mut json).await?;
            }
            serde_json::from_value(json)
                .map(Some)
                .map_err(|error| EnvError::Serde(error.to_string()))
        }
        .boxed()
    }

    fn set_storage<T: Serialize>(key: &str, value: Option<&T>) -> TryEnvFuture<()> {
        let key = key.to_owned();
        let value_json = match value {
            Some(v) => match serde_json::to_value(v) {
                Ok(value) => Some(value),
                Err(e) => return future::ready(Err(EnvError::Serde(e.to_string()))).boxed(),
            },
            None => None,
        };
        // Capture the profile scope now so an operation queued by the old
        // profile can never write into the newly selected profile's storage.
        let profile_id = active_profile_scope();
        async move {
            let conn = get_db_conn().await?;
            if key == PROFILE_STORAGE_KEY && value_json.is_none() {
                let reference = vault_reference(&profile_id)?;
                credential_store()
                    .delete(&reference)
                    .await
                    .map_err(|error| credential_error("delete profile credential", error))?;
            }
            if let Some(mut value) = value_json {
                if key == PROFILE_STORAGE_KEY {
                    prepare_profile_for_storage(&profile_id, &mut value).await?;
                }
                let val = serde_json::to_string(&value)
                    .map_err(|error| EnvError::Serde(error.to_string()))?;
                conn.execute(
                    "INSERT INTO profile_core_storage (profile_id, key, value) VALUES (?, ?, ?)
                     ON CONFLICT(profile_id, key) DO UPDATE SET value = excluded.value",
                    (profile_id, key, val),
                )
                .await
                .map_err(|e| EnvError::StorageWriteError(e.to_string()))?;
            } else {
                conn.execute(
                    "DELETE FROM profile_core_storage WHERE profile_id = ? AND key = ?",
                    (profile_id, key),
                )
                .await
                .map_err(|e| EnvError::StorageWriteError(e.to_string()))?;
            }
            Ok(())
        }
        .boxed()
    }

    fn exec_concurrent<F: Future<Output = ()> + Send + 'static>(future: F) {
        spawn_on_runtime(future);
    }

    fn exec_sequential<F: Future<Output = ()> + Send + 'static>(future: F) {
        let future: SequentialFuture = Box::pin(future);
        match sequential_executor() {
            Some(sender) => {
                if let Err(future) = submit_sequential(sender, future) {
                    tracing::error!(
                        "sequential core executor stopped; scheduling the pending effect directly"
                    );
                    spawn_on_runtime(future);
                }
            }
            None => {
                tracing::error!(
                    "cannot schedule sequential core future because no Tokio runtime is registered"
                );
            }
        }
    }

    fn now() -> DateTime<Utc> {
        Utc::now()
    }

    fn flush_analytics() -> EnvFuture<'static, ()> {
        future::ready(()).boxed()
    }

    fn analytics_context(
        _ctx: &Ctx,
        _streaming_server: &StreamingServer,
        _path: &str,
    ) -> serde_json::Value {
        serde_json::Value::Null
    }

    #[cfg(debug_assertions)]
    fn log(message: String) {
        tracing::info!("{}", message);
    }
}

#[cfg(test)]
mod tests {
    #[cfg(feature = "in-process")]
    use super::cached_router_for_generation;
    use super::{
        SequentialFuture, fetch_json_uncached, run_sequential, sanitized_url_for_log,
        submit_sequential,
    };
    use std::{
        sync::{Arc, Mutex, mpsc},
        time::Duration,
    };

    #[cfg(feature = "in-process")]
    #[tokio::test]
    async fn cached_in_process_router_rebuilds_when_generation_changes() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        use tower::ServiceExt;

        fn router(body: &'static str) -> axum::Router {
            axum::Router::new().route("/", axum::routing::get(move || async move { body }))
        }

        async fn body_of(router: axum::Router) -> String {
            let request = axum::http::Request::builder()
                .uri("/")
                .body(axum::body::Body::empty())
                .expect("request");
            let response = router.oneshot(request).await.expect("response");
            let bytes = axum::body::to_bytes(response.into_body(), 1024)
                .await
                .expect("body");
            String::from_utf8(bytes.to_vec()).expect("utf8")
        }

        let cache = Mutex::new(None);
        let builds = AtomicUsize::new(0);

        let first = cached_router_for_generation(&cache, 1, || {
            builds.fetch_add(1, Ordering::SeqCst);
            Ok(router("one"))
        })
        .expect("first router");
        assert_eq!(body_of(first).await, "one");

        let cached = cached_router_for_generation(&cache, 1, || {
            builds.fetch_add(1, Ordering::SeqCst);
            Ok(router("unexpected"))
        })
        .expect("cached router");
        assert_eq!(body_of(cached).await, "one");
        assert_eq!(builds.load(Ordering::SeqCst), 1);

        let rebuilt = cached_router_for_generation(&cache, 2, || {
            builds.fetch_add(1, Ordering::SeqCst);
            Ok(router("two"))
        })
        .expect("rebuilt router");
        assert_eq!(body_of(rebuilt).await, "two");
        assert_eq!(builds.load(Ordering::SeqCst), 2);
    }

    #[tokio::test]
    async fn sequential_executor_awaits_each_effect_in_submission_order() {
        let (sender, receiver) = mpsc::sync_channel::<SequentialFuture>(2);
        let order = Arc::new(Mutex::new(Vec::new()));
        let handle = tokio::runtime::Handle::current();
        let worker = std::thread::spawn(move || run_sequential(&handle, receiver));

        let first_order = order.clone();
        assert!(
            sender
                .send(Box::pin(async move {
                    tokio::task::yield_now().await;
                    first_order.lock().unwrap().push(1);
                }))
                .is_ok()
        );
        let second_order = order.clone();
        assert!(
            sender
                .send(Box::pin(async move {
                    second_order.lock().unwrap().push(2);
                }))
                .is_ok()
        );
        drop(sender);

        worker.join().unwrap();
        assert_eq!(*order.lock().unwrap(), vec![1, 2]);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn bounded_executor_blocks_the_third_producer_without_dropping_work() {
        let (sender, receiver) = mpsc::sync_channel::<SequentialFuture>(1);
        let handle = tokio::runtime::Handle::current();
        let worker = std::thread::spawn(move || run_sequential(&handle, receiver));
        let (started_sender, started_receiver) = mpsc::sync_channel(0);
        let (release_sender, release_receiver) = tokio::sync::oneshot::channel();
        assert!(
            sender
                .send(Box::pin(async move {
                    started_sender.send(()).expect("started receiver");
                    release_receiver.await.expect("release");
                }))
                .is_ok()
        );
        started_receiver
            .recv_timeout(Duration::from_secs(1))
            .expect("first effect started");
        assert!(sender.send(Box::pin(async {})).is_ok());

        let third_sender = sender.clone();
        let (submitted_sender, submitted_receiver) = mpsc::sync_channel(0);
        let producer = std::thread::spawn(move || {
            assert!(submit_sequential(&third_sender, Box::pin(async {})).is_ok());
            submitted_sender.send(()).expect("submission receiver");
        });

        assert!(
            submitted_receiver
                .recv_timeout(Duration::from_millis(50))
                .is_err()
        );
        release_sender.send(()).expect("release worker");
        submitted_receiver
            .recv_timeout(Duration::from_secs(1))
            .expect("producer unblocked");
        producer.join().expect("producer");
        drop(sender);
        worker.join().expect("worker");
    }

    #[tokio::test]
    async fn stopped_worker_returns_the_effect_for_direct_runtime_fallback() {
        let (sender, receiver) = mpsc::sync_channel::<SequentialFuture>(1);
        drop(receiver);
        let ran = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let ran_in_future = ran.clone();
        let future = submit_sequential(
            &sender,
            Box::pin(async move {
                ran_in_future.store(true, std::sync::atomic::Ordering::SeqCst);
            }),
        )
        .expect_err("disconnected worker");

        future.await;
        assert!(ran.load(std::sync::atomic::Ordering::SeqCst));
    }

    #[tokio::test]
    async fn uncached_manifest_fetch_retries_transient_http_status() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind test server");
        let address = listener.local_addr().expect("test server address");
        let server = tokio::spawn(async move {
            for attempt in 0..2 {
                let (mut stream, _) = listener.accept().await.expect("accept request");
                let mut request = [0_u8; 1024];
                let _ = stream.read(&mut request).await.expect("read request");
                let response = if attempt == 0 {
                    "HTTP/1.1 503 Service Unavailable\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                } else {
                    "HTTP/1.1 200 OK\r\nContent-Length: 11\r\nConnection: close\r\n\r\n{\"ok\":true}"
                };
                stream
                    .write_all(response.as_bytes())
                    .await
                    .expect("write response");
            }
        });

        let value: serde_json::Value =
            fetch_json_uncached(&format!("http://{address}/manifest.json"))
                .await
                .expect("transient failure is retried");
        server.await.expect("test server");
        assert_eq!(value, serde_json::json!({"ok": true}));
    }

    #[test]
    fn logged_urls_hide_credentials_paths_and_queries() {
        let logged = sanitized_url_for_log(
            "https://user:secret@example.com/addon/token/manifest.json?auth=private",
        );

        assert_eq!(logged, "https://example.com/<redacted>");
        assert!(!logged.contains("secret") && !logged.contains("private"));
    }

    #[test]
    fn invalid_logged_urls_do_not_echo_input() {
        assert_eq!(
            sanitized_url_for_log("definitely not a URL"),
            "<invalid-url>"
        );
    }
}
