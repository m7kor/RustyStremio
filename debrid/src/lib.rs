use std::{
    sync::{Arc, LazyLock},
    time::Duration,
};

use async_trait::async_trait;
use credential_store::{CredentialError, CredentialRef, CredentialStore};
use moka::future::Cache;
use reqwest::{Client, Method, RequestBuilder, StatusCode};
use serde::{Deserialize, Serialize};
use tokio::sync::Semaphore;

const REQUEST_TIMEOUT: Duration = Duration::from_secs(4);
const CACHE_TTL: Duration = Duration::from_secs(5 * 60);
const CACHE_CAPACITY: u64 = 4_096;
const MAX_IDLE_CONNECTIONS_PER_HOST: usize = 2;
const IDLE_POOL_TIMEOUT: Duration = Duration::from_secs(30);

static HTTP_CLIENT: LazyLock<Result<Client, DebridError>> = LazyLock::new(|| {
    Client::builder()
        .timeout(REQUEST_TIMEOUT)
        .pool_max_idle_per_host(MAX_IDLE_CONNECTIONS_PER_HOST)
        .pool_idle_timeout(IDLE_POOL_TIMEOUT)
        .user_agent("Stremio-Native/1")
        .build()
        .map_err(|_| DebridError::Unavailable)
});
static REQUEST_PERMITS: LazyLock<Semaphore> = LazyLock::new(|| Semaphore::new(4));
static AVAILABILITY_CACHE: LazyLock<Cache<AvailabilityCacheKey, DebridAvailability>> =
    LazyLock::new(|| {
        Cache::builder()
            .max_capacity(CACHE_CAPACITY)
            .time_to_live(CACHE_TTL)
            .build()
    });

#[derive(Clone, Debug, Eq, Hash, PartialEq)]
struct AvailabilityCacheKey {
    provider: ProviderKind,
    credential_ref: CredentialRef,
    hash: String,
}

/// Invalidates all cached debrid availability annotations.
///
/// Call this after credentials are changed or their owning profile is deleted.
pub fn invalidate_availability_cache() {
    AVAILABILITY_CACHE.invalidate_all();
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, Hash, PartialEq, Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum ProviderKind {
    RealDebrid,
    AllDebrid,
    Premiumize,
    DebridLink,
    TorBox,
}

impl ProviderKind {
    pub const ALL: [Self; 5] = [
        Self::RealDebrid,
        Self::AllDebrid,
        Self::Premiumize,
        Self::DebridLink,
        Self::TorBox,
    ];

    pub const fn display_name(self) -> &'static str {
        match self {
            Self::RealDebrid => "Real-Debrid",
            Self::AllDebrid => "AllDebrid",
            Self::Premiumize => "Premiumize",
            Self::DebridLink => "Debrid-Link",
            Self::TorBox => "TorBox",
        }
    }

    const fn base_url(self) -> &'static str {
        match self {
            Self::RealDebrid => "https://api.real-debrid.com/rest/1.0",
            Self::AllDebrid => "https://api.alldebrid.com/v4",
            Self::Premiumize => "https://www.premiumize.me/api",
            Self::DebridLink => "https://debrid-link.com/api/v2",
            Self::TorBox => "https://api.torbox.app/v1/api",
        }
    }
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum DebridAvailability {
    Cached,
    Uncached,
    Unknown,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct AccountStatus {
    pub username: Option<String>,
    pub premium: bool,
    pub expires_at: Option<i64>,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct ResolvedLink {
    pub url: String,
    pub filename: Option<String>,
    pub size_bytes: Option<u64>,
}

#[derive(Clone, Debug, Eq, PartialEq, thiserror::Error)]
pub enum DebridError {
    #[error("credential vault operation failed: {0}")]
    Credential(#[from] CredentialError),
    #[error("provider request timed out")]
    Timeout,
    #[error("provider rejected the credential")]
    Unauthorized,
    #[error("provider is temporarily unavailable")]
    Unavailable,
    #[error("provider returned an invalid response")]
    InvalidResponse,
    #[error("source is not instantly cached by this provider")]
    NotCached,
    #[error("source cannot be resolved by this provider")]
    Unsupported,
}

#[async_trait]
pub trait DebridProvider: Send + Sync {
    fn kind(&self) -> ProviderKind;
    async fn account_status(&self) -> Result<AccountStatus, DebridError>;
    async fn availability(&self, hash: &str) -> Result<DebridAvailability, DebridError>;
    async fn resolve(&self, source: &str) -> Result<ResolvedLink, DebridError>;
    async fn resolve_torrent(
        &self,
        magnet: &str,
        _file_idx: Option<usize>,
    ) -> Result<ResolvedLink, DebridError> {
        self.resolve(magnet).await
    }
}

#[derive(Clone)]
pub struct HttpDebridProvider {
    kind: ProviderKind,
    credential_ref: CredentialRef,
    credentials: Arc<dyn CredentialStore>,
    client: Client,
}

impl HttpDebridProvider {
    pub fn new(
        kind: ProviderKind,
        credential_ref: CredentialRef,
        credentials: Arc<dyn CredentialStore>,
    ) -> Result<Self, DebridError> {
        let client = HTTP_CLIENT.as_ref().map_err(Clone::clone)?.clone();
        Ok(Self {
            kind,
            credential_ref,
            credentials,
            client,
        })
    }

    async fn token(&self) -> Result<String, DebridError> {
        let secret = self.credentials.get(&self.credential_ref).await?;
        String::from_utf8(secret.expose().to_vec()).map_err(|_| DebridError::InvalidResponse)
    }

    async fn send(&self, request: RequestBuilder) -> Result<serde_json::Value, DebridError> {
        let _permit = REQUEST_PERMITS
            .acquire()
            .await
            .map_err(|_| DebridError::Unavailable)?;
        let response = tokio::time::timeout(REQUEST_TIMEOUT, request.send())
            .await
            .map_err(|_| DebridError::Timeout)?
            .map_err(map_transport_error)?;
        match response.status() {
            StatusCode::UNAUTHORIZED | StatusCode::FORBIDDEN => Err(DebridError::Unauthorized),
            status if status.is_server_error() || status == StatusCode::TOO_MANY_REQUESTS => {
                Err(DebridError::Unavailable)
            }
            status if !status.is_success() => Err(DebridError::InvalidResponse),
            _ => {
                const MAX_RESPONSE_BYTES: usize = 4 * 1024 * 1024;
                let mut body = Vec::new();
                let mut response = response;
                while let Some(chunk) = response.chunk().await.map_err(map_transport_error)? {
                    if body.len().saturating_add(chunk.len()) > MAX_RESPONSE_BYTES {
                        return Err(DebridError::InvalidResponse);
                    }
                    body.extend_from_slice(&chunk);
                }
                serde_json::from_slice(&body).map_err(|_| DebridError::InvalidResponse)
            }
        }
    }

    fn authorized_request(&self, method: Method, path: &str, token: &str) -> RequestBuilder {
        self.client
            .request(method, format!("{}{path}", self.kind.base_url()))
            .bearer_auth(token)
    }
}

#[async_trait]
impl DebridProvider for HttpDebridProvider {
    fn kind(&self) -> ProviderKind {
        self.kind
    }

    async fn account_status(&self) -> Result<AccountStatus, DebridError> {
        let token = self.token().await?;
        let path = match self.kind {
            ProviderKind::RealDebrid => "/user",
            ProviderKind::AllDebrid => "/user",
            ProviderKind::Premiumize => "/account/info",
            ProviderKind::DebridLink => "/account/infos",
            ProviderKind::TorBox => "/user/me",
        };
        let value = self
            .send(self.authorized_request(Method::GET, path, &token))
            .await?;
        Ok(normalize_account(&value))
    }

    async fn availability(&self, hash: &str) -> Result<DebridAvailability, DebridError> {
        let hash = normalized_hash(hash)?;
        // Real-Debrid removed `/torrents/instantAvailability/{hash}`; avoid a
        // guaranteed failing HTTP call and let `resolve_torrent` check directly.
        if self.kind == ProviderKind::RealDebrid {
            return Ok(DebridAvailability::Unknown);
        }
        let key = AvailabilityCacheKey {
            provider: self.kind,
            credential_ref: self.credential_ref.clone(),
            hash: hash.clone(),
        };
        AVAILABILITY_CACHE
            .try_get_with(key, async {
                let token = self.token().await?;
                let request = match self.kind {
                    ProviderKind::RealDebrid => unreachable!("handled above"),
                    ProviderKind::AllDebrid => self
                        .authorized_request(Method::GET, "/magnet/instant", &token)
                        .query(&[("agent", "StremioNative"), ("magnets[]", hash.as_str())]),
                    ProviderKind::Premiumize => self
                        .authorized_request(Method::GET, "/cache/check", &token)
                        .query(&[("items[]", hash.as_str())]),
                    ProviderKind::DebridLink => self
                        .authorized_request(Method::POST, "/seedbox/cached", &token)
                        .form(&[("url", format!("magnet:?xt=urn:btih:{hash}"))]),
                    ProviderKind::TorBox => self
                        .authorized_request(Method::GET, "/torrents/checkcached", &token)
                        .query(&[("hash", hash.as_str())]),
                };
                match self.send(request).await {
                    Ok(value) => Ok::<DebridAvailability, DebridError>(parse_availability(
                        self.kind, &hash, &value,
                    )),
                    // AllDebrid deprecated/restricted `/magnet/instant` for many keys.
                    Err(DebridError::InvalidResponse | DebridError::Unavailable)
                        if self.kind == ProviderKind::AllDebrid =>
                    {
                        Ok(DebridAvailability::Unknown)
                    }
                    Err(error) => Err(error),
                }
            })
            .await
            .map_err(|error| (*error).clone())
    }

    async fn resolve(&self, source: &str) -> Result<ResolvedLink, DebridError> {
        if source.trim().is_empty() {
            return Err(DebridError::Unsupported);
        }
        if source
            .trim_start()
            .to_ascii_lowercase()
            .starts_with("magnet:")
        {
            return self.resolve_torrent(source, None).await;
        }
        let token = self.token().await?;
        let (path, field) = match self.kind {
            ProviderKind::RealDebrid => ("/unrestrict/link", "link"),
            ProviderKind::AllDebrid => ("/link/unlock", "link"),
            ProviderKind::Premiumize => ("/transfer/directdl", "src"),
            ProviderKind::DebridLink => ("/downloader/add", "url"),
            ProviderKind::TorBox => return Err(DebridError::Unsupported),
        };
        let value = self
            .send(
                self.authorized_request(Method::POST, path, &token)
                    .form(&[(field, source)]),
            )
            .await?;
        parse_resolved_link(&value).ok_or(DebridError::InvalidResponse)
    }

    async fn resolve_torrent(
        &self,
        magnet: &str,
        file_idx: Option<usize>,
    ) -> Result<ResolvedLink, DebridError> {
        if magnet.trim().is_empty() {
            return Err(DebridError::Unsupported);
        }
        let token = self.token().await?;
        match self.kind {
            ProviderKind::RealDebrid => {
                self.resolve_real_debrid_magnet(&token, magnet, file_idx)
                    .await
            }
            ProviderKind::Premiumize => {
                let value = self
                    .send(
                        self.authorized_request(Method::POST, "/transfer/directdl", &token)
                            .form(&[("src", magnet)]),
                    )
                    .await?;
                parse_premiumize_directdl(&value, file_idx)
                    .or_else(|| parse_resolved_link(&value))
                    .ok_or(DebridError::NotCached)
            }
            ProviderKind::AllDebrid => {
                self.resolve_all_debrid_magnet(&token, magnet, file_idx)
                    .await
            }
            ProviderKind::TorBox => self.resolve_torbox_magnet(&token, magnet, file_idx).await,
            ProviderKind::DebridLink => {
                let value = self
                    .send(
                        self.authorized_request(Method::POST, "/downloader/add", &token)
                            .form(&[("url", magnet)]),
                    )
                    .await?;
                parse_resolved_link(&value).ok_or(DebridError::InvalidResponse)
            }
        }
    }
}

impl HttpDebridProvider {
    async fn resolve_real_debrid_magnet(
        &self,
        token: &str,
        magnet: &str,
        file_idx: Option<usize>,
    ) -> Result<ResolvedLink, DebridError> {
        let added = self
            .send(
                self.authorized_request(Method::POST, "/torrents/addMagnet", token)
                    .form(&[("magnet", magnet)]),
            )
            .await?;
        let torrent_id = added
            .get("id")
            .and_then(serde_json::Value::as_str)
            .filter(|id| !id.is_empty())
            .ok_or(DebridError::InvalidResponse)?;
        let info = self
            .send(self.authorized_request(
                Method::GET,
                &format!("/torrents/info/{torrent_id}"),
                token,
            ))
            .await?;
        let selected_file_id = select_real_debrid_file(&info, file_idx);
        let files_param = selected_file_id
            .map(|id| id.to_string())
            .unwrap_or_else(|| "all".to_owned());
        self.send_empty_ok(
            self.authorized_request(
                Method::POST,
                &format!("/torrents/selectFiles/{torrent_id}"),
                token,
            )
            .form(&[("files", files_param.as_str())]),
        )
        .await?;
        let updated = self
            .send(self.authorized_request(
                Method::GET,
                &format!("/torrents/info/{torrent_id}"),
                token,
            ))
            .await?;
        let status = updated
            .get("status")
            .and_then(serde_json::Value::as_str)
            .unwrap_or_default();
        let link = updated
            .get("links")
            .and_then(serde_json::Value::as_array)
            .and_then(|links| links.first())
            .and_then(serde_json::Value::as_str);
        if status != "downloaded" || link.is_none() {
            // Best-effort cleanup so uncached magnets don't clutter the user's queue.
            let _ = self
                .client
                .delete(format!(
                    "{}/torrents/delete/{torrent_id}",
                    self.kind.base_url()
                ))
                .bearer_auth(token)
                .send()
                .await;
            return Err(DebridError::NotCached);
        }
        let unrestricted = self
            .send(
                self.authorized_request(Method::POST, "/unrestrict/link", token)
                    .form(&[("link", link.unwrap_or_default())]),
            )
            .await?;
        parse_resolved_link(&unrestricted).ok_or(DebridError::InvalidResponse)
    }

    async fn resolve_all_debrid_magnet(
        &self,
        token: &str,
        magnet: &str,
        file_idx: Option<usize>,
    ) -> Result<ResolvedLink, DebridError> {
        let uploaded = self
            .send(
                self.authorized_request(Method::POST, "/magnet/upload", token)
                    .query(&[("agent", "StremioNative")])
                    .form(&[("magnets[]", magnet)]),
            )
            .await?;
        let magnet_entry = uploaded
            .pointer("/data/magnets/0")
            .ok_or(DebridError::InvalidResponse)?;
        let ready = magnet_entry
            .get("ready")
            .and_then(serde_json::Value::as_bool)
            .unwrap_or(false);
        let magnet_id = magnet_entry
            .get("id")
            .and_then(serde_json::Value::as_u64)
            .ok_or(DebridError::InvalidResponse)?;
        if !ready {
            let _ = self
                .client
                .post(format!("{}/magnet/delete", self.kind.base_url()))
                .bearer_auth(token)
                .query(&[("agent", "StremioNative")])
                .form(&[("id", magnet_id.to_string())])
                .send()
                .await;
            return Err(DebridError::NotCached);
        }
        let status = self
            .send(
                self.authorized_request(Method::GET, "/magnet/status", token)
                    .query(&[("agent", "StremioNative"), ("id", &magnet_id.to_string())]),
            )
            .await?;
        let link = select_all_debrid_link(&status, file_idx).ok_or(DebridError::NotCached)?;
        let unlocked = self
            .send(
                self.authorized_request(Method::POST, "/link/unlock", token)
                    .query(&[("agent", "StremioNative")])
                    .form(&[("link", link.as_str())]),
            )
            .await?;
        parse_resolved_link(&unlocked).ok_or(DebridError::InvalidResponse)
    }

    async fn resolve_torbox_magnet(
        &self,
        token: &str,
        magnet: &str,
        file_idx: Option<usize>,
    ) -> Result<ResolvedLink, DebridError> {
        let created = self
            .send(
                self.authorized_request(Method::POST, "/torrents/createtorrent", token)
                    .form(&[("magnet", magnet), ("allow_zip", "false")]),
            )
            .await?;
        let torrent_id = created
            .pointer("/data/torrent_id")
            .and_then(serde_json::Value::as_u64)
            .ok_or(DebridError::InvalidResponse)?;
        let list = self
            .send(
                self.authorized_request(Method::GET, "/torrents/mylist", token)
                    .query(&[("id", torrent_id.to_string())]),
            )
            .await?;
        let data = list.get("data").unwrap_or(&list);
        let entry = data
            .as_array()
            .and_then(|items| items.first())
            .unwrap_or(data);
        let cached = entry
            .get("download_finished")
            .and_then(serde_json::Value::as_bool)
            .unwrap_or(false)
            || entry
                .get("cached")
                .and_then(serde_json::Value::as_bool)
                .unwrap_or(false);
        let Some((file_id, filename, size_bytes)) = select_torbox_file(entry, file_idx) else {
            return Err(DebridError::NotCached);
        };
        if !cached {
            return Err(DebridError::NotCached);
        }
        let reqdl = self
            .send(
                self.authorized_request(Method::GET, "/torrents/requestdl", token)
                    .query(&[
                        ("token", token),
                        ("torrent_id", &torrent_id.to_string()),
                        ("file_id", &file_id.to_string()),
                    ]),
            )
            .await?;
        let url = reqdl
            .get("data")
            .and_then(serde_json::Value::as_str)
            .ok_or(DebridError::InvalidResponse)?;
        let parsed = url::Url::parse(url).map_err(|_| DebridError::InvalidResponse)?;
        if !matches!(parsed.scheme(), "http" | "https") {
            return Err(DebridError::InvalidResponse);
        }
        Ok(ResolvedLink {
            url: url.to_owned(),
            filename,
            size_bytes,
        })
    }

    async fn send_empty_ok(&self, request: RequestBuilder) -> Result<(), DebridError> {
        let _permit = REQUEST_PERMITS
            .acquire()
            .await
            .map_err(|_| DebridError::Unavailable)?;
        let response = tokio::time::timeout(REQUEST_TIMEOUT, request.send())
            .await
            .map_err(|_| DebridError::Timeout)?
            .map_err(map_transport_error)?;
        match response.status() {
            StatusCode::UNAUTHORIZED | StatusCode::FORBIDDEN => Err(DebridError::Unauthorized),
            status if status.is_server_error() || status == StatusCode::TOO_MANY_REQUESTS => {
                Err(DebridError::Unavailable)
            }
            status if status.is_success() => Ok(()),
            _ => Err(DebridError::InvalidResponse),
        }
    }
}

fn is_video_filename(path: &str) -> bool {
    let lower = path.to_ascii_lowercase();
    [
        ".mkv", ".mp4", ".avi", ".mov", ".wmv", ".webm", ".m4v", ".ts", ".m2ts",
    ]
    .iter()
    .any(|ext| lower.ends_with(ext))
}

fn select_real_debrid_file(info: &serde_json::Value, file_idx: Option<usize>) -> Option<u64> {
    let files = info.get("files")?.as_array()?;
    // Real-Debrid file IDs are 1-based; match requested 0-based `file_idx` first.
    if let Some(requested) = file_idx {
        let expected_id = (requested as u64).saturating_add(1);
        if files
            .iter()
            .any(|file| file.get("id").and_then(serde_json::Value::as_u64) == Some(expected_id))
        {
            return Some(expected_id);
        }
    }
    files
        .iter()
        .filter(|file| {
            file.get("path")
                .and_then(serde_json::Value::as_str)
                .is_some_and(is_video_filename)
        })
        .max_by_key(|file| {
            file.get("bytes")
                .and_then(serde_json::Value::as_u64)
                .unwrap_or(0)
        })
        .and_then(|file| file.get("id").and_then(serde_json::Value::as_u64))
}

fn select_all_debrid_link(status: &serde_json::Value, file_idx: Option<usize>) -> Option<String> {
    let links = status.pointer("/data/magnets/links")?.as_array()?;
    let entry = file_idx
        .and_then(|idx| links.get(idx))
        .filter(|item| {
            item.get("link")
                .and_then(serde_json::Value::as_str)
                .is_some()
        })
        .or_else(|| {
            links
                .iter()
                .filter(|item| {
                    item.get("filename")
                        .and_then(serde_json::Value::as_str)
                        .is_some_and(is_video_filename)
                })
                .max_by_key(|item| {
                    item.get("size")
                        .and_then(serde_json::Value::as_u64)
                        .unwrap_or(0)
                })
        })
        .or_else(|| links.first())?;
    entry
        .get("link")
        .and_then(serde_json::Value::as_str)
        .map(ToOwned::to_owned)
}

fn select_torbox_file(
    entry: &serde_json::Value,
    file_idx: Option<usize>,
) -> Option<(u64, Option<String>, Option<u64>)> {
    let files = entry.get("files")?.as_array()?;
    let file = file_idx.and_then(|idx| files.get(idx)).or_else(|| {
        files
            .iter()
            .filter(|item| {
                item.get("short_name")
                    .or_else(|| item.get("name"))
                    .and_then(serde_json::Value::as_str)
                    .is_some_and(is_video_filename)
            })
            .max_by_key(|item| {
                item.get("size")
                    .and_then(serde_json::Value::as_u64)
                    .unwrap_or(0)
            })
    })?;
    let id = file.get("id").and_then(serde_json::Value::as_u64)?;
    let name = file
        .get("short_name")
        .or_else(|| file.get("name"))
        .and_then(serde_json::Value::as_str)
        .map(ToOwned::to_owned);
    let size = file.get("size").and_then(serde_json::Value::as_u64);
    Some((id, name, size))
}

fn parse_premiumize_directdl(
    value: &serde_json::Value,
    file_idx: Option<usize>,
) -> Option<ResolvedLink> {
    let content = value.get("content")?.as_array()?;
    let entry = file_idx
        .and_then(|idx| content.get(idx))
        .filter(|item| {
            item.get("stream_link")
                .or_else(|| item.get("link"))
                .and_then(serde_json::Value::as_str)
                .is_some()
        })
        .or_else(|| {
            content
                .iter()
                .filter(|item| {
                    item.get("path")
                        .and_then(serde_json::Value::as_str)
                        .is_some_and(is_video_filename)
                })
                .max_by_key(|item| {
                    item.get("size")
                        .and_then(serde_json::Value::as_u64)
                        .unwrap_or(0)
                })
        })?;
    let url = entry
        .get("stream_link")
        .or_else(|| entry.get("link"))
        .and_then(serde_json::Value::as_str)?;
    let parsed = url::Url::parse(url).ok()?;
    if !matches!(parsed.scheme(), "http" | "https") {
        return None;
    }
    Some(ResolvedLink {
        url: url.to_owned(),
        filename: entry
            .get("path")
            .and_then(serde_json::Value::as_str)
            .map(ToOwned::to_owned),
        size_bytes: entry.get("size").and_then(serde_json::Value::as_u64),
    })
}

fn normalized_hash(hash: &str) -> Result<String, DebridError> {
    let hash = hash.trim().to_ascii_lowercase();
    if matches!(hash.len(), 40 | 64) && hash.bytes().all(|byte| byte.is_ascii_hexdigit()) {
        Ok(hash)
    } else {
        Err(DebridError::Unsupported)
    }
}

fn map_transport_error(error: reqwest::Error) -> DebridError {
    if error.is_timeout() {
        DebridError::Timeout
    } else {
        DebridError::Unavailable
    }
}

fn normalize_account(value: &serde_json::Value) -> AccountStatus {
    let data = value.get("data").unwrap_or(value);
    AccountStatus {
        username: ["username", "email", "user"]
            .into_iter()
            .find_map(|key| data.get(key).and_then(serde_json::Value::as_str))
            .map(ToOwned::to_owned),
        premium: data
            .get("premium")
            .or_else(|| data.get("isPremium"))
            .and_then(serde_json::Value::as_bool)
            .or_else(|| {
                data.get("type")
                    .and_then(serde_json::Value::as_str)
                    .map(|value| value.eq_ignore_ascii_case("premium"))
            })
            .unwrap_or(false),
        expires_at: data
            .get("expiration")
            .or_else(|| data.get("premium_until"))
            .and_then(serde_json::Value::as_i64),
    }
}

fn parse_availability(
    kind: ProviderKind,
    hash: &str,
    value: &serde_json::Value,
) -> DebridAvailability {
    let data = value.get("data").unwrap_or(value);
    let cached = match kind {
        ProviderKind::RealDebrid => data
            .get(hash)
            .and_then(serde_json::Value::as_object)
            .is_some_and(|entry| !entry.is_empty()),
        ProviderKind::Premiumize => data
            .get("response")
            .and_then(serde_json::Value::as_array)
            .and_then(|items| items.first())
            .and_then(serde_json::Value::as_bool)
            .unwrap_or(false),
        _ => data
            .get("cached")
            .or_else(|| data.get("instant"))
            .or_else(|| data.get("available"))
            .and_then(serde_json::Value::as_bool)
            .or_else(|| {
                data.as_array()
                    .and_then(|items| items.first())
                    .and_then(|item| item.get("instant").or_else(|| item.get("cached")))
                    .and_then(serde_json::Value::as_bool)
            })
            .unwrap_or(false),
    };
    if cached {
        DebridAvailability::Cached
    } else {
        DebridAvailability::Uncached
    }
}

fn parse_resolved_link(value: &serde_json::Value) -> Option<ResolvedLink> {
    let data = value.get("data").unwrap_or(value);
    let url = ["download", "link", "url", "direct_link"]
        .into_iter()
        .find_map(|key| data.get(key).and_then(serde_json::Value::as_str))?;
    let parsed = url::Url::parse(url).ok()?;
    if !matches!(parsed.scheme(), "http" | "https") {
        return None;
    }
    Some(ResolvedLink {
        url: url.to_owned(),
        filename: data
            .get("filename")
            .and_then(serde_json::Value::as_str)
            .map(ToOwned::to_owned),
        size_bytes: data
            .get("filesize")
            .or_else(|| data.get("size"))
            .and_then(serde_json::Value::as_u64),
    })
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicUsize, Ordering};

    use super::*;

    #[test]
    fn hashes_are_validated_without_exposing_them_in_errors() {
        assert!(normalized_hash(&"a".repeat(40)).is_ok());
        assert_eq!(
            normalized_hash("secret=not-a-hash"),
            Err(DebridError::Unsupported)
        );
    }

    #[test]
    fn parses_common_cached_responses() {
        assert_eq!(
            parse_availability(
                ProviderKind::Premiumize,
                &"a".repeat(40),
                &serde_json::json!({"response": [true]})
            ),
            DebridAvailability::Cached
        );
    }

    #[test]
    fn availability_cache_key_isolates_providers_and_credentials() {
        let hash = "a".repeat(40);
        let first = AvailabilityCacheKey {
            provider: ProviderKind::RealDebrid,
            credential_ref: CredentialRef::new("debrid/profile-a").expect("valid reference"),
            hash: hash.clone(),
        };
        let other_provider = AvailabilityCacheKey {
            provider: ProviderKind::AllDebrid,
            ..first.clone()
        };
        let other_credential = AvailabilityCacheKey {
            credential_ref: CredentialRef::new("debrid/profile-b").expect("valid reference"),
            ..first.clone()
        };

        assert_ne!(first, other_provider);
        assert_ne!(first, other_credential);
    }

    #[test]
    fn availability_cache_uses_balanced_policy() {
        let policy = AVAILABILITY_CACHE.policy();

        assert_eq!(policy.max_capacity(), Some(CACHE_CAPACITY));
        assert_eq!(policy.time_to_live(), Some(CACHE_TTL));
    }

    #[tokio::test]
    async fn identical_availability_lookups_are_single_flight() {
        let cache = Cache::builder().max_capacity(16).build();
        let requests = Arc::new(AtomicUsize::new(0));
        let key = AvailabilityCacheKey {
            provider: ProviderKind::TorBox,
            credential_ref: CredentialRef::new("debrid/single-flight").expect("valid ref"),
            hash: "a".repeat(40),
        };
        let first_requests = requests.clone();
        let second_requests = requests.clone();
        let first = cache.try_get_with(key.clone(), async move {
            first_requests.fetch_add(1, Ordering::SeqCst);
            tokio::time::sleep(Duration::from_millis(25)).await;
            Ok::<_, DebridError>(DebridAvailability::Cached)
        });
        let second = cache.try_get_with(key, async move {
            second_requests.fetch_add(1, Ordering::SeqCst);
            Ok::<_, DebridError>(DebridAvailability::Uncached)
        });

        let (first, second) = tokio::join!(first, second);
        assert_eq!(first.expect("first"), second.expect("second"));
        assert_eq!(requests.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn failed_availability_lookup_is_not_cached() {
        let cache = Cache::builder().max_capacity(16).build();
        let key = AvailabilityCacheKey {
            provider: ProviderKind::Premiumize,
            credential_ref: CredentialRef::new("debrid/error-retry").expect("valid ref"),
            hash: "b".repeat(40),
        };
        let first = cache
            .try_get_with(key.clone(), async {
                Err::<DebridAvailability, _>(DebridError::Unavailable)
            })
            .await;
        let second = cache
            .try_get_with(key, async {
                Ok::<_, DebridError>(DebridAvailability::Cached)
            })
            .await;

        assert!(first.is_err());
        assert_eq!(second.expect("retry result"), DebridAvailability::Cached);
    }

    #[tokio::test]
    async fn availability_cache_can_be_invalidated_after_credential_changes() {
        let key = AvailabilityCacheKey {
            provider: ProviderKind::DebridLink,
            credential_ref: CredentialRef::new("debrid/invalidation").expect("valid ref"),
            hash: "c".repeat(40),
        };
        AVAILABILITY_CACHE
            .insert(key.clone(), DebridAvailability::Cached)
            .await;

        invalidate_availability_cache();

        assert!(AVAILABILITY_CACHE.get(&key).await.is_none());
    }

    #[test]
    fn select_real_debrid_file_prefers_requested_index_then_largest_video() {
        let info = serde_json::json!({
            "files": [
                {"id": 1, "path": "/pack/ep01.mkv", "bytes": 500},
                {"id": 2, "path": "/pack/ep02.mkv", "bytes": 900},
                {"id": 3, "path": "/pack/readme.txt", "bytes": 5000}
            ]
        });
        assert_eq!(select_real_debrid_file(&info, Some(0)), Some(1));
        assert_eq!(select_real_debrid_file(&info, Some(1)), Some(2));
        assert_eq!(select_real_debrid_file(&info, None), Some(2));
    }

    #[test]
    fn parses_premiumize_directdl_content_list_and_file_idx() {
        let value = serde_json::json!({
            "status": "success",
            "content": [
                {"path": "pack/ep01.mkv", "size": 500, "link": "https://pm.example/ep1.mkv"},
                {"path": "pack/ep02.mkv", "size": 900, "stream_link": "https://pm.example/ep2.m3u8", "link": "https://pm.example/ep2.mkv"}
            ]
        });
        let ep1 = parse_premiumize_directdl(&value, Some(0)).expect("ep1");
        assert_eq!(ep1.url, "https://pm.example/ep1.mkv");
        let ep2 = parse_premiumize_directdl(&value, None).expect("largest video");
        assert_eq!(ep2.url, "https://pm.example/ep2.m3u8");
        assert_eq!(ep2.size_bytes, Some(900));
    }

    #[test]
    fn selects_all_debrid_and_torbox_files_by_index_or_largest_video() {
        let ad = serde_json::json!({
            "data": {
                "magnets": {
                    "links": [
                        {"filename": "ep01.mkv", "size": 400, "link": "https://ad.example/1"},
                        {"filename": "ep02.mkv", "size": 900, "link": "https://ad.example/2"}
                    ]
                }
            }
        });
        assert_eq!(
            select_all_debrid_link(&ad, Some(0)).as_deref(),
            Some("https://ad.example/1")
        );
        assert_eq!(
            select_all_debrid_link(&ad, None).as_deref(),
            Some("https://ad.example/2")
        );

        let tb = serde_json::json!({
            "files": [
                {"id": 10, "short_name": "ep01.mkv", "size": 400},
                {"id": 11, "short_name": "ep02.mkv", "size": 900},
                {"id": 12, "short_name": "cover.jpg", "size": 2000}
            ]
        });
        assert_eq!(select_torbox_file(&tb, Some(0)).map(|f| f.0), Some(10));
        assert_eq!(select_torbox_file(&tb, None).map(|f| f.0), Some(11));
    }
}
