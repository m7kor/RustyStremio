use futures::StreamExt;
use moka::sync::Cache;
use slint::{Rgba8Pixel, SharedPixelBuffer};
use std::{
    collections::{HashMap, HashSet, VecDeque},
    io::{Cursor, Read},
    path::{Path, PathBuf},
    sync::{
        Arc, Mutex, OnceLock,
        atomic::{AtomicBool, Ordering},
    },
    time::{Duration, Instant, SystemTime},
};
use tokio::sync::Semaphore;
use url::Url;

type ImageEntry = SharedPixelBuffer<Rgba8Pixel>;
type RefreshFn = Arc<dyn Fn(Vec<String>) + Send + Sync>;

#[derive(Clone)]
enum DownloadState {
    InProgress,
    Failed { attempts: u32, retry_at: Instant },
}

static CLIENT: OnceLock<Option<reqwest::Client>> = OnceLock::new();
static IMAGE_CACHE: OnceLock<Cache<String, ImageEntry>> = OnceLock::new();
static REQUIRED_IMAGE_CACHE: OnceLock<Cache<String, ImageEntry>> = OnceLock::new();
static DOWNLOAD_STATE: OnceLock<Cache<String, DownloadState>> = OnceLock::new();
static FETCH_QUEUE: OnceLock<Mutex<FetchQueue>> = OnceLock::new();
static NETWORK_SEMAPHORE: OnceLock<Arc<Semaphore>> = OnceLock::new();
static DISK_SEMAPHORE: OnceLock<Arc<Semaphore>> = OnceLock::new();
static DECODE_SEMAPHORE: OnceLock<Arc<Semaphore>> = OnceLock::new();
static REFRESH_CALLBACK: OnceLock<RefreshFn> = OnceLock::new();
static REFRESH_URLS: OnceLock<Mutex<HashSet<String>>> = OnceLock::new();
static READY_CACHE_DIRS: OnceLock<Mutex<HashSet<PathBuf>>> = OnceLock::new();
static REFRESH_PENDING: AtomicBool = AtomicBool::new(false);
static RECENT_IMAGES: OnceLock<Mutex<HashMap<String, RecentImage>>> = OnceLock::new();
static DISK_MAINTENANCE: OnceLock<Mutex<DiskMaintenanceState>> = OnceLock::new();

struct RecentImage {
    buffer: ImageEntry,
    bytes: usize,
    stored_at: Instant,
}

const RECENT_IMAGE_TTL: Duration = Duration::from_secs(20);
const RECENT_IMAGE_MAX_BYTES: usize = 48 * 1024 * 1024;
const RECENT_IMAGE_MAX_ENTRIES: usize = 128;
const MEMORY_CAPACITY_BYTES: u64 = 24 * 1024 * 1024;
const REQUIRED_IMAGE_CAPACITY_BYTES: u64 = 48 * 1024 * 1024;
const REQUIRED_IMAGE_IDLE_TTL: Duration = Duration::from_secs(45);
const DISK_CAPACITY_BYTES: u64 = 1024 * 1024 * 1024;
const DISK_TTL: Duration = Duration::from_secs(30 * 24 * 60 * 60);
const MAX_RESPONSE_BYTES: usize = 16 * 1024 * 1024;
const MAX_DECODE_WIDTH: u32 = 1600;
const MAX_DECODE_HEIGHT: u32 = 1600;
const MAX_CONCURRENT_DOWNLOADS: usize = 6;
const MAX_CONCURRENT_DISK_READS: usize = 4;
const MAX_CONCURRENT_DECODES: usize = 2;
const MAX_FETCH_WORKERS: usize = 8;
const MAX_QUEUED_FETCHES: usize = 4096;
const MAX_RETRY_ATTEMPTS: u32 = 3;
const DISK_MAINTENANCE_WRITE_THRESHOLD: u32 = 256;
const DISK_MAINTENANCE_MIN_INTERVAL: Duration = Duration::from_secs(5 * 60);
const DISK_MAINTENANCE_MAX_INTERVAL: Duration = Duration::from_secs(6 * 60 * 60);

#[derive(Default)]
struct DiskMaintenanceState {
    running: bool,
    writes_since_scan: u32,
    last_scan: Option<Instant>,
}

struct FetchJob {
    url: String,
    previous_attempts: u32,
}

#[derive(Default)]
struct FetchQueue {
    jobs: VecDeque<FetchJob>,
    active_workers: usize,
}

pub fn set_refresh_callback(f: impl Fn(Vec<String>) + Send + Sync + 'static) {
    let _ = REFRESH_CALLBACK.set(Arc::new(f));
}

pub fn get_poster_image(
    url: &Option<Url>,
    _ui_weak: &slint::Weak<crate::MainWindow>,
) -> slint::Image {
    get_poster_image_ref(url.as_ref(), _ui_weak)
}

#[cfg_attr(feature = "profiling", hotpath::measure)]
pub fn get_poster_image_ref(
    url: Option<&Url>,
    _ui_weak: &slint::Weak<crate::MainWindow>,
) -> slint::Image {
    let Some(url) = url else {
        return slint::Image::default();
    };

    get_image(url.as_str(), true)
}

/// Returns an already-decoded image without initiating I/O. This is used while
/// building virtualized models; the visible Slint delegates request misses.
#[cfg_attr(feature = "profiling", hotpath::measure)]
pub fn get_cached_image(url: &Option<Url>) -> slint::Image {
    let Some(url) = url else {
        return slint::Image::default();
    };

    get_image(url.as_str(), false)
}

pub fn get_cached_image_url(url: &str) -> slint::Image {
    if url.is_empty() {
        slint::Image::default()
    } else {
        get_image(url, false)
    }
}

pub fn request_image(url: &str) {
    if !url.is_empty() {
        let _ = get_image(url, true);
    }
}

fn recent_images() -> &'static Mutex<HashMap<String, RecentImage>> {
    RECENT_IMAGES.get_or_init(|| Mutex::new(HashMap::new()))
}

fn image_buffer_bytes(buffer: &ImageEntry) -> usize {
    usize::try_from(buffer.width())
        .unwrap_or(usize::MAX)
        .saturating_mul(usize::try_from(buffer.height()).unwrap_or(usize::MAX))
        .saturating_mul(4)
}

/// Keeps a decoded image available for the coalesced UI refresh even when the
/// weighted memory cache rejects or evicts it before the UI callback runs.
fn remember_recent_image(url: &str, buffer: &ImageEntry) {
    let now = Instant::now();
    let bytes = image_buffer_bytes(buffer);
    let mut recent = recent_images()
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    recent.retain(|_, entry| now.saturating_duration_since(entry.stored_at) <= RECENT_IMAGE_TTL);
    recent.insert(
        url.to_owned(),
        RecentImage {
            buffer: buffer.clone(),
            bytes,
            stored_at: now,
        },
    );
    let mut total_bytes: usize = recent.values().map(|entry| entry.bytes).sum();
    while recent.len() > RECENT_IMAGE_MAX_ENTRIES || total_bytes > RECENT_IMAGE_MAX_BYTES {
        let Some(oldest_key) = recent
            .iter()
            .min_by_key(|(_, entry)| entry.stored_at)
            .map(|(key, _)| key.clone())
        else {
            break;
        };
        if let Some(removed) = recent.remove(&oldest_key) {
            total_bytes = total_bytes.saturating_sub(removed.bytes);
        }
    }
}

fn take_recent_image(url: &str) -> Option<ImageEntry> {
    let mut recent = recent_images()
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    let entry = recent.remove(url)?;
    (entry.stored_at.elapsed() <= RECENT_IMAGE_TTL).then_some(entry.buffer)
}

/// Looks up a poster that was just decoded for the UI refresh. Unlike
/// `get_cached_image`, this also checks recently completed images so a cache
/// eviction or `trim_memory_cache()` cannot make a fresh poster disappear.
pub(crate) fn take_updated_image(url: &str) -> Option<slint::Image> {
    if let Some(buffer) = required_image_cache().get(url) {
        let _ = recent_images()
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .remove(url);
        return Some(slint::Image::from_rgba8(buffer));
    }
    if let Some(buffer) = image_cache().get(url) {
        let _ = recent_images()
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .remove(url);
        return Some(slint::Image::from_rgba8(buffer));
    }
    let buffer = take_recent_image(url)?;
    required_image_cache().insert(url.to_owned(), buffer.clone());
    Some(slint::Image::from_rgba8(buffer))
}

fn get_image(url: &str, request_on_miss: bool) -> slint::Image {
    if let Some(buffer) = required_image_cache().get(url) {
        crate::performance::counters().record_image_memory_hit();
        return slint::Image::from_rgba8(buffer);
    }
    if let Some(buffer) = image_cache().get(url) {
        crate::performance::counters().record_image_memory_hit();
        if request_on_miss {
            required_image_cache().insert(url.to_owned(), buffer.clone());
        }
        return slint::Image::from_rgba8(buffer);
    }

    if request_on_miss {
        schedule_fetch(url.to_owned());
    }

    slint::Image::default()
}

/// Holds the currently requested decoded working set. It starts empty and
/// grows beyond the 32 MiB base cache only while images continue to be used.
fn required_image_cache() -> &'static Cache<String, ImageEntry> {
    REQUIRED_IMAGE_CACHE.get_or_init(|| {
        Cache::builder()
            .max_capacity(REQUIRED_IMAGE_CAPACITY_BYTES)
            .weigher(|_key: &String, value: &ImageEntry| {
                value
                    .width()
                    .saturating_mul(value.height())
                    .saturating_mul(4)
            })
            .time_to_idle(REQUIRED_IMAGE_IDLE_TTL)
            .build()
    })
}

fn image_cache() -> &'static Cache<String, ImageEntry> {
    IMAGE_CACHE.get_or_init(|| {
        Cache::builder()
            .max_capacity(MEMORY_CAPACITY_BYTES)
            .weigher(|_key: &String, value: &ImageEntry| {
                value
                    .width()
                    .saturating_mul(value.height())
                    .saturating_mul(4)
            })
            .time_to_idle(Duration::from_secs(10 * 60))
            .build()
    })
}

fn download_state() -> &'static Cache<String, DownloadState> {
    DOWNLOAD_STATE.get_or_init(|| {
        Cache::builder()
            .max_capacity(10_000)
            .time_to_idle(Duration::from_secs(30 * 60))
            .build()
    })
}

fn client() -> Option<&'static reqwest::Client> {
    CLIENT
        .get_or_init(|| {
            let mut headers = reqwest::header::HeaderMap::new();
            headers.insert("Origin", reqwest::header::HeaderValue::from_static("https://app.strem.io"));
            headers.insert("Referer", reqwest::header::HeaderValue::from_static("https://app.strem.io/"));
            headers.insert(
                reqwest::header::ACCEPT,
                reqwest::header::HeaderValue::from_static(
                    "image/avif,image/webp,image/apng,image/*,*/*;q=0.8",
                ),
            );

            match reqwest::Client::builder()
                .user_agent("Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/124.0.0.0 Safari/537.36")
                .default_headers(headers)
                .timeout(Duration::from_secs(20))
                .connect_timeout(Duration::from_secs(8))
                .pool_idle_timeout(Duration::from_secs(60))
                .pool_max_idle_per_host(4)
                .tcp_keepalive(Duration::from_secs(30))
                .dns_resolver(Arc::new(PublicImageResolver))
                .redirect(reqwest::redirect::Policy::custom(|attempt| {
                    if attempt.previous().len() >= 5 {
                        attempt.stop()
                    } else if is_disallowed_image_url(attempt.url()) {
                        attempt.error("blocked redirect to a private or non-HTTP image URL")
                    } else {
                        attempt.follow()
                    }
                }))
                .build()
            {
                Ok(client) => Some(client),
                Err(error) => {
                    tracing::error!(%error, "failed to build SSRF-protected image HTTP client; refusing unprotected fallback");
                    None
                }
            }
        })
        .as_ref()
}

fn network_semaphore() -> &'static Arc<Semaphore> {
    NETWORK_SEMAPHORE.get_or_init(|| Arc::new(Semaphore::new(MAX_CONCURRENT_DOWNLOADS)))
}

fn disk_semaphore() -> &'static Arc<Semaphore> {
    DISK_SEMAPHORE.get_or_init(|| Arc::new(Semaphore::new(MAX_CONCURRENT_DISK_READS)))
}

fn decode_semaphore() -> &'static Arc<Semaphore> {
    DECODE_SEMAPHORE.get_or_init(|| Arc::new(Semaphore::new(MAX_CONCURRENT_DECODES)))
}

/// Trims the secondary decoded-image cache under memory pressure. The
/// required working set and pending refresh images stay intact so posters on
/// screen do not turn back into placeholders.
pub fn trim_memory_cache() {
    let base = image_cache();
    base.invalidate_all();
    base.run_pending_tasks();
}

fn schedule_fetch(url: String) {
    let now = Instant::now();
    let previous_attempts = match download_state().get(&url) {
        Some(DownloadState::InProgress) => return,
        Some(DownloadState::Failed { retry_at, .. }) if retry_at > now => return,
        Some(DownloadState::Failed { attempts, .. }) => attempts,
        None => 0,
    };

    download_state().insert(url.clone(), DownloadState::InProgress);
    maybe_start_disk_maintenance();

    let workers_to_start = {
        let mut queue = fetch_queue()
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if !fetch_queue_has_capacity(queue.jobs.len()) {
            None
        } else {
            queue.jobs.push_back(FetchJob {
                url: url.clone(),
                previous_attempts,
            });
            let available_workers = MAX_FETCH_WORKERS.saturating_sub(queue.active_workers);
            let workers_to_start = available_workers.min(queue.jobs.len());
            queue.active_workers += workers_to_start;
            Some(workers_to_start)
        }
    };
    let Some(workers_to_start) = workers_to_start else {
        // A saturated queue is transient: release the in-progress marker so a
        // later scroll or layout pass can enqueue the poster again.
        download_state().invalidate(&url);
        return;
    };
    for _ in 0..workers_to_start {
        tokio::spawn(fetch_worker());
    }
}

fn fetch_queue_has_capacity(queued: usize) -> bool {
    queued < MAX_QUEUED_FETCHES
}

fn fetch_queue() -> &'static Mutex<FetchQueue> {
    FETCH_QUEUE.get_or_init(|| Mutex::new(FetchQueue::default()))
}

async fn fetch_worker() {
    loop {
        let job = {
            let mut queue = fetch_queue()
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            match queue.jobs.pop_front() {
                Some(job) => job,
                None => {
                    queue.active_workers = queue.active_workers.saturating_sub(1);
                    return;
                }
            }
        };
        process_fetch(job).await;
    }
}

#[derive(Clone, Debug)]
struct FetchError {
    kind: FetchFailureKind,
    message: String,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum FetchFailureKind {
    NotFound,
    ClientError,
    Transient,
}

impl FetchError {
    fn not_found(message: String) -> Self {
        Self {
            kind: FetchFailureKind::NotFound,
            message,
        }
    }

    fn client(message: String) -> Self {
        Self {
            kind: FetchFailureKind::ClientError,
            message,
        }
    }

    fn transient(message: String) -> Self {
        Self {
            kind: FetchFailureKind::Transient,
            message,
        }
    }
}

fn failure_backoff_seconds(kind: FetchFailureKind, attempts: u32) -> u64 {
    match kind {
        FetchFailureKind::NotFound => 30 * 60,
        FetchFailureKind::ClientError => 5 * 60,
        FetchFailureKind::Transient => 2_u64.saturating_pow(attempts.min(6)).max(2),
    }
}

async fn process_fetch(job: FetchJob) {
    let result = match load_from_disk(&job.url).await {
        Some(buffer) => {
            crate::performance::counters().record_image_disk_hit();
            Ok(buffer)
        }
        None => download_and_cache(&job.url).await,
    };

    match result {
        Ok(buffer) => {
            remember_recent_image(&job.url, &buffer);
            required_image_cache().insert(job.url.clone(), buffer.clone());
            image_cache().insert(job.url.clone(), buffer);
            download_state().invalidate(&job.url);
            notify_ui_refresh(job.url);
        }
        Err(error) => {
            crate::performance::counters().record_image_failure();
            let attempts = job.previous_attempts.saturating_add(1);
            let backoff_seconds = failure_backoff_seconds(error.kind, attempts);
            download_state().insert(
                job.url.clone(),
                DownloadState::Failed {
                    attempts,
                    retry_at: Instant::now() + Duration::from_secs(backoff_seconds),
                },
            );
            if error.kind == FetchFailureKind::NotFound {
                tracing::debug!(
                    url = %sanitized_url_for_log(&job.url),
                    error = %error.message,
                    backoff_seconds,
                    "image not found; negative-cached"
                );
            } else {
                tracing::warn!(
                    url = %sanitized_url_for_log(&job.url),
                    error = %error.message,
                    attempts,
                    backoff_seconds,
                    "image request failed"
                );
            }
        }
    }
}

fn sanitized_url_for_log(raw: &str) -> String {
    url::Url::parse(raw)
        .map(|parsed| format!("{}/<redacted>", parsed.origin().ascii_serialization()))
        .unwrap_or_else(|_| "<invalid-url>".to_owned())
}

#[tracing::instrument(skip_all)]
async fn load_from_disk(url: &str) -> Option<ImageEntry> {
    let _permit = disk_semaphore().clone().acquire_owned().await.ok()?;
    let path = cache_path(url);
    let bytes = tokio::task::spawn_blocking(move || {
        let mut file = std::fs::File::open(&path).ok()?;
        let metadata = file.metadata().ok()?;
        let age = metadata.modified().ok()?.elapsed().ok()?;
        if age > DISK_TTL || metadata.len() > MAX_RESPONSE_BYTES as u64 {
            drop(file);
            let _ = std::fs::remove_file(&path);
            return None;
        }
        let length = usize::try_from(metadata.len()).ok()?;
        let mut bytes = Vec::with_capacity(length);
        file.read_to_end(&mut bytes).ok()?;
        Some(bytes)
    })
    .await
    .ok()
    .flatten()?;

    decode(bytes).await.ok().map(|(decoded, _bytes)| decoded)
}

#[tracing::instrument(skip_all)]
async fn download_and_cache(url: &str) -> Result<ImageEntry, FetchError> {
    let _permit = network_semaphore()
        .clone()
        .acquire_owned()
        .await
        .map_err(|_| FetchError::transient("image network queue closed".to_owned()))?;
    let bytes = download_with_retry(url).await?;
    crate::performance::counters().record_image_download();

    let (decoded, bytes) = decode(bytes).await.map_err(FetchError::transient)?;
    let path = cache_path(url);
    match tokio::task::spawn_blocking(move || write_cache_file(&path, &bytes)).await {
        Ok(Ok(())) => note_cache_write(),
        Ok(Err(error)) => tracing::warn!(%error, "image cache write failed"),
        Err(error) => tracing::warn!(%error, "image cache writer stopped"),
    }
    Ok(decoded)
}

fn is_disallowed_image_ip(ip: std::net::IpAddr) -> bool {
    match ip {
        std::net::IpAddr::V4(ip) => {
            ip.is_loopback()
                || ip.is_private()
                || ip.is_link_local()
                || ip.is_unspecified()
                || ip.is_broadcast()
                || ip.is_multicast()
                || ip.octets()[0] == 0
                || ip.octets()[0] >= 240
                || (ip.octets()[0] == 100 && (ip.octets()[1] & 0xc0) == 64)
                || (ip.octets()[0] == 192 && ip.octets()[1] == 0 && ip.octets()[2] == 0)
                || (ip.octets()[0] == 198 && (ip.octets()[1] == 18 || ip.octets()[1] == 19))
                || (ip.octets()[0] == 198 && ip.octets()[1] == 51 && ip.octets()[2] == 100)
                || (ip.octets()[0] == 203 && ip.octets()[1] == 0 && ip.octets()[2] == 113)
        }
        std::net::IpAddr::V6(ip) => {
            ip.is_loopback()
                || ip.is_unspecified()
                || ip.is_unique_local()
                || ip.is_unicast_link_local()
                || ip.is_multicast()
                || ip
                    .to_ipv4_mapped()
                    .is_some_and(|ip| is_disallowed_image_ip(ip.into()))
                || (ip.segments()[0] == 0x2001 && ip.segments()[1] == 0x0db8)
        }
    }
}

fn is_disallowed_image_url(url: &url::Url) -> bool {
    if !matches!(url.scheme(), "http" | "https") {
        return true;
    }
    match url.host() {
        None => true,
        Some(url::Host::Ipv4(ip)) => is_disallowed_image_ip(ip.into()),
        Some(url::Host::Ipv6(ip)) => is_disallowed_image_ip(ip.into()),
        Some(url::Host::Domain(domain)) => {
            let domain = domain.trim_end_matches('.').to_ascii_lowercase();
            domain.is_empty()
                || domain == "localhost"
                || domain.ends_with(".localhost")
                || domain.ends_with(".local")
        }
    }
}

/// Resolves image hosts and drops any private/loopback addresses so DNS
/// rebinding or hostnames pointing at local services cannot reach them.
struct PublicImageResolver;

impl reqwest::dns::Resolve for PublicImageResolver {
    fn resolve(&self, name: reqwest::dns::Name) -> reqwest::dns::Resolving {
        let host = name.as_str().to_owned();
        Box::pin(async move {
            let lookup = tokio::net::lookup_host((host.as_str(), 0))
                .await
                .map_err(|error| Box::new(error) as Box<dyn std::error::Error + Send + Sync>)?;
            let addrs: Vec<std::net::SocketAddr> = lookup
                .filter(|addr| !is_disallowed_image_ip(addr.ip()))
                .collect();
            if addrs.is_empty() {
                return Err(Box::new(std::io::Error::new(
                    std::io::ErrorKind::PermissionDenied,
                    "image host resolves only to blocked private or loopback addresses",
                ))
                    as Box<dyn std::error::Error + Send + Sync>);
            }
            Ok(Box::new(addrs.into_iter()) as reqwest::dns::Addrs)
        })
    }
}

async fn download_with_retry(url: &str) -> Result<Vec<u8>, FetchError> {
    let parsed_url =
        url::Url::parse(url).map_err(|_| FetchError::client("invalid image URL".to_owned()))?;
    if is_disallowed_image_url(&parsed_url) {
        return Err(FetchError::client(
            "refusing private, loopback or non-HTTP image URL".to_owned(),
        ));
    }
    let mut last_error = FetchError::transient("request was not attempted".to_owned());

    for attempt in 0..MAX_RETRY_ATTEMPTS {
        if attempt > 0 {
            tokio::time::sleep(Duration::from_millis(250 * 2_u64.pow(attempt - 1))).await;
        }

        let Some(http_client) = client() else {
            return Err(FetchError::client(
                "image HTTP client unavailable".to_owned(),
            ));
        };
        let response = match http_client.get(url).send().await {
            Ok(response) => response,
            Err(error) => {
                last_error = FetchError::transient(error.without_url().to_string());
                continue;
            }
        };

        if !response.status().is_success() {
            let status = response.status();
            let message = format!("HTTP {status}");
            if matches!(
                status,
                reqwest::StatusCode::NOT_FOUND | reqwest::StatusCode::GONE
            ) {
                return Err(FetchError::not_found(message));
            }
            if status.is_client_error() {
                return Err(FetchError::client(message));
            }
            last_error = FetchError::transient(message);
            continue;
        }

        if response
            .content_length()
            .is_some_and(|size| size > MAX_RESPONSE_BYTES as u64)
        {
            return Err(FetchError::client(format!(
                "image exceeds {MAX_RESPONSE_BYTES} byte limit"
            )));
        }
        let content_type = response
            .headers()
            .get(reqwest::header::CONTENT_TYPE)
            .and_then(|value| value.to_str().ok())
            .unwrap_or_default()
            .to_ascii_lowercase();
        if content_type.contains("text/html") || content_type.contains("svg") {
            return Err(FetchError::client(format!(
                "unsupported image content type: {content_type}"
            )));
        }

        let mut body = Vec::with_capacity(response.content_length().unwrap_or(0) as usize);
        let mut stream = response.bytes_stream();
        let mut failed = None;
        while let Some(chunk) = stream.next().await {
            match chunk {
                Ok(chunk) if body.len().saturating_add(chunk.len()) <= MAX_RESPONSE_BYTES => {
                    body.extend_from_slice(&chunk);
                }
                Ok(_) => {
                    failed = Some(FetchError::client(format!(
                        "image exceeds {MAX_RESPONSE_BYTES} byte limit"
                    )));
                    break;
                }
                Err(error) => {
                    failed = Some(FetchError::transient(error.without_url().to_string()));
                    break;
                }
            }
        }
        if let Some(error) = failed {
            if error.kind == FetchFailureKind::ClientError {
                return Err(error);
            }
            last_error = error;
            continue;
        }
        if !body.is_empty() {
            return Ok(body);
        }
        last_error = FetchError::transient("empty image response".to_owned());
    }

    Err(last_error)
}

#[tracing::instrument(skip_all, fields(size = bytes.len()))]
async fn decode(bytes: Vec<u8>) -> Result<(ImageEntry, Vec<u8>), String> {
    let _permit = decode_semaphore()
        .clone()
        .acquire_owned()
        .await
        .map_err(|_| "image decode queue closed".to_owned())?;
    tokio::task::spawn_blocking(move || {
        let decoded = decode_image(&bytes)?;
        Ok((decoded, bytes))
    })
    .await
    .map_err(|error| format!("image decoder stopped: {error}"))?
}

fn decode_image(bytes: &[u8]) -> Result<ImageEntry, String> {
    use image::ImageDecoder as _;

    let reader = image::ImageReader::new(Cursor::new(bytes))
        .with_guessed_format()
        .map_err(|error| error.to_string())?;
    let decoder = reader.into_decoder().map_err(|error| error.to_string())?;
    let (width, height) = decoder.dimensions();

    // Decode posters straight into Slint's backing allocation instead of building
    // an intermediate `DynamicImage` and copying out of it. Posters are already
    // small, so only the oversized fallback below needs to resize.
    if width <= MAX_DECODE_WIDTH && height <= MAX_DECODE_HEIGHT {
        match decoder.color_type() {
            image::ColorType::Rgba8 => {
                let mut decoded = SharedPixelBuffer::<Rgba8Pixel>::new(width, height);
                decoder
                    .read_image(decoded.make_mut_bytes())
                    .map_err(|error| error.to_string())?;
                return Ok(decoded);
            }
            // Opaque art — the common case, including lossy WebP/JPEG posters —
            // decodes as RGB. Read it into a tight RGB buffer and widen to RGBA in
            // one pass, avoiding the generic decode path's alpha-conversion and its
            // extra full-image copy.
            image::ColorType::Rgb8 => {
                let mut rgb = vec![0u8; width as usize * height as usize * 3];
                decoder
                    .read_image(&mut rgb)
                    .map_err(|error| error.to_string())?;
                let mut decoded = SharedPixelBuffer::<Rgba8Pixel>::new(width, height);
                let (rgb_pixels, rgb_remainder) = rgb.as_chunks::<3>();
                debug_assert!(rgb_remainder.is_empty());
                let (rgba_pixels, rgba_remainder) = decoded.make_mut_bytes().as_chunks_mut::<4>();
                debug_assert!(rgba_remainder.is_empty());
                for (src, dst) in rgb_pixels.iter().zip(rgba_pixels) {
                    dst[..3].copy_from_slice(src);
                    dst[3] = 255;
                }
                return Ok(decoded);
            }
            _ => {}
        }
    }

    let image = image::load_from_memory(bytes).map_err(|error| error.to_string())?;
    let image = if image.width() > MAX_DECODE_WIDTH || image.height() > MAX_DECODE_HEIGHT {
        image.resize(
            MAX_DECODE_WIDTH,
            MAX_DECODE_HEIGHT,
            image::imageops::FilterType::Triangle,
        )
    } else {
        image
    };
    let rgba = image.into_rgba8();
    Ok(SharedPixelBuffer::<Rgba8Pixel>::clone_from_slice(
        rgba.as_raw(),
        rgba.width(),
        rgba.height(),
    ))
}

fn cache_root() -> PathBuf {
    crate::paths::get().image_cache().to_path_buf()
}

fn cache_path_in(root: &std::path::Path, url: &str) -> PathBuf {
    let hash = blake3::hash(url.as_bytes()).to_hex();
    root.join(&hash[..2]).join(format!("{hash}.jpg"))
}

pub fn cache_path(url: &str) -> PathBuf {
    cache_path_in(&cache_root(), url)
}

fn cover_art_path(url: &str) -> PathBuf {
    let hash = blake3::hash(url.as_bytes()).to_hex();
    // Share the sharded poster directory so disk maintenance prunes these too.
    cache_root()
        .join(&hash[..2])
        .join(format!("{hash}.smtc.png"))
}

/// Returns an already-generated OS-media-controls cover for `url`, if present.
/// Cheap synchronous existence check for the fast path.
pub fn cover_art_cached(url: &str) -> Option<PathBuf> {
    let path = cover_art_path(url);
    path.exists().then_some(path)
}

/// Produces a cover image for `url` in a format the OS media controls can always
/// decode, returning its path.
///
/// Posters are cached in whatever the server sent — often WebP or AVIF, which
/// Windows SMTC (decoding thumbnails through WIC) cannot render without optional
/// codecs. This decodes the poster and re-encodes it as PNG in the shared cache.
/// Returns `None` if the image cannot be fetched or decoded.
pub async fn cover_art_file(url: String) -> Option<PathBuf> {
    let png_path = cover_art_path(&url);
    if png_path.exists() {
        return Some(png_path);
    }

    // Reuse the poster bytes already on disk when possible; otherwise fetch them.
    let source = match read_file_bytes(cache_path(&url)).await {
        Some(bytes) => bytes,
        None => download_with_retry(&url).await.ok()?,
    };

    let output = png_path.clone();
    let written = tokio::task::spawn_blocking(move || -> Option<()> {
        use image::ImageEncoder as _;
        let decoded = decode_image(&source).ok()?;
        let mut png = Vec::new();
        image::codecs::png::PngEncoder::new(&mut png)
            .write_image(
                decoded.as_bytes(),
                decoded.width(),
                decoded.height(),
                image::ExtendedColorType::Rgba8,
            )
            .ok()?;
        write_cache_file(&output, &png).ok()
    })
    .await
    .ok()
    .flatten();
    written?;
    note_cache_write();

    Some(png_path)
}

async fn read_file_bytes(path: PathBuf) -> Option<Vec<u8>> {
    tokio::task::spawn_blocking(move || std::fs::read(&path).ok())
        .await
        .ok()
        .flatten()
}

fn write_cache_file(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    let Some(parent) = path.parent() else {
        return Ok(());
    };
    ensure_cache_dir(parent)?;
    let temporary = path.with_extension(format!("tmp-{}", std::process::id()));
    std::fs::write(&temporary, bytes)?;
    match std::fs::rename(&temporary, path) {
        Ok(()) => Ok(()),
        Err(_error) if path.exists() => {
            let _ = std::fs::remove_file(temporary);
            Ok(())
        }
        Err(error) => {
            let _ = std::fs::remove_file(temporary);
            Err(error)
        }
    }
}

fn ensure_cache_dir(path: &Path) -> std::io::Result<()> {
    let ready_dirs = READY_CACHE_DIRS.get_or_init(|| Mutex::new(HashSet::new()));
    if ready_dirs
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .contains(path)
    {
        return Ok(());
    }

    std::fs::create_dir_all(path)?;
    ready_dirs
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .insert(path.to_owned());
    Ok(())
}

fn disk_maintenance_state() -> &'static Mutex<DiskMaintenanceState> {
    DISK_MAINTENANCE.get_or_init(|| Mutex::new(DiskMaintenanceState::default()))
}

/// Disk pruning runs on the first image request of the session (to clean stale
/// files from earlier runs) and afterwards only after enough new writes have
/// accumulated, never more often than the minimum interval. Long sessions
/// therefore keep the 1 GiB cap without scanning the directory on every write.
fn cache_maintenance_due(writes_since_scan: u32, since_last_scan: Option<Duration>) -> bool {
    match since_last_scan {
        None => true,
        Some(elapsed) => {
            elapsed >= DISK_MAINTENANCE_MAX_INTERVAL
                || (writes_since_scan >= DISK_MAINTENANCE_WRITE_THRESHOLD
                    && elapsed >= DISK_MAINTENANCE_MIN_INTERVAL)
        }
    }
}

fn maybe_start_disk_maintenance() {
    let mut state = disk_maintenance_state()
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    if state.running {
        return;
    }
    let since_last_scan = state.last_scan.map(|scan| scan.elapsed());
    if !cache_maintenance_due(state.writes_since_scan, since_last_scan) {
        return;
    }
    state.running = true;
    state.writes_since_scan = 0;
    state.last_scan = Some(Instant::now());
    drop(state);

    tokio::task::spawn_blocking(|| {
        if let Err(error) = maintain_disk_cache() {
            tracing::warn!(%error, "image cache maintenance failed");
        }
        let mut state = disk_maintenance_state()
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        state.running = false;
        let should_rescan = cache_maintenance_due(
            state.writes_since_scan,
            state.last_scan.map(|scan| scan.elapsed()),
        );
        drop(state);
        if should_rescan {
            maybe_start_disk_maintenance();
        }
    });
}

fn note_cache_write() {
    {
        let mut state = disk_maintenance_state()
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        state.writes_since_scan = state.writes_since_scan.saturating_add(1);
    }
    maybe_start_disk_maintenance();
}

fn maintain_disk_cache() -> std::io::Result<()> {
    let root = cache_root();
    std::fs::create_dir_all(&root)?;
    let mut files = Vec::new();
    let now = SystemTime::now();

    for shard in std::fs::read_dir(&root)?.flatten() {
        if !shard.path().is_dir() {
            continue;
        }
        for file in std::fs::read_dir(shard.path())?.flatten() {
            let path = file.path();
            let Ok(metadata) = file.metadata() else {
                continue;
            };
            let modified = metadata.modified().unwrap_or(SystemTime::UNIX_EPOCH);
            if now.duration_since(modified).unwrap_or_default() > DISK_TTL {
                let _ = std::fs::remove_file(path);
            } else {
                files.push((modified, metadata.len(), path));
            }
        }
    }

    let mut total = files.iter().map(|(_, size, _)| *size).sum::<u64>();
    if total <= DISK_CAPACITY_BYTES {
        return Ok(());
    }
    files.sort_unstable_by_key(|(modified, _, _)| *modified);
    for (_, size, path) in files {
        if total <= DISK_CAPACITY_BYTES {
            break;
        }
        if std::fs::remove_file(path).is_ok() {
            total = total.saturating_sub(size);
        }
    }
    Ok(())
}

fn notify_ui_refresh(url: String) {
    REFRESH_URLS
        .get_or_init(|| Mutex::new(HashSet::new()))
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .insert(url);

    if REFRESH_PENDING
        .compare_exchange(false, true, Ordering::AcqRel, Ordering::Relaxed)
        .is_err()
    {
        return;
    }

    tokio::spawn(async {
        tokio::time::sleep(Duration::from_millis(50)).await;
        dispatch_ui_refresh();
    });
}

struct RefreshFinishGuard;

impl Drop for RefreshFinishGuard {
    fn drop(&mut self) {
        finish_ui_refresh();
    }
}

fn dispatch_ui_refresh() {
    let urls = drain_refresh_urls();
    if urls.is_empty() {
        finish_ui_refresh();
        return;
    }
    let Some(callback) = REFRESH_CALLBACK.get().cloned() else {
        finish_ui_refresh();
        return;
    };
    let result = slint::invoke_from_event_loop(move || {
        let _finish = RefreshFinishGuard;
        callback(urls);
    });
    if let Err(error) = result {
        tracing::error!(%error, "could not enqueue image refresh on the Slint event loop");
        finish_ui_refresh();
    }
}

fn drain_refresh_urls() -> Vec<String> {
    REFRESH_URLS
        .get_or_init(|| Mutex::new(HashSet::new()))
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .drain()
        .collect()
}

fn finish_ui_refresh() {
    REFRESH_PENDING.store(false, Ordering::Release);
    let has_pending_urls = !REFRESH_URLS
        .get_or_init(|| Mutex::new(HashSet::new()))
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .is_empty();
    if has_pending_urls
        && REFRESH_PENDING
            .compare_exchange(false, true, Ordering::AcqRel, Ordering::Relaxed)
            .is_ok()
    {
        dispatch_ui_refresh();
    }
}

#[cfg(test)]
mod tests {
    use super::{
        DISK_MAINTENANCE_MAX_INTERVAL, DISK_MAINTENANCE_MIN_INTERVAL,
        DISK_MAINTENANCE_WRITE_THRESHOLD, MAX_QUEUED_FETCHES, MAX_RESPONSE_BYTES,
        MEMORY_CAPACITY_BYTES, REQUIRED_IMAGE_CAPACITY_BYTES, REQUIRED_IMAGE_IDLE_TTL, Rgba8Pixel,
        SharedPixelBuffer, cache_maintenance_due, cache_path_in, decode_image,
        fetch_queue_has_capacity, required_image_cache, sanitized_url_for_log,
    };
    use image::ImageEncoder as _;
    use std::time::Duration;

    #[test]
    fn cache_path_is_stable_and_sharded() {
        let root = std::path::Path::new("cache-test-root");
        let first = cache_path_in(root, "https://example.com/poster.jpg");
        let second = cache_path_in(root, "https://example.com/poster.jpg");
        assert_eq!(first, second);
        let shard = first
            .parent()
            .and_then(|path| path.file_name())
            .and_then(|name| name.to_str())
            .expect("shard directory");
        assert_eq!(shard.len(), 2);
        assert_eq!(first.parent().and_then(|path| path.parent()), Some(root));
    }

    #[test]
    fn response_limit_is_not_unbounded() {
        const { assert!(MAX_RESPONSE_BYTES <= 32 * 1024 * 1024) }
    }

    #[test]
    fn disk_maintenance_is_throttled_but_bounded_for_long_sessions() {
        assert!(cache_maintenance_due(0, None));
        assert!(!cache_maintenance_due(0, Some(Duration::from_secs(1))));
        assert!(!cache_maintenance_due(
            DISK_MAINTENANCE_WRITE_THRESHOLD,
            Some(DISK_MAINTENANCE_MIN_INTERVAL - Duration::from_secs(1))
        ));
        assert!(cache_maintenance_due(
            DISK_MAINTENANCE_WRITE_THRESHOLD,
            Some(DISK_MAINTENANCE_MIN_INTERVAL)
        ));
        assert!(!cache_maintenance_due(
            0,
            Some(DISK_MAINTENANCE_MAX_INTERVAL - Duration::from_secs(1))
        ));
        assert!(cache_maintenance_due(
            0,
            Some(DISK_MAINTENANCE_MAX_INTERVAL)
        ));
    }

    #[test]
    fn fetch_queue_rejects_work_beyond_its_bound() {
        assert!(fetch_queue_has_capacity(0));
        assert!(fetch_queue_has_capacity(MAX_QUEUED_FETCHES - 1));
        assert!(!fetch_queue_has_capacity(MAX_QUEUED_FETCHES));
    }

    #[test]
    fn decoded_cache_has_a_small_base_and_temporary_growth_window() {
        assert_eq!(MEMORY_CAPACITY_BYTES, 24 * 1024 * 1024);
        assert_eq!(REQUIRED_IMAGE_CAPACITY_BYTES, 48 * 1024 * 1024);
        assert!(!REQUIRED_IMAGE_IDLE_TTL.is_zero());
    }

    #[test]
    fn required_decoded_image_cache_uses_the_balanced_policy() {
        let policy = required_image_cache().policy();

        assert_eq!(policy.max_capacity(), Some(REQUIRED_IMAGE_CAPACITY_BYTES));
        assert_eq!(policy.time_to_idle(), Some(REQUIRED_IMAGE_IDLE_TTL));
    }

    #[test]
    fn rgba_images_decode_directly_into_the_slint_buffer() {
        let source = [255, 0, 0, 255, 0, 128, 255, 64];
        let mut encoded = Vec::new();
        image::codecs::png::PngEncoder::new(&mut encoded)
            .write_image(&source, 2, 1, image::ExtendedColorType::Rgba8)
            .expect("encode fixture");

        let decoded = decode_image(&encoded).expect("decode fixture");
        assert_eq!((decoded.width(), decoded.height()), (2, 1));
        assert_eq!(decoded.as_bytes(), source);
    }

    #[test]
    fn opaque_rgb_images_widen_to_rgba_with_full_alpha() {
        let source = [255, 0, 0, 0, 128, 255];
        let mut encoded = Vec::new();
        image::codecs::png::PngEncoder::new(&mut encoded)
            .write_image(&source, 2, 1, image::ExtendedColorType::Rgb8)
            .expect("encode fixture");

        let decoded = decode_image(&encoded).expect("decode fixture");
        assert_eq!((decoded.width(), decoded.height()), (2, 1));
        // RGB pixels are preserved and every alpha byte is opaque.
        assert_eq!(decoded.as_bytes(), [255, 0, 0, 255, 0, 128, 255, 255]);
    }

    #[test]
    fn logged_image_urls_hide_paths_and_queries() {
        let logged = sanitized_url_for_log(
            "https://user:secret@example.com/poster/account-id.jpg?token=private",
        );

        assert_eq!(logged, "https://example.com/<redacted>");
        assert!(!logged.contains("secret") && !logged.contains("private"));
    }

    #[test]
    fn completed_images_are_retained_until_ui_refresh_consumes_them() {
        let buffer = SharedPixelBuffer::<Rgba8Pixel>::new(2, 2);
        let url = "https://example.com/recent-completed-poster.jpg";
        super::remember_recent_image(url, &buffer);
        assert!(super::take_recent_image(url).is_some());
        assert!(super::take_recent_image(url).is_none());
    }

    #[test]
    fn negative_cache_backoff_separates_404_client_and_transient_errors() {
        use super::{FetchFailureKind, failure_backoff_seconds};
        assert_eq!(failure_backoff_seconds(FetchFailureKind::NotFound, 1), 1800);
        assert_eq!(
            failure_backoff_seconds(FetchFailureKind::ClientError, 1),
            300
        );
        assert_eq!(failure_backoff_seconds(FetchFailureKind::Transient, 1), 2);
        assert_eq!(failure_backoff_seconds(FetchFailureKind::Transient, 4), 16);
        assert_eq!(failure_backoff_seconds(FetchFailureKind::Transient, 9), 64);
    }
}
