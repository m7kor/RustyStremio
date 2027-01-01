use std::{
    collections::HashMap,
    path::{Component, Path, PathBuf},
    sync::{
        Arc,
        atomic::{AtomicU64, Ordering},
    },
    time::Duration,
};

use credential_store::{CredentialError, CredentialRef, CredentialStore, SecretKind, SecretValue};
use futures::StreamExt;
use reqwest::{
    Client, StatusCode,
    header::{CONTENT_RANGE, RANGE},
};
use serde::{Deserialize, Serialize};
use slint::ComponentHandle;
use tokio::{
    io::AsyncWriteExt,
    sync::{Mutex, Semaphore, watch},
    task::JoinHandle,
};
use tokio_util::sync::CancellationToken;

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum DownloadState {
    Queued,
    Resolving,
    Downloading,
    Paused,
    Completed,
    Failed,
    Cancelled,
}

impl DownloadState {
    fn as_db(self) -> &'static str {
        match self {
            Self::Queued => "queued",
            Self::Resolving => "resolving",
            Self::Downloading => "downloading",
            Self::Paused => "paused",
            Self::Completed => "completed",
            Self::Failed => "failed",
            Self::Cancelled => "cancelled",
        }
    }
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum DownloadSourceKind {
    DirectHttp,
    EmbeddedServer,
}

impl DownloadSourceKind {
    fn as_db(self) -> &'static str {
        match self {
            Self::DirectHttp => "direct-http",
            Self::EmbeddedServer => "embedded-server",
        }
    }
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct DownloadSource {
    pub url: String,
    pub headers: Vec<(String, String)>,
    pub kind: DownloadSourceKind,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct DownloadJob {
    pub id: String,
    pub profile_id: String,
    pub title: String,
    pub filename: String,
    pub destination: PathBuf,
    pub state: DownloadState,
    pub source_kind: DownloadSourceKind,
    pub credential_ref: CredentialRef,
    pub bytes_downloaded: u64,
    pub bytes_total: Option<u64>,
    pub error_code: Option<String>,
    pub created_at: i64,
    pub updated_at: i64,
}

#[derive(Clone, Debug)]
pub struct DownloadProgress {
    pub job_id: String,
    pub state: DownloadState,
    pub bytes_downloaded: u64,
    pub bytes_total: Option<u64>,
}

#[derive(Clone, Debug, Eq, PartialEq, thiserror::Error)]
pub enum DownloadError {
    #[error("download source is invalid")]
    InvalidSource,
    #[error("download destination is invalid")]
    InvalidDestination,
    #[error("credential vault operation failed: {0}")]
    Credential(#[from] CredentialError),
    #[error("download database operation failed")]
    Database,
    #[error("download network operation failed")]
    Network,
    #[error("download ended before all bytes were received")]
    Incomplete,
    #[error("server does not support safe download resumption")]
    RangeUnsupported,
    #[error("download filesystem operation failed")]
    Filesystem,
    #[error("download job does not exist")]
    Missing,
    #[error("download is still active; cancel it before deleting")]
    Active,
}

struct ActiveDownload {
    cancellation: CancellationToken,
    task: JoinHandle<()>,
}

#[derive(Clone)]
pub struct DownloadManager {
    credentials: Arc<dyn CredentialStore>,
    client: Client,
    permits: Arc<Semaphore>,
    active: Arc<Mutex<HashMap<String, ActiveDownload>>>,
    progress: watch::Sender<Option<DownloadProgress>>,
    bandwidth_limit: Arc<AtomicU64>,
    bandwidth_gate: Arc<Mutex<std::time::Instant>>,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum TransferOutcome {
    Paused {
        downloaded: u64,
    },
    Completed {
        downloaded: u64,
        bytes_total: Option<u64>,
    },
}

const IDLE_READ_TIMEOUT: Duration = Duration::from_secs(60);
const PROGRESS_PERSIST_BYTES: u64 = 1024 * 1024;
const PROGRESS_PERSIST_INTERVAL: Duration = Duration::from_millis(500);

fn should_persist_progress(bytes_delta: u64, elapsed: Duration) -> bool {
    bytes_delta >= PROGRESS_PERSIST_BYTES || elapsed >= PROGRESS_PERSIST_INTERVAL
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum ResponsePlan {
    Resume { resume_from: u64, bytes_total: u64 },
    FullBody { bytes_total: Option<u64> },
    RetryFresh,
}

#[async_trait::async_trait]
trait TransferControl: Send {
    async fn throttle(&mut self, bytes: u64, cancellation: &CancellationToken) -> bool;
    async fn progress(
        &mut self,
        downloaded: u64,
        bytes_total: Option<u64>,
        persist: bool,
    ) -> Result<(), DownloadError>;
}

struct JobTransfer<'a> {
    manager: &'a DownloadManager,
    job_id: &'a str,
}

#[async_trait::async_trait]
impl TransferControl for JobTransfer<'_> {
    async fn throttle(&mut self, bytes: u64, cancellation: &CancellationToken) -> bool {
        self.manager.throttle(bytes, cancellation).await
    }

    async fn progress(
        &mut self,
        downloaded: u64,
        bytes_total: Option<u64>,
        persist: bool,
    ) -> Result<(), DownloadError> {
        if persist {
            update_progress(
                self.job_id,
                DownloadState::Downloading,
                downloaded,
                bytes_total,
            )
            .await?;
            // The downloads UI projects from the database, so only wake it
            // after a persisted progress update instead of on every chunk.
            let _ = self.manager.progress.send(Some(DownloadProgress {
                job_id: self.job_id.to_owned(),
                state: DownloadState::Downloading,
                bytes_downloaded: downloaded,
                bytes_total,
            }));
        }
        Ok(())
    }
}

/// Decides how to consume a response without touching the existing `.part`
/// file. Invalid/ignored range responses fall back to a clean full request
/// instead of corrupting a resumed file or failing permanently.
fn resolve_response_plan(
    requested_resume: u64,
    status: StatusCode,
    content_length: Option<u64>,
    content_range: Option<&str>,
) -> Result<ResponsePlan, DownloadError> {
    if requested_resume > 0 {
        if status == StatusCode::PARTIAL_CONTENT {
            let parsed = content_range.and_then(parse_content_range);
            let valid = parsed.and_then(|(start, end, total)| {
                let total = total?;
                (start == requested_resume
                    && end >= start
                    && end < total
                    && content_length.is_none_or(|length| length == end - start + 1))
                .then_some(ResponsePlan::Resume {
                    resume_from: requested_resume,
                    bytes_total: total,
                })
            });
            return Ok(valid.unwrap_or(ResponsePlan::RetryFresh));
        }
        if status == StatusCode::OK || status == StatusCode::RANGE_NOT_SATISFIABLE {
            return Ok(if status == StatusCode::OK {
                ResponsePlan::FullBody {
                    bytes_total: content_length,
                }
            } else {
                ResponsePlan::RetryFresh
            });
        }
        if status.is_success() {
            return Ok(ResponsePlan::RetryFresh);
        }
        return Err(DownloadError::Network);
    }

    if status == StatusCode::PARTIAL_CONTENT {
        let Some((start, end, total)) = content_range.and_then(parse_content_range) else {
            return Err(DownloadError::RangeUnsupported);
        };
        let Some(total) = total else {
            return Err(DownloadError::RangeUnsupported);
        };
        if start != 0
            || end < start
            || end >= total
            || content_length.is_some_and(|length| length != end - start + 1)
        {
            return Err(DownloadError::RangeUnsupported);
        }
        return Ok(ResponsePlan::FullBody {
            bytes_total: Some(total),
        });
    }
    if status.is_success() {
        return Ok(ResponsePlan::FullBody {
            bytes_total: content_length,
        });
    }
    Err(DownloadError::Network)
}

async fn send_download_request(
    client: &Client,
    source: &DownloadSource,
    resume_from: Option<u64>,
    cancellation: &CancellationToken,
) -> Result<Option<reqwest::Response>, DownloadError> {
    let mut request = client.get(&source.url);
    for (name, value) in &source.headers {
        request = request.header(name, value);
    }
    if let Some(resume_from) = resume_from {
        request = request.header(RANGE, format!("bytes={resume_from}-"));
    }
    tokio::select! {
        _ = cancellation.cancelled() => Ok(None),
        response = request.send() => response.map(Some).map_err(|_| DownloadError::Network),
    }
}

async fn request_with_plan(
    client: &Client,
    source: &DownloadSource,
    initial_resume: u64,
    cancellation: &CancellationToken,
) -> Result<Option<(reqwest::Response, ResponsePlan)>, DownloadError> {
    let Some(response) = send_download_request(
        client,
        source,
        (initial_resume > 0).then_some(initial_resume),
        cancellation,
    )
    .await?
    else {
        return Ok(None);
    };
    let content_range = response
        .headers()
        .get(CONTENT_RANGE)
        .and_then(|value| value.to_str().ok())
        .map(ToOwned::to_owned);
    let plan = resolve_response_plan(
        initial_resume,
        response.status(),
        response.content_length(),
        content_range.as_deref(),
    )?;
    if !matches!(plan, ResponsePlan::RetryFresh) {
        return Ok(Some((response, plan)));
    }

    drop(response);
    let Some(fresh) = send_download_request(client, source, None, cancellation).await? else {
        return Ok(None);
    };
    let content_range = fresh
        .headers()
        .get(CONTENT_RANGE)
        .and_then(|value| value.to_str().ok())
        .map(ToOwned::to_owned);
    let plan = resolve_response_plan(
        0,
        fresh.status(),
        fresh.content_length(),
        content_range.as_deref(),
    )?;
    if matches!(plan, ResponsePlan::RetryFresh) {
        return Err(DownloadError::RangeUnsupported);
    }
    Ok(Some((fresh, plan)))
}

async fn execute_download<C: TransferControl>(
    client: &Client,
    source: &DownloadSource,
    part_path: &Path,
    destination: &Path,
    cancellation: &CancellationToken,
    control: &mut C,
) -> Result<TransferOutcome, DownloadError> {
    let initial_resume = match tokio::fs::metadata(part_path).await {
        Ok(metadata) => metadata.len(),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => 0,
        Err(_) => return Err(DownloadError::Filesystem),
    };
    let Some((response, plan)) =
        request_with_plan(client, source, initial_resume, cancellation).await?
    else {
        return Ok(TransferOutcome::Paused {
            downloaded: initial_resume,
        });
    };
    let (resume_from, bytes_total, truncate) = match plan {
        ResponsePlan::Resume {
            resume_from,
            bytes_total,
        } => (resume_from, Some(bytes_total), false),
        ResponsePlan::FullBody { bytes_total } => (0, bytes_total, true),
        ResponsePlan::RetryFresh => return Err(DownloadError::RangeUnsupported),
    };
    control.progress(resume_from, bytes_total, true).await?;
    let outcome = transfer_response_to_part(
        response,
        part_path,
        resume_from,
        bytes_total,
        truncate,
        cancellation,
        control,
    )
    .await?;
    if let TransferOutcome::Completed { downloaded, .. } = outcome {
        let metadata = tokio::fs::metadata(part_path)
            .await
            .map_err(|_| DownloadError::Filesystem)?;
        if metadata.len() != downloaded {
            return Err(DownloadError::Incomplete);
        }
        tokio::fs::rename(part_path, destination)
            .await
            .map_err(|_| DownloadError::Filesystem)?;
    }
    Ok(outcome)
}

/// Streams a response body into the `.part` file and returns only after the
/// on-disk byte count matches any declared `Content-Length`/`Content-Range`
/// total. A truncated body returns `Incomplete` and leaves the partial file
/// intact for a later ranged resume; only a fully verified body reports
/// `Completed`.
async fn transfer_response_to_part<C: TransferControl>(
    response: reqwest::Response,
    part_path: &Path,
    resume_from: u64,
    bytes_total: Option<u64>,
    truncate: bool,
    cancellation: &CancellationToken,
    control: &mut C,
) -> Result<TransferOutcome, DownloadError> {
    let mut options = tokio::fs::OpenOptions::new();
    options.create(true).write(true);
    if truncate {
        options.truncate(true);
    } else {
        options.append(true);
    }
    let mut file = options
        .open(part_path)
        .await
        .map_err(|_| DownloadError::Filesystem)?;
    let mut downloaded = resume_from;
    let mut last_persisted_bytes = downloaded;
    let mut last_persisted_at = std::time::Instant::now();
    let mut stream = response.bytes_stream();
    loop {
        if cancellation.is_cancelled() {
            file.flush().await.map_err(|_| DownloadError::Filesystem)?;
            control.progress(downloaded, bytes_total, true).await?;
            return Ok(TransferOutcome::Paused { downloaded });
        }
        let chunk = tokio::select! {
            biased;
            _ = cancellation.cancelled() => {
                file.flush().await.map_err(|_| DownloadError::Filesystem)?;
                control.progress(downloaded, bytes_total, true).await?;
                return Ok(TransferOutcome::Paused { downloaded });
            }
            next = tokio::time::timeout(IDLE_READ_TIMEOUT, stream.next()) => {
                match next {
                    Ok(Some(chunk)) => chunk.map_err(|_| DownloadError::Network)?,
                    Ok(None) => break,
                    Err(_) => return Err(DownloadError::Network),
                }
            }
        };
        if let Some(total) = bytes_total
            && downloaded.saturating_add(chunk.len() as u64) > total
        {
            return Err(DownloadError::Incomplete);
        }
        if !control.throttle(chunk.len() as u64, cancellation).await {
            file.flush().await.map_err(|_| DownloadError::Filesystem)?;
            control.progress(downloaded, bytes_total, true).await?;
            return Ok(TransferOutcome::Paused { downloaded });
        }
        file.write_all(&chunk)
            .await
            .map_err(|_| DownloadError::Filesystem)?;
        downloaded = downloaded.saturating_add(chunk.len() as u64);
        let bytes_delta = downloaded.saturating_sub(last_persisted_bytes);
        let persist = should_persist_progress(bytes_delta, last_persisted_at.elapsed());
        control.progress(downloaded, bytes_total, persist).await?;
        if persist {
            last_persisted_bytes = downloaded;
            last_persisted_at = std::time::Instant::now();
        }
    }
    file.flush().await.map_err(|_| DownloadError::Filesystem)?;
    if let Some(total) = bytes_total
        && downloaded != total
    {
        return Err(DownloadError::Incomplete);
    }
    file.sync_all()
        .await
        .map_err(|_| DownloadError::Filesystem)?;
    drop(file);
    Ok(TransferOutcome::Completed {
        downloaded,
        bytes_total: bytes_total.or(Some(downloaded)),
    })
}

pub async fn list_jobs(profile_id: &str) -> Result<Vec<DownloadJob>, DownloadError> {
    let conn = crate::db::get_conn()
        .await
        .map_err(|_| DownloadError::Database)?;
    let mut rows = conn
        .query(
            "SELECT id, profile_id, title, filename, destination, state, source_kind,
                    credential_ref, bytes_downloaded, bytes_total, error_code, created_at, updated_at
             FROM download_jobs WHERE profile_id = ? ORDER BY created_at DESC",
            [profile_id],
        )
        .await
        .map_err(|_| DownloadError::Database)?;
    let mut jobs = Vec::new();
    while let Some(row) = rows.next().await.map_err(|_| DownloadError::Database)? {
        jobs.push(job_from_row(&row)?);
    }
    Ok(jobs)
}

pub async fn job(job_id: &str) -> Result<DownloadJob, DownloadError> {
    load_job(job_id).await
}

pub fn setup_ui_callbacks(
    ui: &crate::MainWindow,
    manager: Arc<DownloadManager>,
    playback: Option<crate::mpv_integration::NativePlaybackBridge>,
    navigation: crate::NavigationController,
) {
    let refresh = |ui: &crate::MainWindow| {
        ui.set_downloads_loading(true);
        tokio::spawn(project_active_profile(ui.as_weak()));
    };
    refresh(ui);
    ui.on_downloads_refresh({
        let weak = ui.as_weak();
        move || {
            if let Some(ui) = weak.upgrade() {
                ui.set_downloads_loading(true);
            }
            tokio::spawn(project_active_profile(weak.clone()));
        }
    });
    ui.on_downloads_pause({
        let manager = manager.clone();
        let weak = ui.as_weak();
        move |job_id| {
            let manager = manager.clone();
            let weak = weak.clone();
            let job_id = job_id.to_string();
            tokio::spawn(async move {
                if let Err(error) = manager.pause(&job_id).await {
                    set_downloads_error(&weak, error.to_string());
                }
                project_active_profile(weak).await;
            });
        }
    });
    ui.on_downloads_resume({
        let manager = manager.clone();
        let weak = ui.as_weak();
        move |job_id| {
            let manager = manager.clone();
            let weak = weak.clone();
            let job_id = job_id.to_string();
            tokio::spawn(async move {
                if let Err(error) = manager.resume(&job_id).await {
                    set_downloads_error(&weak, error.to_string());
                }
                project_active_profile(weak).await;
            });
        }
    });
    ui.on_downloads_cancel({
        let manager = manager.clone();
        let weak = ui.as_weak();
        move |job_id| {
            let manager = manager.clone();
            let weak = weak.clone();
            let job_id = job_id.to_string();
            tokio::spawn(async move {
                if let Err(error) = manager.cancel(&job_id).await {
                    set_downloads_error(&weak, error.to_string());
                }
                project_active_profile(weak).await;
            });
        }
    });
    ui.on_downloads_delete({
        let manager = manager.clone();
        let weak = ui.as_weak();
        move |job_id| {
            let manager = manager.clone();
            let weak = weak.clone();
            let job_id = job_id.to_string();
            tokio::spawn(async move {
                if let Err(error) = manager.delete(&job_id).await {
                    set_downloads_error(&weak, error.to_string());
                }
                project_active_profile(weak).await;
            });
        }
    });
    ui.on_downloads_reveal({
        let weak = ui.as_weak();
        move |job_id| {
            let weak = weak.clone();
            let job_id = job_id.to_string();
            tokio::spawn(async move {
                match job(&job_id).await {
                    Ok(job) => {
                        if let Err(error) = reveal_in_file_manager(&job.destination) {
                            set_downloads_error(&weak, error);
                        }
                    }
                    Err(error) => {
                        set_downloads_error(&weak, error.to_string());
                    }
                }
            });
        }
    });
    let playback_for_jobs = playback.clone();
    ui.on_downloads_play({
        let weak = ui.as_weak();
        move |job_id| {
            let weak = weak.clone();
            let playback = playback_for_jobs.clone();
            let navigation = navigation.clone();
            let job_id = job_id.to_string();
            tokio::spawn(async move {
                match job(&job_id).await {
                    Ok(job) if job.state == DownloadState::Completed => {
                        let _ = slint::invoke_from_event_loop(move || {
                            if let (Some(ui), Some(playback)) = (weak.upgrade(), playback) {
                                playback.play_local_file(
                                    &ui,
                                    &navigation,
                                    &job.destination,
                                    &job.title,
                                );
                            }
                        });
                    }
                    Ok(_) => {}
                    Err(error) => {
                        set_downloads_error(&weak, error.to_string());
                    }
                }
            });
        }
    });
    if let Some(playback) = playback {
        ui.on_player_download_video({
            let manager = manager.clone();
            let playback = playback.clone();
            let weak = ui.as_weak();
            move || {
                let Some(source_url) = playback.current_source() else {
                    return;
                };
                let title = weak
                    .upgrade()
                    .map(|ui| ui.get_player_title().to_string())
                    .filter(|title| !title.is_empty())
                    .unwrap_or_else(|| "Stremio download".to_owned());
                enqueue_player_source(
                    manager.clone(),
                    weak.clone(),
                    source_url,
                    title,
                    DownloadSourceKind::DirectHttp,
                    None,
                );
            }
        });
        ui.on_player_download_subs({
            let manager = manager.clone();
            let playback = playback.clone();
            let weak = ui.as_weak();
            move || {
                let Some(source_url) = playback.current_external_subtitle() else {
                    return;
                };
                let title = weak
                    .upgrade()
                    .map(|ui| ui.get_player_title().to_string())
                    .filter(|title| !title.is_empty())
                    .unwrap_or_else(|| "Stremio subtitles".to_owned());
                enqueue_player_source(
                    manager.clone(),
                    weak.clone(),
                    source_url,
                    title,
                    DownloadSourceKind::DirectHttp,
                    Some("srt"),
                );
            }
        });
    }
}

fn enqueue_player_source(
    manager: Arc<DownloadManager>,
    ui_weak: slint::Weak<crate::MainWindow>,
    source_url: String,
    title: String,
    kind: DownloadSourceKind,
    forced_extension: Option<&'static str>,
) {
    tokio::spawn(async move {
        let result = async {
            let profile_id = crate::profiles::active_profile_id()
                .await
                .map_err(|_| DownloadError::Database)?;
            let extension = forced_extension
                .map(ToOwned::to_owned)
                .or_else(|| {
                    url::Url::parse(&source_url).ok().and_then(|url| {
                        Path::new(url.path())
                            .extension()
                            .and_then(|value| value.to_str())
                            .filter(|value| value.len() <= 8)
                            .map(ToOwned::to_owned)
                    })
                })
                .unwrap_or_else(|| "mp4".to_owned());
            manager
                .enqueue(
                    profile_id.as_str(),
                    &title,
                    &format!("{title}.{extension}"),
                    crate::paths::get().downloads(),
                    DownloadSource {
                        url: source_url,
                        headers: Vec::new(),
                        kind,
                    },
                )
                .await?;
            Ok::<(), DownloadError>(())
        }
        .await;
        match result {
            Ok(()) => {
                crate::toast::success_weak(ui_weak.clone(), "Download queued");
            }
            Err(error) => {
                crate::toast::error_weak(ui_weak.clone(), error.to_string());
            }
        }
        project_active_profile(ui_weak).await;
    });
}

fn reveal_in_file_manager(path: &Path) -> Result<(), String> {
    #[cfg(target_os = "windows")]
    {
        if path.exists() {
            std::process::Command::new("explorer.exe")
                .arg(format!("/select,{}", path.display()))
                .spawn()
                .map_err(|error| error.to_string())?;
            return Ok(());
        }
    }
    // Always open the containing directory rather than the downloaded file
    // itself so clicking Reveal never executes `.exe`/`.bat`/`.ps1`/`.sh` files.
    let dir = path.parent().unwrap_or(path);
    open::that_detached(dir).map_err(|error| error.to_string())
}

fn set_downloads_error(ui_weak: &slint::Weak<crate::MainWindow>, message: String) {
    let weak = ui_weak.clone();
    let _ = slint::invoke_from_event_loop(move || {
        if let Some(ui) = weak.upgrade() {
            ui.set_downloads_error(message.into());
        }
    });
}

pub async fn project_active_profile(ui_weak: slint::Weak<crate::MainWindow>) {
    let result = async {
        let profile_id = crate::profiles::active_profile_id()
            .await
            .map_err(|_| DownloadError::Database)?;
        list_jobs(profile_id.as_str()).await
    }
    .await;
    let (items, error) = match result {
        Ok(jobs) => (
            jobs.into_iter()
                .map(|job| {
                    let progress = job
                        .bytes_total
                        .filter(|total| *total > 0)
                        .map(|total| job.bytes_downloaded as f32 / total as f32)
                        .unwrap_or_default()
                        .clamp(0.0, 1.0);
                    let status = match job.state {
                        DownloadState::Queued => "Queued".to_owned(),
                        DownloadState::Resolving => "Resolving source…".to_owned(),
                        DownloadState::Downloading => format!(
                            "{} / {}",
                            format_bytes(job.bytes_downloaded),
                            job.bytes_total
                                .map(format_bytes)
                                .unwrap_or_else(|| "Unknown".to_owned())
                        ),
                        DownloadState::Paused => "Paused".to_owned(),
                        DownloadState::Completed => "Completed".to_owned(),
                        DownloadState::Failed => format!(
                            "Failed: {}",
                            job.error_code.as_deref().unwrap_or("unknown error")
                        ),
                        DownloadState::Cancelled => "Cancelled".to_owned(),
                    };
                    crate::DownloadItem {
                        id: job.id.into(),
                        title: job.title.into(),
                        filename: job.filename.into(),
                        destination: job.destination.to_string_lossy().into_owned().into(),
                        status: status.into(),
                        progress,
                        can_pause: matches!(
                            job.state,
                            DownloadState::Queued
                                | DownloadState::Resolving
                                | DownloadState::Downloading
                        ),
                        can_resume: matches!(
                            job.state,
                            DownloadState::Paused
                                | DownloadState::Failed
                                | DownloadState::Cancelled
                        ),
                        can_play: job.state == DownloadState::Completed,
                        can_cancel: matches!(
                            job.state,
                            DownloadState::Queued
                                | DownloadState::Resolving
                                | DownloadState::Downloading
                                | DownloadState::Paused
                        ),
                        can_delete: matches!(
                            job.state,
                            DownloadState::Completed
                                | DownloadState::Failed
                                | DownloadState::Cancelled
                        ),
                    }
                })
                .collect::<Vec<_>>(),
            None,
        ),
        Err(error) => (Vec::new(), Some(error.to_string())),
    };
    let _ = slint::invoke_from_event_loop(move || {
        if let Some(ui) = ui_weak.upgrade() {
            ui.set_download_items(slint::ModelRc::new(slint::VecModel::from(items)));
            ui.set_downloads_error(error.unwrap_or_default().into());
            ui.set_downloads_loading(false);
        }
    });
}

impl DownloadManager {
    pub fn new(credentials: Arc<dyn CredentialStore>, concurrency: usize) -> Self {
        // Do not set a total request `.timeout()`: large video downloads legitimately
        // run for much longer than 30s. Idle reads are bounded per chunk below.
        let client = Client::builder()
            .connect_timeout(Duration::from_secs(15))
            .user_agent("Stremio-Native/1")
            .build()
            .unwrap_or_default();
        let (progress, _) = watch::channel(None);
        Self {
            credentials,
            client,
            permits: Arc::new(Semaphore::new(concurrency.max(1))),
            active: Arc::new(Mutex::new(HashMap::new())),
            progress,
            bandwidth_limit: Arc::new(AtomicU64::new(0)),
            bandwidth_gate: Arc::new(Mutex::new(std::time::Instant::now())),
        }
    }

    pub fn set_bandwidth_limit(&self, bytes_per_second: Option<u64>) {
        self.bandwidth_limit
            .store(bytes_per_second.unwrap_or_default(), Ordering::Release);
    }

    pub fn subscribe(&self) -> watch::Receiver<Option<DownloadProgress>> {
        self.progress.subscribe()
    }

    pub async fn resume_profile(&self, profile_id: &str) -> Result<(), DownloadError> {
        for mut job in list_jobs(profile_id).await? {
            if matches!(
                job.state,
                DownloadState::Queued | DownloadState::Resolving | DownloadState::Downloading
            ) {
                job.state = DownloadState::Queued;
                update_state(&job.id, DownloadState::Queued, None).await?;
                self.start(job).await;
            }
        }
        Ok(())
    }

    pub async fn pause_profile(&self, profile_id: &str) -> Result<(), DownloadError> {
        for job in list_jobs(profile_id).await? {
            if matches!(
                job.state,
                DownloadState::Queued | DownloadState::Resolving | DownloadState::Downloading
            ) {
                self.pause(&job.id).await?;
            }
        }
        Ok(())
    }

    pub async fn enqueue(
        &self,
        profile_id: &str,
        title: &str,
        suggested_filename: &str,
        destination_dir: &Path,
        source: DownloadSource,
    ) -> Result<DownloadJob, DownloadError> {
        let url = url::Url::parse(&source.url).map_err(|_| DownloadError::InvalidSource)?;
        if !matches!(url.scheme(), "http" | "https") {
            return Err(DownloadError::InvalidSource);
        }
        if !destination_dir.is_absolute() {
            return Err(DownloadError::InvalidDestination);
        }
        tokio::fs::create_dir_all(destination_dir)
            .await
            .map_err(|_| DownloadError::Filesystem)?;
        let filename = sanitize_filename(suggested_filename);
        let destination = reserve_unique_destination(destination_dir, &filename).await?;
        let id = uuid::Uuid::new_v4().to_string();
        let credential_ref = CredentialRef::new(format!("download-source/{id}"))?;
        let source_json = serde_json::to_vec(&source).map_err(|_| DownloadError::InvalidSource)?;
        if let Err(error) = self
            .credentials
            .put(
                &credential_ref,
                SecretKind::DownloadSource,
                SecretValue::new(source_json),
            )
            .await
        {
            let _ = tokio::fs::remove_file(part_path(&destination)).await;
            return Err(error.into());
        }
        let now = chrono::Utc::now().timestamp();
        let job = DownloadJob {
            id,
            profile_id: profile_id.to_owned(),
            title: title.trim().chars().take(240).collect(),
            filename,
            destination,
            state: DownloadState::Queued,
            source_kind: source.kind,
            credential_ref,
            bytes_downloaded: 0,
            bytes_total: None,
            error_code: None,
            created_at: now,
            updated_at: now,
        };
        if let Err(error) = persist_new_job(&job).await {
            let _ = self.credentials.delete(&job.credential_ref).await;
            let _ = tokio::fs::remove_file(part_path(&job.destination)).await;
            return Err(error);
        }
        self.start(job.clone()).await;
        Ok(job)
    }

    pub async fn pause(&self, job_id: &str) -> Result<(), DownloadError> {
        if let Some(active) = self.active.lock().await.remove(job_id) {
            active.cancellation.cancel();
            let _ = active.task.await;
        }
        update_state(job_id, DownloadState::Paused, None).await
    }

    pub async fn resume(&self, job_id: &str) -> Result<(), DownloadError> {
        let mut job = load_job(job_id).await?;
        if job.state == DownloadState::Completed {
            return Ok(());
        }
        job.state = DownloadState::Queued;
        update_state(job_id, DownloadState::Queued, None).await?;
        self.start(job).await;
        Ok(())
    }

    pub async fn cancel(&self, job_id: &str) -> Result<(), DownloadError> {
        if let Some(active) = self.active.lock().await.remove(job_id) {
            active.cancellation.cancel();
            let _ = active.task.await;
        }
        // Cancellation is final: drop the stored source (which may contain
        // auth headers) and any partial bytes instead of leaking them.
        if let Ok(job) = load_job(job_id).await {
            let _ = self.credentials.delete(&job.credential_ref).await;
            let _ = tokio::fs::remove_file(part_path(&job.destination)).await;
        }
        update_state(job_id, DownloadState::Cancelled, None).await
    }

    /// Removes a finished/failed/cancelled download job together with its
    /// stored credential and managed file. Active jobs must be cancelled
    /// first so a running transfer can never race a delete. Files outside the
    /// managed downloads directory are never unlinked even if a stale or
    /// tampered database row points at them.
    pub async fn delete(&self, job_id: &str) -> Result<(), DownloadError> {
        let job = load_job(job_id).await?;
        if !matches!(
            job.state,
            DownloadState::Completed | DownloadState::Failed | DownloadState::Cancelled
        ) {
            return Err(DownloadError::Active);
        }
        if self.active.lock().await.contains_key(job_id) {
            return Err(DownloadError::Active);
        }
        if download_path_is_managed(&job.destination) {
            remove_file_if_present(&part_path(&job.destination)).await?;
            remove_file_if_present(&job.destination).await?;
        } else {
            tracing::warn!(
                path = %job.destination.display(),
                "download destination is outside the managed downloads directory; removing only the job record"
            );
        }
        match self.credentials.delete(&job.credential_ref).await {
            Ok(()) | Err(CredentialError::Missing) => {}
            Err(error) => {
                tracing::warn!(%error, "could not delete stored download credential while removing job");
            }
        }
        delete_job_record(job_id).await
    }

    async fn start(&self, job: DownloadJob) {
        // Hold the active-map lock across the spawn+insert so concurrent
        // resume/start calls cannot launch two writers for the same job.
        let mut active = self.active.lock().await;
        if active.contains_key(&job.id) {
            return;
        }
        let cancellation = CancellationToken::new();
        let task_cancellation = cancellation.clone();
        let manager = self.clone();
        let job_id = job.id.clone();
        let task = tokio::spawn(async move {
            let result = manager.run_job(&job, task_cancellation.clone()).await;
            if !task_cancellation.is_cancelled()
                && let Err(error) = result
            {
                let code = error_code(&error);
                if matches!(
                    error,
                    DownloadError::InvalidSource
                        | DownloadError::InvalidDestination
                        | DownloadError::RangeUnsupported
                ) {
                    // These failures cannot be resumed; do not retain the
                    // credential or partial bytes for a dead job.
                    let _ = manager.credentials.delete(&job.credential_ref).await;
                    let _ = tokio::fs::remove_file(part_path(&job.destination)).await;
                }
                let _ = update_state(&job.id, DownloadState::Failed, Some(code)).await;
                let _ = manager.progress.send(Some(DownloadProgress {
                    job_id: job.id.clone(),
                    state: DownloadState::Failed,
                    bytes_downloaded: job.bytes_downloaded,
                    bytes_total: job.bytes_total,
                }));
            }
            manager.active.lock().await.remove(&job.id);
        });
        active.insert(job_id, ActiveDownload { cancellation, task });
    }

    async fn run_job(
        &self,
        job: &DownloadJob,
        cancellation: CancellationToken,
    ) -> Result<(), DownloadError> {
        let _permit = self
            .permits
            .acquire()
            .await
            .map_err(|_| DownloadError::Network)?;
        update_state(&job.id, DownloadState::Resolving, None).await?;
        let secret = self.credentials.get(&job.credential_ref).await?;
        let source: DownloadSource =
            serde_json::from_slice(secret.expose()).map_err(|_| DownloadError::InvalidSource)?;
        let part_path = part_path(&job.destination);
        let mut transfer = JobTransfer {
            manager: self,
            job_id: &job.id,
        };
        let outcome = execute_download(
            &self.client,
            &source,
            &part_path,
            &job.destination,
            &cancellation,
            &mut transfer,
        )
        .await?;
        let (downloaded, bytes_total) = match outcome {
            TransferOutcome::Paused { .. } => return Ok(()),
            TransferOutcome::Completed {
                downloaded,
                bytes_total,
            } => (downloaded, bytes_total),
        };
        update_progress(&job.id, DownloadState::Completed, downloaded, bytes_total).await?;
        let _ = self.credentials.delete(&job.credential_ref).await;
        let _ = self.progress.send(Some(DownloadProgress {
            job_id: job.id.clone(),
            state: DownloadState::Completed,
            bytes_downloaded: downloaded,
            bytes_total,
        }));
        Ok(())
    }

    async fn throttle(&self, bytes: u64, cancellation: &CancellationToken) -> bool {
        let limit = self.bandwidth_limit.load(Ordering::Acquire);
        if limit == 0 || bytes == 0 {
            return true;
        }
        let duration = Duration::from_secs_f64(bytes as f64 / limit as f64);
        let sleep_until = {
            let mut next = self.bandwidth_gate.lock().await;
            let now = std::time::Instant::now();
            let start = (*next).max(now);
            *next = start + duration;
            start
        };
        tokio::select! {
            _ = tokio::time::sleep_until(tokio::time::Instant::from_std(sleep_until)) => true,
            _ = cancellation.cancelled() => false,
        }
    }
}

async fn persist_new_job(job: &DownloadJob) -> Result<(), DownloadError> {
    let conn = crate::db::get_conn()
        .await
        .map_err(|_| DownloadError::Database)?;
    conn.execute(
        "INSERT INTO download_jobs(
            id, profile_id, title, filename, destination, state, source_kind,
            credential_ref, bytes_downloaded, bytes_total, created_at, updated_at
         ) VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)",
        (
            job.id.as_str(),
            job.profile_id.as_str(),
            job.title.as_str(),
            job.filename.as_str(),
            job.destination.to_string_lossy().as_ref(),
            job.state.as_db(),
            job.source_kind.as_db(),
            job.credential_ref.expose_id(),
            job.bytes_downloaded as i64,
            job.bytes_total.map(|value| value as i64),
            job.created_at,
            job.updated_at,
        ),
    )
    .await
    .map_err(|_| DownloadError::Database)?;
    Ok(())
}

async fn delete_job_record(job_id: &str) -> Result<(), DownloadError> {
    let conn = crate::db::get_conn()
        .await
        .map_err(|_| DownloadError::Database)?;
    conn.execute("DELETE FROM download_jobs WHERE id = ?", [job_id])
        .await
        .map_err(|_| DownloadError::Database)?;
    Ok(())
}

fn download_path_is_managed(path: &Path) -> bool {
    let downloads_root = crate::paths::get().downloads();
    path.starts_with(downloads_root)
        && path != downloads_root
        && !path
            .components()
            .any(|component| matches!(component, Component::ParentDir | Component::CurDir))
}

async fn remove_file_if_present(path: &Path) -> Result<(), DownloadError> {
    match tokio::fs::remove_file(path).await {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(_) => Err(DownloadError::Filesystem),
    }
}

async fn load_job(job_id: &str) -> Result<DownloadJob, DownloadError> {
    let conn = crate::db::get_conn()
        .await
        .map_err(|_| DownloadError::Database)?;
    let mut rows = conn
        .query(
            "SELECT id, profile_id, title, filename, destination, state, source_kind,
                    credential_ref, bytes_downloaded, bytes_total, error_code, created_at, updated_at
             FROM download_jobs WHERE id = ?",
            [job_id],
        )
        .await
        .map_err(|_| DownloadError::Database)?;
    let row = rows
        .next()
        .await
        .map_err(|_| DownloadError::Database)?
        .ok_or(DownloadError::Missing)?;
    job_from_row(&row)
}

fn job_from_row(row: &turso::Row) -> Result<DownloadJob, DownloadError> {
    Ok(DownloadJob {
        id: row.get(0).map_err(|_| DownloadError::Database)?,
        profile_id: row.get(1).map_err(|_| DownloadError::Database)?,
        title: row.get(2).map_err(|_| DownloadError::Database)?,
        filename: row.get(3).map_err(|_| DownloadError::Database)?,
        destination: PathBuf::from(row.get::<String>(4).map_err(|_| DownloadError::Database)?),
        state: parse_state(&row.get::<String>(5).map_err(|_| DownloadError::Database)?),
        source_kind: parse_source_kind(&row.get::<String>(6).map_err(|_| DownloadError::Database)?),
        credential_ref: CredentialRef::new(
            row.get::<String>(7).map_err(|_| DownloadError::Database)?,
        )?,
        bytes_downloaded: row
            .get::<i64>(8)
            .map_err(|_| DownloadError::Database)?
            .max(0) as u64,
        bytes_total: row
            .get::<Option<i64>>(9)
            .map_err(|_| DownloadError::Database)?
            .map(|value| value.max(0) as u64),
        error_code: row.get(10).map_err(|_| DownloadError::Database)?,
        created_at: row.get(11).map_err(|_| DownloadError::Database)?,
        updated_at: row.get(12).map_err(|_| DownloadError::Database)?,
    })
}

async fn update_state(
    job_id: &str,
    state: DownloadState,
    error_code: Option<&str>,
) -> Result<(), DownloadError> {
    let conn = crate::db::get_conn()
        .await
        .map_err(|_| DownloadError::Database)?;
    conn.execute(
        "UPDATE download_jobs SET state = ?, error_code = ?, updated_at = ? WHERE id = ?",
        (
            state.as_db(),
            error_code,
            chrono::Utc::now().timestamp(),
            job_id,
        ),
    )
    .await
    .map_err(|_| DownloadError::Database)?;
    Ok(())
}

async fn update_progress(
    job_id: &str,
    state: DownloadState,
    downloaded: u64,
    total: Option<u64>,
) -> Result<(), DownloadError> {
    let conn = crate::db::get_conn()
        .await
        .map_err(|_| DownloadError::Database)?;
    let completed_at = (state == DownloadState::Completed).then(|| chrono::Utc::now().timestamp());
    conn.execute(
        "UPDATE download_jobs
         SET state = ?, bytes_downloaded = ?, bytes_total = ?, error_code = NULL,
             updated_at = ?, completed_at = ? WHERE id = ?",
        (
            state.as_db(),
            downloaded as i64,
            total.map(|value| value as i64),
            chrono::Utc::now().timestamp(),
            completed_at,
            job_id,
        ),
    )
    .await
    .map_err(|_| DownloadError::Database)?;
    Ok(())
}

fn parse_state(value: &str) -> DownloadState {
    match value {
        "resolving" => DownloadState::Resolving,
        "downloading" => DownloadState::Downloading,
        "paused" => DownloadState::Paused,
        "completed" => DownloadState::Completed,
        "failed" => DownloadState::Failed,
        "cancelled" => DownloadState::Cancelled,
        _ => DownloadState::Queued,
    }
}

fn parse_source_kind(value: &str) -> DownloadSourceKind {
    match value {
        "embedded-server" => DownloadSourceKind::EmbeddedServer,
        _ => DownloadSourceKind::DirectHttp,
    }
}

fn is_windows_reserved_name(name: &str) -> bool {
    let stem = name
        .split('.')
        .next()
        .unwrap_or(name)
        .trim_end_matches([' ', '.'])
        .to_ascii_uppercase();
    matches!(stem.as_str(), "CON" | "PRN" | "AUX" | "NUL")
        || (stem.len() == 4
            && (stem.starts_with("COM") || stem.starts_with("LPT"))
            && stem.as_bytes()[3].is_ascii_digit()
            && stem.as_bytes()[3] != b'0')
}

fn sanitize_filename(value: &str) -> String {
    let mut sanitized = value
        .trim()
        .chars()
        .map(|character| {
            if character.is_control()
                || matches!(
                    character,
                    '<' | '>' | ':' | '"' | '/' | '\\' | '|' | '?' | '*'
                )
            {
                '_'
            } else {
                character
            }
        })
        .take(180)
        .collect::<String>()
        .trim_matches([' ', '.'])
        .to_owned();
    if sanitized.is_empty() {
        return "video.mp4".to_owned();
    }
    if is_windows_reserved_name(&sanitized) {
        sanitized.insert(0, '_');
    }
    sanitized
}

async fn reserve_unique_destination(
    directory: &Path,
    filename: &str,
) -> Result<PathBuf, DownloadError> {
    let name = Path::new(filename)
        .file_stem()
        .and_then(|value| value.to_str())
        .unwrap_or("video");
    let extension = Path::new(filename)
        .extension()
        .and_then(|value| value.to_str());
    for suffix in 0..=10_000u32 {
        let candidate = match suffix {
            0 => directory.join(filename),
            n => match extension {
                Some(extension) => directory.join(format!("{name} ({n}).{extension}")),
                None => directory.join(format!("{name} ({n})")),
            },
        };
        if tokio::fs::try_exists(&candidate).await.unwrap_or(true) {
            continue;
        }
        let part = part_path(&candidate);
        let reserved = tokio::fs::OpenOptions::new()
            .create_new(true)
            .write(true)
            .open(&part)
            .await;
        match reserved {
            Ok(_) => return Ok(candidate),
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(_) => return Err(DownloadError::Filesystem),
        }
    }
    let candidate = directory.join(format!("{}-{filename}", uuid::Uuid::new_v4()));
    let part = part_path(&candidate);
    match tokio::fs::OpenOptions::new()
        .create_new(true)
        .write(true)
        .open(&part)
        .await
    {
        Ok(_) => Ok(candidate),
        Err(_) => Err(DownloadError::Filesystem),
    }
}

fn parse_content_range(value: &str) -> Option<(u64, u64, Option<u64>)> {
    let rest = value.trim().strip_prefix("bytes ")?;
    let (range, total) = rest.split_once('/')?;
    let (start, end) = range.split_once('-')?;
    let start = start.trim().parse::<u64>().ok()?;
    let end = end.trim().parse::<u64>().ok()?;
    let total = if total.trim() == "*" {
        None
    } else {
        Some(total.trim().parse::<u64>().ok()?)
    };
    Some((start, end, total))
}

fn part_path(destination: &Path) -> PathBuf {
    let mut name = destination
        .file_name()
        .and_then(|value| value.to_str())
        .unwrap_or("video")
        .to_owned();
    name.push_str(".part");
    destination.with_file_name(name)
}

fn error_code(error: &DownloadError) -> &'static str {
    match error {
        DownloadError::InvalidSource => "invalid-source",
        DownloadError::InvalidDestination => "invalid-destination",
        DownloadError::Credential(_) => "credential-unavailable",
        DownloadError::Database => "database",
        DownloadError::Network => "network",
        DownloadError::Incomplete => "incomplete",
        DownloadError::RangeUnsupported => "range-unsupported",
        DownloadError::Filesystem => "filesystem",
        DownloadError::Missing => "missing",
        DownloadError::Active => "active",
    }
}

fn format_bytes(bytes: u64) -> String {
    const UNITS: [&str; 5] = ["B", "KiB", "MiB", "GiB", "TiB"];
    let mut value = bytes as f64;
    let mut unit = 0;
    while value >= 1024.0 && unit < UNITS.len() - 1 {
        value /= 1024.0;
        unit += 1;
    }
    if unit == 0 {
        format!("{bytes} {}", UNITS[unit])
    } else {
        format!("{value:.1} {}", UNITS[unit])
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn filenames_are_sanitized_without_losing_extensions() {
        assert_eq!(sanitize_filename("A/B: Episode?.mkv"), "A_B_ Episode_.mkv");
        assert_eq!(sanitize_filename("..."), "video.mp4");
    }

    #[test]
    fn windows_reserved_device_names_are_escaped() {
        assert_eq!(sanitize_filename("CON.txt"), "_CON.txt");
        assert_eq!(sanitize_filename("nul"), "_nul");
        assert_eq!(sanitize_filename("COM1"), "_COM1");
        assert_eq!(sanitize_filename("LPT9.mkv"), "_LPT9.mkv");
        assert_eq!(sanitize_filename("COM0"), "COM0");
        assert_eq!(sanitize_filename("console.mkv"), "console.mkv");
    }

    #[test]
    fn content_range_parser_handles_totals_and_wildcards() {
        assert_eq!(
            parse_content_range("bytes 10-19/100"),
            Some((10, 19, Some(100)))
        );
        assert_eq!(parse_content_range("bytes 0-0/*"), Some((0, 0, None)));
        assert_eq!(parse_content_range("items 0-1/2"), None);
    }

    #[test]
    fn progress_persists_by_size_or_time_threshold() {
        assert!(should_persist_progress(
            PROGRESS_PERSIST_BYTES,
            Duration::ZERO
        ));
        assert!(should_persist_progress(0, PROGRESS_PERSIST_INTERVAL));
        assert!(!should_persist_progress(
            PROGRESS_PERSIST_BYTES - 1,
            PROGRESS_PERSIST_INTERVAL - Duration::from_millis(1)
        ));
    }

    #[test]
    fn part_files_are_adjacent_to_the_destination() {
        assert_eq!(
            part_path(Path::new("C:/Media/Movie.mkv")),
            PathBuf::from("C:/Media/Movie.mkv.part")
        );
    }

    struct TestControl {
        throttle: bool,
        progress_calls: u64,
    }

    #[async_trait::async_trait]
    impl TransferControl for TestControl {
        async fn throttle(&mut self, _bytes: u64, _cancellation: &CancellationToken) -> bool {
            self.throttle
        }

        async fn progress(
            &mut self,
            _downloaded: u64,
            _bytes_total: Option<u64>,
            _persist: bool,
        ) -> Result<(), DownloadError> {
            self.progress_calls += 1;
            Ok(())
        }
    }

    async fn test_dir(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("stremio-{name}-{}", uuid::Uuid::new_v4()));
        tokio::fs::create_dir_all(&dir).await.expect("temp dir");
        dir
    }

    async fn serve_raw_http(response: Vec<u8>) -> String {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind test server");
        let addr = listener.local_addr().expect("local addr");
        tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.expect("accept");
            let mut buf = [0u8; 2048];
            let _ = socket.read(&mut buf).await;
            let _ = socket.write_all(&response).await;
            let _ = socket.shutdown().await;
        });
        format!("http://{addr}/file.bin")
    }

    fn test_client() -> reqwest::Client {
        reqwest::Client::builder()
            .no_proxy()
            .build()
            .expect("test client")
    }

    #[tokio::test]
    async fn transfer_marks_completed_only_when_all_declared_bytes_arrive() {
        let dir = test_dir("complete").await;
        let url = serve_raw_http(
            b"HTTP/1.1 200 OK\r\nContent-Length: 5\r\nConnection: close\r\n\r\nhello".to_vec(),
        )
        .await;
        let response = test_client().get(&url).send().await.expect("response");
        let part = dir.join("movie.mp4.part");
        let mut control = TestControl {
            throttle: true,
            progress_calls: 0,
        };
        let outcome = transfer_response_to_part(
            response,
            &part,
            0,
            Some(5),
            false,
            &CancellationToken::new(),
            &mut control,
        )
        .await
        .expect("transfer");
        assert_eq!(
            outcome,
            TransferOutcome::Completed {
                downloaded: 5,
                bytes_total: Some(5)
            }
        );
        assert_eq!(tokio::fs::read(&part).await.expect("read"), b"hello");
        assert!(control.progress_calls >= 1);
        let _ = tokio::fs::remove_dir_all(dir).await;
    }

    #[tokio::test]
    async fn truncated_response_is_rejected_and_keeps_part_file_for_resume() {
        let dir = test_dir("truncated").await;
        let url = serve_raw_http(
            b"HTTP/1.1 200 OK\r\nContent-Length: 100\r\nConnection: close\r\n\r\nhello".to_vec(),
        )
        .await;
        let response = test_client().get(&url).send().await.expect("response");
        let part = dir.join("movie.mp4.part");
        let mut control = TestControl {
            throttle: true,
            progress_calls: 0,
        };
        let result = transfer_response_to_part(
            response,
            &part,
            0,
            Some(100),
            false,
            &CancellationToken::new(),
            &mut control,
        )
        .await;
        assert!(
            matches!(
                result,
                Err(DownloadError::Network) | Err(DownloadError::Incomplete)
            ),
            "truncated stream must never complete: {result:?}"
        );
        let retained = tokio::fs::read(&part).await.expect("part retained");
        assert!(retained.len() < 100);
        let _ = tokio::fs::remove_dir_all(dir).await;
    }

    #[tokio::test]
    async fn ranged_resume_appends_server_slice_and_reaches_declared_total() {
        let dir = test_dir("resume").await;
        let part = dir.join("movie.mp4.part");
        tokio::fs::write(&part, b"hello").await.expect("seed part");
        let url = serve_raw_http(
            b"HTTP/1.1 206 Partial Content\r\nContent-Range: bytes 5-9/10\r\nContent-Length: 5\r\nConnection: close\r\n\r\nworld"
                .to_vec(),
        )
        .await;
        let response = test_client()
            .get(&url)
            .header(RANGE, "bytes=5-")
            .send()
            .await
            .expect("response");
        assert_eq!(response.status(), StatusCode::PARTIAL_CONTENT);
        let mut control = TestControl {
            throttle: true,
            progress_calls: 0,
        };
        let outcome = transfer_response_to_part(
            response,
            &part,
            5,
            Some(10),
            false,
            &CancellationToken::new(),
            &mut control,
        )
        .await
        .expect("resume transfer");
        assert_eq!(
            outcome,
            TransferOutcome::Completed {
                downloaded: 10,
                bytes_total: Some(10)
            }
        );
        assert_eq!(tokio::fs::read(&part).await.expect("read"), b"helloworld");
        let _ = tokio::fs::remove_dir_all(dir).await;
    }

    async fn serve_raw_http_sequence(responses: Vec<Vec<u8>>) -> String {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind test server");
        let addr = listener.local_addr().expect("local addr");
        tokio::spawn(async move {
            for response in responses {
                let Ok((mut socket, _)) = listener.accept().await else {
                    break;
                };
                let mut buf = [0u8; 2048];
                let _ = socket.read(&mut buf).await;
                let _ = socket.write_all(&response).await;
                let _ = socket.shutdown().await;
            }
        });
        format!("http://{addr}/file.bin")
    }

    fn test_source(url: String) -> DownloadSource {
        DownloadSource {
            url,
            headers: Vec::new(),
            kind: DownloadSourceKind::DirectHttp,
        }
    }

    #[test]
    fn response_plan_rejects_corrupt_range_and_restarts_fresh() {
        assert_eq!(
            resolve_response_plan(
                5,
                StatusCode::PARTIAL_CONTENT,
                Some(5),
                Some("bytes 5-9/10")
            ),
            Ok(ResponsePlan::Resume {
                resume_from: 5,
                bytes_total: 10
            })
        );
        // Server ignored Range and returned the full body.
        assert_eq!(
            resolve_response_plan(5, StatusCode::OK, Some(10), None),
            Ok(ResponsePlan::FullBody {
                bytes_total: Some(10)
            })
        );
        // Invalid 206 variants must not append to an existing partial file.
        for (length, range) in [
            (Some(10), Some("bytes 0-9/10")),
            (Some(10), Some("bytes 5-9/*")),
            (Some(4), Some("bytes 5-9/10")),
            (Some(5), Some("garbage")),
            (Some(5), None),
        ] {
            assert_eq!(
                resolve_response_plan(5, StatusCode::PARTIAL_CONTENT, length, range),
                Ok(ResponsePlan::RetryFresh)
            );
        }
        assert_eq!(
            resolve_response_plan(5, StatusCode::RANGE_NOT_SATISFIABLE, None, None),
            Ok(ResponsePlan::RetryFresh)
        );
        // A fresh request answered with a corrupt 206 is rejected outright.
        assert_eq!(
            resolve_response_plan(
                0,
                StatusCode::PARTIAL_CONTENT,
                Some(10),
                Some("bytes 5-9/10")
            ),
            Err(DownloadError::RangeUnsupported)
        );
        assert_eq!(
            resolve_response_plan(
                0,
                StatusCode::PARTIAL_CONTENT,
                Some(5),
                Some("bytes 0-4/10")
            ),
            Ok(ResponsePlan::FullBody {
                bytes_total: Some(10)
            })
        );
    }

    #[tokio::test]
    async fn server_ignoring_range_restarts_from_zero_cleanly() {
        let dir = test_dir("ignore-range").await;
        let part = dir.join("movie.mp4.part");
        let destination = dir.join("movie.mp4");
        tokio::fs::write(&part, b"stale").await.expect("seed part");
        let url = serve_raw_http(
            b"HTTP/1.1 200 OK\r\nContent-Length: 11\r\nConnection: close\r\n\r\nhello world"
                .to_vec(),
        )
        .await;
        let source = test_source(url);
        let mut control = TestControl {
            throttle: true,
            progress_calls: 0,
        };
        let outcome = execute_download(
            &test_client(),
            &source,
            &part,
            &destination,
            &CancellationToken::new(),
            &mut control,
        )
        .await
        .expect("download");
        assert_eq!(
            outcome,
            TransferOutcome::Completed {
                downloaded: 11,
                bytes_total: Some(11)
            }
        );
        assert_eq!(
            tokio::fs::read(&destination).await.expect("read"),
            b"hello world"
        );
        assert!(!part.exists(), "part file should be atomically renamed");
        let _ = tokio::fs::remove_dir_all(dir).await;
    }

    #[tokio::test]
    async fn invalid_206_on_resume_falls_back_to_fresh_request() {
        let dir = test_dir("bad-206").await;
        let part = dir.join("movie.mp4.part");
        let destination = dir.join("movie.mp4");
        tokio::fs::write(&part, b"hello").await.expect("seed part");
        let url = serve_raw_http_sequence(vec![
            b"HTTP/1.1 206 Partial Content\r\nContent-Range: bytes 0-4/10\r\nContent-Length: 5\r\nConnection: close\r\n\r\nwrong"
                .to_vec(),
            b"HTTP/1.1 200 OK\r\nContent-Length: 10\r\nConnection: close\r\n\r\nhelloworld"
                .to_vec(),
        ])
        .await;
        let source = test_source(url);
        let mut control = TestControl {
            throttle: true,
            progress_calls: 0,
        };
        let outcome = execute_download(
            &test_client(),
            &source,
            &part,
            &destination,
            &CancellationToken::new(),
            &mut control,
        )
        .await
        .expect("fallback download");
        assert_eq!(
            outcome,
            TransferOutcome::Completed {
                downloaded: 10,
                bytes_total: Some(10)
            }
        );
        assert_eq!(
            tokio::fs::read(&destination).await.expect("read"),
            b"helloworld"
        );
        let _ = tokio::fs::remove_dir_all(dir).await;
    }

    #[tokio::test]
    async fn invalid_206_on_fresh_request_is_rejected_without_creating_destination() {
        let dir = test_dir("bad-fresh-206").await;
        let part = dir.join("movie.mp4.part");
        let destination = dir.join("movie.mp4");
        let url = serve_raw_http(
            b"HTTP/1.1 206 Partial Content\r\nContent-Range: bytes 5-9/10\r\nContent-Length: 5\r\nConnection: close\r\n\r\nworld"
                .to_vec(),
        )
        .await;
        let source = test_source(url);
        let mut control = TestControl {
            throttle: true,
            progress_calls: 0,
        };
        let result = execute_download(
            &test_client(),
            &source,
            &part,
            &destination,
            &CancellationToken::new(),
            &mut control,
        )
        .await;
        assert_eq!(result, Err(DownloadError::RangeUnsupported));
        assert!(!destination.exists());
        let _ = tokio::fs::remove_dir_all(dir).await;
    }

    #[tokio::test]
    async fn oversized_body_is_rejected_before_overwriting_declared_total() {
        let dir = test_dir("oversized").await;
        let part = dir.join("movie.mp4.part");
        let url = serve_raw_http(
            b"HTTP/1.1 200 OK\r\nContent-Length: 11\r\nConnection: close\r\n\r\nhello world"
                .to_vec(),
        )
        .await;
        let response = test_client().get(&url).send().await.expect("response");
        let mut control = TestControl {
            throttle: true,
            progress_calls: 0,
        };
        let result = transfer_response_to_part(
            response,
            &part,
            0,
            Some(5),
            true,
            &CancellationToken::new(),
            &mut control,
        )
        .await;
        assert_eq!(result, Err(DownloadError::Incomplete));
        assert!(tokio::fs::read(&part).await.expect("part").is_empty());
        let _ = tokio::fs::remove_dir_all(dir).await;
    }

    #[test]
    fn managed_download_paths_reject_traversal_and_outside_destinations() {
        let downloads = crate::paths::get().downloads().to_path_buf();
        assert!(download_path_is_managed(&downloads.join("episode.mkv")));
        assert!(!download_path_is_managed(&downloads));
        assert!(!download_path_is_managed(
            &downloads.join("..").join("outside.mkv")
        ));
        assert!(!download_path_is_managed(
            &std::env::temp_dir().join("outside.mkv")
        ));
    }

    #[tokio::test]
    async fn cancelled_transfer_returns_promptly_without_waiting_for_chunks() {
        let dir = test_dir("cancelled").await;
        let part = dir.join("movie.mp4.part");
        let url = serve_raw_http(
            b"HTTP/1.1 200 OK\r\nContent-Length: 5\r\nConnection: close\r\n\r\nhello".to_vec(),
        )
        .await;
        let response = test_client().get(&url).send().await.expect("response");
        let cancellation = CancellationToken::new();
        cancellation.cancel();
        let mut control = TestControl {
            throttle: true,
            progress_calls: 0,
        };
        let outcome = transfer_response_to_part(
            response,
            &part,
            0,
            Some(5),
            true,
            &cancellation,
            &mut control,
        )
        .await
        .expect("cancelled transfer");
        assert_eq!(outcome, TransferOutcome::Paused { downloaded: 0 });
        let _ = tokio::fs::remove_dir_all(dir).await;
    }

    #[tokio::test]
    async fn paused_transfer_flushes_partial_bytes_without_completing() {
        let dir = test_dir("paused").await;
        let url = serve_raw_http(
            b"HTTP/1.1 200 OK\r\nContent-Length: 5\r\nConnection: close\r\n\r\nhello".to_vec(),
        )
        .await;
        let response = test_client().get(&url).send().await.expect("response");
        let part = dir.join("movie.mp4.part");
        let mut control = TestControl {
            throttle: false,
            progress_calls: 0,
        };
        let outcome = transfer_response_to_part(
            response,
            &part,
            0,
            Some(5),
            false,
            &CancellationToken::new(),
            &mut control,
        )
        .await
        .expect("transfer");
        assert_eq!(outcome, TransferOutcome::Paused { downloaded: 0 });
        let _ = tokio::fs::remove_dir_all(dir).await;
    }
}
