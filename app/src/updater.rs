use std::{
    path::PathBuf,
    sync::{
        Arc, RwLock,
        atomic::{AtomicBool, Ordering},
        mpsc,
    },
    time::Duration,
};

use anyhow::{Context, Result, bail};
use futures::StreamExt;
#[cfg(any(target_os = "windows", test))]
use sha2::Digest;

#[derive(Clone, Debug, Default)]
#[cfg_attr(not(target_os = "windows"), allow(dead_code))]
struct ReleaseAsset {
    name: String,
    download_url: String,
}

#[derive(Clone, Debug, Default)]
struct Release {
    version: String,
    #[allow(dead_code)]
    name: String,
    #[allow(dead_code)]
    date: String,
    prerelease: bool,
    body: Option<String>,
    #[cfg_attr(not(target_os = "windows"), allow(dead_code))]
    assets: Vec<ReleaseAsset>,
}

fn parse_stable_version(version: &str) -> Option<(u64, u64, u64)> {
    let trimmed = version.trim().trim_start_matches(['v', 'V']);
    let without_build = trimmed.split('+').next().unwrap_or(trimmed);
    let mut parts = without_build.split('.');
    let major = parts.next()?.parse::<u64>().ok()?;
    let minor = parts.next()?.parse::<u64>().ok()?;
    let patch = parts.next()?.parse::<u64>().ok()?;
    parts.next().is_none().then_some((major, minor, patch))
}

fn version_is_greater(current: &str, candidate: &str) -> bool {
    match (
        parse_stable_version(current),
        parse_stable_version(candidate),
    ) {
        (Some(current), Some(candidate)) => candidate > current,
        _ => false,
    }
}
use slint::{ComponentHandle, Weak};
#[cfg(target_os = "windows")]
use tokio::io::AsyncWriteExt;
use tokio::task::JoinHandle;

use crate::{MainWindow, tray};

const REPOSITORY_OWNER: &str = "m7kor";
const REPOSITORY_NAME: &str = "RustyStremio";
/// Optional build-time Ed25519 public key (64 hex chars) used to verify
/// `SHA256SUMS.txt.sig` detached signatures over `SHA256SUMS.txt`.
/// When set in release builds, missing or invalid signatures abort updates.
#[cfg(target_os = "windows")]
const UPDATE_SIGNING_PUBLIC_KEY: Option<&str> = option_env!("STREMIO_UPDATE_PUBLIC_KEY");
#[cfg(target_os = "windows")]
const MAX_SIG_BYTES: u64 = 1024;
#[derive(Clone)]
struct AvailableUpdate {
    release: Release,
    can_install: bool,
}

#[derive(Clone, Copy)]
enum CheckKind {
    Automatic,
    Manual,
}

#[derive(Clone, Copy)]
#[repr(i32)]
enum SettingsUpdateState {
    Current,
    Checking,
    Available,
    UpToDate,
    Failed,
}

#[derive(Clone, Copy)]
#[repr(i32)]
enum SettingsUpdateAction {
    CheckNow,
    Checking,
    ViewUpdate,
    CheckAgain,
}

#[derive(Clone, Copy)]
#[repr(i32)]
enum DialogStatus {
    None,
    Downloading,
    OpenReleaseFailed,
    InstallFailed,
}

struct Updater {
    available: RwLock<Option<AvailableUpdate>>,
    busy: Arc<AtomicBool>,
    installer_request: InstallerRequest,
}

struct BusyGuard(Arc<AtomicBool>);

pub(crate) struct InstallerRequest(mpsc::SyncSender<PathBuf>);

pub(crate) struct InstallerLauncher(mpsc::Receiver<PathBuf>);

impl Drop for BusyGuard {
    fn drop(&mut self) {
        self.0.store(false, Ordering::Release);
    }
}

pub struct UpdaterHandle {
    scheduled_check: JoinHandle<()>,
}

#[derive(Clone)]
struct UpdateViews {
    ui: Weak<MainWindow>,
    tray: Option<tray::TrayView>,
}

impl InstallerRequest {
    fn queue(&self, installer: PathBuf) -> Result<()> {
        self.0
            .try_send(installer)
            .context("failed to queue the staged installer for shutdown")
    }
}

impl InstallerLauncher {
    fn take_pending(self) -> Option<PathBuf> {
        self.0.try_recv().ok()
    }

    pub(crate) fn launch_pending(self) -> Result<()> {
        let Some(installer) = self.take_pending() else {
            return Ok(());
        };

        tracing::info!(
            path = %installer.display(),
            "launching staged application installer after shutdown"
        );
        launch_installer(&installer)
    }
}

impl UpdaterHandle {
    pub fn shutdown(&self) {
        self.scheduled_check.abort();
    }
}

impl Drop for UpdaterHandle {
    fn drop(&mut self) {
        self.shutdown();
    }
}

pub(crate) fn installer_handoff() -> (InstallerRequest, InstallerLauncher) {
    let (sender, receiver) = mpsc::sync_channel(1);
    (InstallerRequest(sender), InstallerLauncher(receiver))
}

pub(crate) fn setup(
    ui: &MainWindow,
    tray: Option<&tray::Tray>,
    installer_request: InstallerRequest,
) -> UpdaterHandle {
    ui.set_settings_update_state(SettingsUpdateState::Current as i32);
    ui.set_settings_update_version(env!("CARGO_PKG_VERSION").into());
    ui.set_settings_update_action_kind(SettingsUpdateAction::CheckNow as i32);
    ui.set_settings_update_action_enabled(true);
    let tray_view = tray.map(tray::Tray::view);
    if let Some(tray) = tray_view.as_ref() {
        tray.set_update_state(SettingsUpdateState::Current as i32);
        tray.set_update_version(env!("CARGO_PKG_VERSION").into());
        tray.set_update_can_install(false);
        tray.set_update_installing(false);
    }

    let updater = Arc::new(Updater {
        available: RwLock::new(None),
        busy: Arc::new(AtomicBool::new(false)),
        installer_request,
    });
    let views = UpdateViews {
        ui: ui.as_weak(),
        tray: tray_view,
    };

    let action_updater = updater.clone();
    let action_views = views.clone();
    ui.on_settings_update_action(move || {
        let updater = action_updater.clone();
        let views = action_views.clone();
        tokio::spawn(async move {
            if let Some(update) = updater.available_update() {
                project_available_update(views, update);
            } else {
                let _ = updater.check(views, CheckKind::Manual).await;
            }
        });
    });

    let install_updater = updater.clone();
    let install_views = views.clone();
    ui.on_update_install(move || {
        let updater = install_updater.clone();
        let views = install_views.clone();
        tokio::spawn(async move {
            updater.install(views).await;
        });
    });

    let dismiss_ui = ui.as_weak();
    ui.on_update_dismiss(move || {
        if let Some(ui) = dismiss_ui.upgrade() {
            ui.set_update_dialog_open(false);
        }
    });

    let scheduled_updater = updater;
    let scheduled_views = views;
    let scheduled_check = tokio::spawn(async move {
        if crate::paths::is_portable() {
            return;
        }
        // Avoid adding network work to first paint and stream-server startup.
        tokio::time::sleep(Duration::from_secs(20)).await;
        const AUTO_CHECK_INTERVAL_SECS: i64 = 24 * 60 * 60;
        let now = chrono::Utc::now().timestamp();
        let last_check = crate::db::get_setting("last_auto_update_check")
            .await
            .ok()
            .flatten()
            .and_then(|value| value.parse::<i64>().ok())
            .unwrap_or(0);
        if now.saturating_sub(last_check) < AUTO_CHECK_INTERVAL_SECS {
            return;
        }
        if scheduled_updater
            .check(scheduled_views, CheckKind::Automatic)
            .await
        {
            let _ = crate::db::set_setting("last_auto_update_check", &now.to_string()).await;
        }
    });

    UpdaterHandle { scheduled_check }
}

impl Updater {
    fn try_begin(&self) -> Option<BusyGuard> {
        self.busy
            .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
            .ok()
            .map(|_| BusyGuard(self.busy.clone()))
    }

    fn available_update(&self) -> Option<AvailableUpdate> {
        self.available
            .read()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone()
    }

    fn set_available(&self, update: Option<AvailableUpdate>) {
        *self
            .available
            .write()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = update;
    }

    /// Returns true only when the GitHub release lookup itself succeeded so
    /// callers can avoid throttling automatic checks after transient failures.
    async fn check(&self, views: UpdateViews, kind: CheckKind) -> bool {
        let Some(_busy) = self.try_begin() else {
            return false;
        };

        project_settings(
            views.clone(),
            SettingsUpdateState::Checking,
            "",
            SettingsUpdateAction::Checking,
            false,
        );

        let result = fetch_latest_stable().await;
        let succeeded = result.is_ok();

        match result {
            Ok(Some(update)) => {
                tracing::info!(
                    version = %update.release.version,
                    can_install = update.can_install,
                    "GitHub application update is available"
                );
                self.set_available(Some(update.clone()));
                project_settings(
                    views.clone(),
                    SettingsUpdateState::Available,
                    display_version(&update.release.version),
                    SettingsUpdateAction::ViewUpdate,
                    true,
                );
                project_available_update(views, update);
            }
            Ok(None) => {
                self.set_available(None);
                project_settings(
                    views,
                    SettingsUpdateState::UpToDate,
                    env!("CARGO_PKG_VERSION"),
                    SettingsUpdateAction::CheckAgain,
                    true,
                );
            }
            Err(error) => {
                tracing::warn!(%error, "GitHub application update check failed");
                let state = match kind {
                    CheckKind::Automatic => SettingsUpdateState::Current,
                    CheckKind::Manual => SettingsUpdateState::Failed,
                };
                project_settings(
                    views,
                    state,
                    env!("CARGO_PKG_VERSION"),
                    SettingsUpdateAction::CheckAgain,
                    true,
                );
            }
        }
        succeeded
    }

    async fn install(&self, views: UpdateViews) {
        let Some(_busy) = self.try_begin() else {
            return;
        };
        let Some(update) = self.available_update() else {
            return;
        };

        if !update.can_install {
            let version = update.release.version.clone();
            let result = tokio::task::spawn_blocking(move || {
                open::that(release_page_url(&version))
                    .context("failed to open the GitHub release page")
            })
            .await
            .context("release-page task failed")
            .and_then(|result| result);
            if let Err(error) = result {
                tracing::warn!(%error, "failed to open GitHub release page");
                project_install_error(views, DialogStatus::OpenReleaseFailed);
            } else {
                close_update_dialog(views);
            }
            return;
        }

        project_installing(views.clone(), &update.release.version);
        let version = update.release.version.clone();
        let release_tag = canonical_release_tag(&version);
        let Some((asset_name, download_url)) = native_installer_asset(&update.release) else {
            tracing::error!("release is missing the native Windows installer asset");
            project_install_error(views, DialogStatus::InstallFailed);
            return;
        };
        let staged = stage_installer(&version, &asset_name, &download_url).await;
        let result = match staged {
            Ok(installer) => {
                match verify_staged_installer_checksum(&installer, &release_tag, &asset_name).await
                {
                    Ok(()) => match self.installer_request.queue(installer.clone()) {
                        Ok(()) => Ok(()),
                        Err(error) => {
                            let _ = std::fs::remove_file(&installer);
                            Err(error)
                        }
                    },
                    Err(error) => {
                        let _ = std::fs::remove_file(&installer);
                        Err(error)
                    }
                }
            }
            Err(error) => Err(error),
        };

        match result {
            Ok(()) => {
                tracing::info!(
                    version = %update.release.version,
                    "application installer staged; shutting down before launch"
                );
                let _ = slint::invoke_from_event_loop(|| {
                    let _ = slint::quit_event_loop();
                });
            }
            Err(error) => {
                tracing::error!(%error, "application update failed");
                project_install_error(views, DialogStatus::InstallFailed);
            }
        }
    }
}

async fn fetch_latest_stable() -> Result<Option<AvailableUpdate>> {
    const MAX_RELEASES_BODY_BYTES: usize = 2 * 1024 * 1024;
    #[derive(serde::Deserialize)]
    struct ApiRelease {
        tag_name: String,
        #[serde(default)]
        name: Option<String>,
        #[serde(default)]
        body: Option<String>,
        #[serde(default)]
        published_at: Option<String>,
        #[serde(default)]
        draft: bool,
        #[serde(default)]
        prerelease: bool,
        #[serde(default)]
        assets: Vec<ApiAsset>,
    }
    #[derive(serde::Deserialize)]
    struct ApiAsset {
        name: String,
        browser_download_url: String,
    }

    let url = format!("https://api.github.com/repos/{REPOSITORY_OWNER}/{REPOSITORY_NAME}/releases");
    let response = crate::http_clients::extended()
        .get(&url)
        .header(reqwest::header::ACCEPT, "application/vnd.github+json")
        .send()
        .await
        .context("failed to fetch GitHub releases")?
        .error_for_status()
        .context("GitHub releases request failed")?;
    if response
        .content_length()
        .is_some_and(|length| length > MAX_RELEASES_BODY_BYTES as u64)
    {
        bail!("GitHub releases response exceeds {MAX_RELEASES_BODY_BYTES} bytes");
    }
    let mut body = Vec::new();
    let mut stream = response.bytes_stream();
    while let Some(chunk) = stream.next().await {
        let chunk = chunk.context("failed to read GitHub releases response")?;
        if body.len().saturating_add(chunk.len()) > MAX_RELEASES_BODY_BYTES {
            bail!("GitHub releases response exceeds {MAX_RELEASES_BODY_BYTES} bytes");
        }
        body.extend_from_slice(&chunk);
    }
    let releases: Vec<ApiRelease> =
        serde_json::from_slice(&body).context("invalid GitHub releases payload")?;
    let releases = releases
        .into_iter()
        .filter(|release| !release.draft && !release.prerelease)
        .map(|release| Release {
            version: release
                .tag_name
                .trim()
                .trim_start_matches(['v', 'V'])
                .to_owned(),
            name: release.name.unwrap_or_else(|| release.tag_name.clone()),
            date: release.published_at.unwrap_or_default(),
            prerelease: release.prerelease,
            body: release.body,
            assets: release
                .assets
                .into_iter()
                .map(|asset| ReleaseAsset {
                    name: asset.name,
                    download_url: asset.browser_download_url,
                })
                .collect(),
        })
        .collect::<Vec<_>>();

    let release = latest_stable_release(releases, env!("CARGO_PKG_VERSION"));

    Ok(release.map(|release| AvailableUpdate {
        can_install: !crate::paths::is_portable() && has_native_installer(&release),
        release,
    }))
}

#[cfg(target_os = "windows")]
fn native_installer_asset(release: &Release) -> Option<(String, String)> {
    let tag = canonical_release_tag(&release.version);
    if !is_safe_release_component(&tag) {
        return None;
    }
    for name_format in [
        "RustyStremioSetup-{tag}-x64.exe",
        "StremioSetup-{tag}-x64.exe",
    ] {
        let expected = name_format.replace("{tag}", &tag);
        if let Some(asset) = release
            .assets
            .iter()
            .find(|asset| asset.name == expected && is_safe_asset_file_name(&asset.name))
        {
            return Some((asset.name.clone(), asset.download_url.clone()));
        }
    }
    None
}

#[cfg(not(target_os = "windows"))]
fn native_installer_asset(_release: &Release) -> Option<(String, String)> {
    None
}

fn latest_stable_release(
    releases: impl IntoIterator<Item = Release>,
    current_version: &str,
) -> Option<Release> {
    releases
        .into_iter()
        .filter(|release| {
            !release.prerelease
                && is_stable(&release.version)
                && version_is_greater(current_version, &release.version)
        })
        .reduce(|latest, candidate| {
            if version_is_greater(&latest.version, &candidate.version) {
                candidate
            } else {
                latest
            }
        })
}

fn is_stable(version: &str) -> bool {
    parse_stable_version(version).is_some()
}

#[cfg(target_os = "windows")]
fn has_native_installer(release: &Release) -> bool {
    native_installer_asset(release).is_some()
}

#[cfg(not(target_os = "windows"))]
fn has_native_installer(_release: &Release) -> bool {
    false
}

#[cfg(target_os = "windows")]
fn is_safe_release_component(value: &str) -> bool {
    !value.is_empty()
        && value.len() <= 64
        && !value.contains("..")
        && value
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | '_' | '+'))
}

#[cfg(any(target_os = "windows", test))]
fn is_safe_asset_file_name(value: &str) -> bool {
    !value.is_empty()
        && value.len() <= 160
        && !value.starts_with('.')
        && !value.contains('/')
        && !value.contains('\\')
        && !value.contains("..")
        && !value.chars().any(|c| c.is_control() || c == ':')
}

#[cfg(any(target_os = "windows", test))]
fn is_trusted_github_download_url(url: &url::Url) -> bool {
    if url.scheme() != "https"
        || !url.username().is_empty()
        || url.password().is_some()
        || url.port().is_some_and(|port| port != 443)
    {
        return false;
    }
    let Some(host) = url.host_str() else {
        return false;
    };
    let host = host.to_ascii_lowercase();
    host == "github.com"
        || host
            .strip_suffix(".githubusercontent.com")
            .is_some_and(|prefix| !prefix.is_empty())
}

#[cfg(target_os = "windows")]
fn github_download_client(timeout: Duration) -> Result<reqwest::Client> {
    reqwest::Client::builder()
        .connect_timeout(Duration::from_secs(10))
        .timeout(timeout)
        .user_agent("RustyStremio/1")
        .redirect(reqwest::redirect::Policy::custom(|attempt| {
            if attempt.previous().len() >= 10 {
                attempt.error("too many redirects while downloading from GitHub")
            } else if !is_trusted_github_download_url(attempt.url()) {
                attempt.error("redirect attempted to leave trusted GitHub hosts")
            } else {
                attempt.follow()
            }
        }))
        .build()
        .context("failed to build GitHub download client")
}

#[cfg(target_os = "windows")]
async fn stage_installer(version: &str, asset_name: &str, download_url: &str) -> Result<PathBuf> {
    const MAX_INSTALLER_BYTES: u64 = 512 * 1024 * 1024;
    let dir_component = display_version(version);
    if !is_safe_release_component(dir_component) {
        bail!("invalid release version for update staging");
    }
    if !is_safe_asset_file_name(asset_name) || !asset_name.to_ascii_lowercase().ends_with(".exe") {
        bail!("invalid installer asset name for update staging");
    }
    let release_tag = canonical_release_tag(version);
    if !is_safe_release_component(&release_tag) {
        bail!("invalid release tag for update staging");
    }
    let url = url::Url::parse(download_url).context("invalid installer download URL")?;
    let is_github_asset_url = is_trusted_github_download_url(&url)
        && url
            .host_str()
            .is_some_and(|host| host.eq_ignore_ascii_case("github.com"));
    if !is_github_asset_url {
        bail!("installer download URL must be HTTPS on github.com");
    }

    let update_dir = crate::paths::get().updates().join(dir_component);
    std::fs::create_dir_all(&update_dir)
        .with_context(|| format!("failed to create {}", update_dir.display()))?;
    let installer = update_dir.join("rusty-stremio-installer.exe");
    let partial = update_dir.join("rusty-stremio-installer.exe.part");
    for stale in [&installer, &partial] {
        if stale.exists() {
            std::fs::remove_file(stale)
                .with_context(|| format!("failed to remove stale {}", stale.display()))?;
        }
    }

    let result: Result<()> = async {
        let client = github_download_client(Duration::from_secs(600))?;
        let response = client
            .get(url)
            .header(reqwest::header::ACCEPT, "application/octet-stream")
            .send()
            .await
            .context("failed to download installer")?
            .error_for_status()
            .context("installer download returned an error status")?;
        if response
            .content_length()
            .is_some_and(|length| length > MAX_INSTALLER_BYTES)
        {
            bail!("installer download exceeds {MAX_INSTALLER_BYTES} bytes");
        }
        let mut file = tokio::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&partial)
            .await
            .context("failed to create installer staging file")?;
        let mut downloaded = 0u64;
        let mut stream = response.bytes_stream();
        while let Some(chunk) = stream.next().await {
            let chunk = chunk.context("failed while reading installer download")?;
            downloaded = downloaded.saturating_add(chunk.len() as u64);
            if downloaded > MAX_INSTALLER_BYTES {
                bail!("installer download exceeds {MAX_INSTALLER_BYTES} bytes");
            }
            file.write_all(&chunk)
                .await
                .context("failed to write installer download")?;
        }
        file.flush().await?;
        drop(file);
        tokio::fs::rename(&partial, &installer)
            .await
            .context("failed to finalize staged installer")?;
        Ok(())
    }
    .await;
    if let Err(error) = result {
        let _ = std::fs::remove_file(&partial);
        let _ = std::fs::remove_file(&installer);
        return Err(error);
    }
    Ok(installer)
}

#[cfg(any(target_os = "windows", test))]
fn verify_release_manifest_signature(
    manifest_bytes: &[u8],
    signature_text: Option<&str>,
    public_key_hex: Option<&str>,
    require_signature: bool,
) -> Result<()> {
    let public_key = public_key_hex
        .map(str::trim)
        .filter(|value| !value.is_empty());
    match public_key {
        Some(public_key) => {
            let signature = signature_text
                .map(str::trim)
                .filter(|value| !value.is_empty())
                .context(
                    "release signature SHA256SUMS.txt.sig is required when a signing key is configured",
                )?;
            verify_ed25519_signature(manifest_bytes, signature, public_key)?;
            tracing::info!("verified Ed25519 signature over SHA256SUMS.txt");
            Ok(())
        }
        None if require_signature => {
            bail!(
                "refusing unsigned auto-update: STREMIO_UPDATE_PUBLIC_KEY is not configured in this release build"
            )
        }
        None => {
            tracing::warn!(
                "STREMIO_UPDATE_PUBLIC_KEY is not configured; falling back to unsigned SHA-256 verification (debug build)"
            );
            Ok(())
        }
    }
}

#[cfg(any(target_os = "windows", test))]
fn verify_manifest_asset(manifest_bytes: &[u8], asset_name: &str) -> Result<String> {
    if !is_safe_asset_file_name(asset_name) {
        bail!("invalid installer asset name for checksum verification");
    }
    let manifest = std::str::from_utf8(manifest_bytes)
        .context("release checksums manifest is not valid UTF-8")?;
    parse_sha256sums(manifest, asset_name)
        .with_context(|| format!("missing SHA-256 entry for {asset_name} in SHA256SUMS.txt"))
}

#[cfg(any(target_os = "windows", test))]
fn hash_file_sha256(path: &std::path::Path) -> Result<[u8; 32]> {
    const MAX_INSTALLER_BYTES: u64 = 512 * 1024 * 1024;
    let mut file =
        std::fs::File::open(path).with_context(|| format!("failed to open {}", path.display()))?;
    let len = file.metadata()?.len();
    if len > MAX_INSTALLER_BYTES {
        bail!("staged installer exceeds {MAX_INSTALLER_BYTES} bytes");
    }
    let mut hasher = sha2::Sha256::new();
    let mut buffer = [0u8; 64 * 1024];
    let mut total = 0u64;
    loop {
        let read = std::io::Read::read(&mut file, &mut buffer)?;
        if read == 0 {
            break;
        }
        total += read as u64;
        if total > MAX_INSTALLER_BYTES {
            bail!("staged installer exceeds {MAX_INSTALLER_BYTES} bytes");
        }
        sha2::Digest::update(&mut hasher, &buffer[..read]);
    }
    Ok(sha2::Digest::finalize(hasher).into())
}

#[cfg(any(target_os = "windows", test))]
async fn verify_staged_package(
    installer: &std::path::Path,
    manifest_bytes: &[u8],
    signature_text: Option<&str>,
    public_key_hex: Option<&str>,
    require_signature: bool,
    asset_name: &str,
) -> Result<()> {
    verify_release_manifest_signature(
        manifest_bytes,
        signature_text,
        public_key_hex,
        require_signature,
    )?;
    let expected = verify_manifest_asset(manifest_bytes, asset_name)?;
    let installer_path = installer.to_path_buf();
    let digest = tokio::task::spawn_blocking(move || hash_file_sha256(&installer_path))
        .await
        .context("checksum read task failed")??;
    if !verify_digest_sha256(&digest, &expected) {
        bail!("SHA-256 verification failed for {asset_name}; aborting update");
    }
    tracing::info!(asset = %asset_name, "verified installer SHA-256 checksum");
    Ok(())
}

#[cfg(target_os = "windows")]
async fn verify_staged_installer_checksum(
    installer: &std::path::Path,
    release_tag: &str,
    asset_name: &str,
) -> Result<()> {
    let sums_url = format!(
        "https://github.com/{REPOSITORY_OWNER}/{REPOSITORY_NAME}/releases/download/{release_tag}/SHA256SUMS.txt"
    );
    if !is_safe_release_component(release_tag) {
        bail!("invalid release tag for update verification");
    }
    const MAX_SUMS_BYTES: u64 = 1024 * 1024;
    let response = github_download_client(Duration::from_secs(15))?
        .get(&sums_url)
        .send()
        .await
        .with_context(|| format!("failed to fetch release checksums from {sums_url}"))?
        .error_for_status()
        .context("release checksums manifest was unavailable")?;
    if response
        .content_length()
        .is_some_and(|length| length > MAX_SUMS_BYTES)
    {
        bail!("release checksums manifest exceeds {MAX_SUMS_BYTES} bytes");
    }
    let mut sums_bytes = Vec::new();
    let mut sums_stream = response.bytes_stream();
    while let Some(chunk) = sums_stream.next().await {
        let chunk = chunk.context("failed to read release checksums manifest")?;
        if (sums_bytes.len() as u64).saturating_add(chunk.len() as u64) > MAX_SUMS_BYTES {
            bail!("release checksums manifest exceeds {MAX_SUMS_BYTES} bytes");
        }
        sums_bytes.extend_from_slice(&chunk);
    }
    let public_key = UPDATE_SIGNING_PUBLIC_KEY
        .map(str::trim)
        .filter(|value| !value.is_empty());
    let signature_text = if public_key.is_some() {
        let sig_url = format!(
            "https://github.com/{REPOSITORY_OWNER}/{REPOSITORY_NAME}/releases/download/{release_tag}/SHA256SUMS.txt.sig"
        );
        let sig_response = github_download_client(Duration::from_secs(15))?
            .get(&sig_url)
            .send()
            .await
            .with_context(|| format!("failed to fetch release signature from {sig_url}"))?
            .error_for_status()
            .context("release signature SHA256SUMS.txt.sig was unavailable")?;
        if sig_response
            .content_length()
            .is_some_and(|length| length > MAX_SIG_BYTES)
        {
            bail!("release signature exceeds {MAX_SIG_BYTES} bytes");
        }
        let mut sig_bytes = Vec::new();
        let mut sig_stream = sig_response.bytes_stream();
        while let Some(chunk) = sig_stream.next().await {
            let chunk = chunk.context("failed to read release signature")?;
            if (sig_bytes.len() as u64).saturating_add(chunk.len() as u64) > MAX_SIG_BYTES {
                bail!("release signature exceeds {MAX_SIG_BYTES} bytes");
            }
            sig_bytes.extend_from_slice(&chunk);
        }
        Some(String::from_utf8(sig_bytes).context("release signature is not valid UTF-8")?)
    } else {
        None
    };
    verify_staged_package(
        installer,
        &sums_bytes,
        signature_text.as_deref(),
        public_key,
        cfg!(not(debug_assertions)),
        asset_name,
    )
    .await
}

#[cfg(any(target_os = "windows", test))]
fn verify_ed25519_signature(
    message: &[u8],
    signature_hex: &str,
    public_key_hex: &str,
) -> Result<()> {
    let public_key =
        hex::decode(public_key_hex.trim()).context("update signing public key is not valid hex")?;
    if public_key.len() != 32 {
        bail!(
            "update signing public key must be 32 bytes (64 hex chars), got {} bytes",
            public_key.len()
        );
    }
    let signature =
        hex::decode(signature_hex.trim()).context("release signature is not valid hex")?;
    if signature.len() != 64 {
        bail!(
            "release Ed25519 signature must be 64 bytes (128 hex chars), got {} bytes",
            signature.len()
        );
    }
    let key = ring::signature::UnparsedPublicKey::new(&ring::signature::ED25519, &public_key);
    key.verify(message, &signature)
        .map_err(|_| anyhow::anyhow!("Ed25519 signature verification failed for SHA256SUMS.txt"))
}

#[cfg(not(target_os = "windows"))]
async fn verify_staged_installer_checksum(
    _installer: &std::path::Path,
    _release_tag: &str,
    _asset_name: &str,
) -> Result<()> {
    bail!("automatic installation is not available on this platform")
}

#[cfg(target_os = "windows")]
fn launch_installer(installer: &std::path::Path) -> Result<()> {
    use std::os::windows::process::CommandExt;
    const CREATE_NO_WINDOW: u32 = 0x0800_0000;
    let mut command = std::process::Command::new(installer);
    command.creation_flags(CREATE_NO_WINDOW);
    command
        .args([
            "/SP-",
            "/SILENT",
            "/SUPPRESSMSGBOXES",
            "/CLOSEAPPLICATIONS",
            "/RESTARTAPPLICATIONS",
            "/LOG",
        ])
        .spawn()
        .with_context(|| format!("failed to launch {}", installer.display()))?;
    Ok(())
}

#[cfg(not(target_os = "windows"))]
async fn stage_installer(
    _version: &str,
    _asset_name: &str,
    _download_url: &str,
) -> Result<PathBuf> {
    bail!("automatic installation is not available on this platform")
}

#[cfg(not(target_os = "windows"))]
fn launch_installer(_installer: &std::path::Path) -> Result<()> {
    bail!("automatic installation is not available on this platform")
}

fn display_version(version: &str) -> &str {
    version.trim().trim_start_matches(['v', 'V'])
}

fn canonical_release_tag(version: &str) -> String {
    format!("v{}", display_version(version))
}

fn release_page_url(version: &str) -> String {
    let tag = canonical_release_tag(version);
    format!(
        "https://github.com/{REPOSITORY_OWNER}/{REPOSITORY_NAME}/releases/tag/{}",
        percent_encoding::utf8_percent_encode(&tag, percent_encoding::NON_ALPHANUMERIC)
    )
}

fn release_notes_text(release: &Release) -> String {
    let notes = release
        .body
        .as_deref()
        .map(str::trim)
        .filter(|notes| !notes.is_empty())
        .unwrap_or("This update includes fixes and improvements.");

    let mut chars = notes.chars();
    let shortened = chars.by_ref().take(6_000).collect::<String>();
    if chars.next().is_some() {
        format!("{shortened}\n\n…")
    } else {
        shortened
    }
}

fn release_notes(release: &Release) -> slint::StyledText {
    let notes = release_notes_text(release);

    slint::StyledText::from_markdown(&notes)
        .unwrap_or_else(|_| slint::StyledText::from_plain_text(&notes))
}

fn project_settings(
    views: UpdateViews,
    state: SettingsUpdateState,
    version: &str,
    action: SettingsUpdateAction,
    enabled: bool,
) {
    let version = version.to_owned();
    let _ = slint::invoke_from_event_loop(move || {
        if let Some(ui) = views.ui.upgrade() {
            ui.set_settings_update_state(state as i32);
            ui.set_settings_update_version(version.as_str().into());
            ui.set_settings_update_action_kind(action as i32);
            ui.set_settings_update_action_enabled(enabled);
        }
        if let Some(tray) = views.tray.as_ref() {
            tray.set_update_state(state as i32);
            tray.set_update_version(version.as_str().into());
            if !matches!(state, SettingsUpdateState::Available) {
                tray.set_update_can_install(false);
            }
        }
    });
}

fn project_available_update(views: UpdateViews, update: AvailableUpdate) {
    let version = display_version(&update.release.version).to_owned();
    let notes = release_notes(&update.release);
    let can_install = update.can_install;
    let _ = slint::invoke_from_event_loop(move || {
        if let Some(ui) = views.ui.upgrade() {
            ui.set_update_dialog_version(version.into());
            ui.set_update_dialog_notes(notes);
            ui.set_update_dialog_can_install(can_install);
            ui.set_update_dialog_status_state(DialogStatus::None as i32);
            ui.set_update_installing(false);
            ui.set_update_dialog_open(true);
        }
        if let Some(tray) = views.tray.as_ref() {
            tray.set_update_can_install(can_install);
            tray.set_update_installing(false);
        }
    });
}

fn project_installing(views: UpdateViews, version: &str) {
    let version = display_version(version).to_owned();
    let _ = slint::invoke_from_event_loop(move || {
        if let Some(ui) = views.ui.upgrade() {
            ui.set_update_dialog_version(version.into());
            ui.set_update_installing(true);
            ui.set_update_dialog_status_state(DialogStatus::Downloading as i32);
        }
        if let Some(tray) = views.tray.as_ref() {
            tray.set_update_installing(true);
        }
    });
}

fn project_install_error(views: UpdateViews, status: DialogStatus) {
    let _ = slint::invoke_from_event_loop(move || {
        if let Some(ui) = views.ui.upgrade() {
            ui.set_update_installing(false);
            ui.set_update_dialog_status_state(status as i32);
        }
        if let Some(tray) = views.tray.as_ref() {
            tray.set_update_installing(false);
        }
    });
}

fn close_update_dialog(views: UpdateViews) {
    let _ = slint::invoke_from_event_loop(move || {
        if let Some(ui) = views.ui.upgrade() {
            ui.set_update_dialog_open(false);
        }
        if let Some(tray) = views.tray.as_ref() {
            tray.set_update_installing(false);
        }
    });
}

#[cfg(any(target_os = "windows", test))]
pub(crate) fn parse_sha256sums(contents: &str, filename: &str) -> Option<String> {
    for line in contents.lines() {
        let line = line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let mut parts = line.split_whitespace();
        let (Some(digest), Some(name)) = (parts.next(), parts.next()) else {
            continue;
        };
        let normalized_name = name.trim_start_matches('*');
        if normalized_name == filename
            && digest.len() == 64
            && digest.bytes().all(|b| b.is_ascii_hexdigit())
        {
            return Some(digest.to_ascii_lowercase());
        }
    }
    None
}

#[cfg(test)]
pub(crate) fn verify_bytes_sha256(bytes: &[u8], expected_hex: &str) -> bool {
    let actual: [u8; 32] = sha2::Sha256::digest(bytes).into();
    verify_digest_sha256(&actual, expected_hex)
}

#[cfg(any(target_os = "windows", test))]
pub(crate) fn verify_digest_sha256(actual: &[u8; 32], expected_hex: &str) -> bool {
    let expected = expected_hex.trim();
    if expected.len() != 64 || !expected.bytes().all(|b| b.is_ascii_hexdigit()) {
        return false;
    }
    let actual_hex = hex::encode(actual);
    actual_hex
        .as_bytes()
        .iter()
        .zip(expected.to_ascii_lowercase().as_bytes().iter())
        .fold(0u8, |acc, (a, b)| acc | (a ^ b))
        == 0
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_and_verifies_release_sha256sums() {
        let payload = b"rusty-stremio-installer-bytes";
        let digest = hex::encode(sha2::Sha256::digest(payload));
        let manifest = format!(
            "{digest}  RustyStremioSetup-v1.0.6-x64.exe\n0000000000000000000000000000000000000000000000000000000000000000 *other.zip\n"
        );
        assert_eq!(
            parse_sha256sums(&manifest, "RustyStremioSetup-v1.0.6-x64.exe").as_deref(),
            Some(digest.as_str())
        );
        assert_eq!(parse_sha256sums(&manifest, "missing.exe"), None);
        assert!(verify_bytes_sha256(payload, &digest));
        assert!(!verify_bytes_sha256(b"tampered", &digest));
        assert!(!verify_bytes_sha256(payload, "not-a-digest"));
    }

    #[test]
    fn installer_asset_names_reject_traversal() {
        assert!(is_safe_asset_file_name("RustyStremioSetup-v1.0.0-x64.exe"));
        assert!(!is_safe_asset_file_name("../evil.exe"));
        assert!(!is_safe_asset_file_name("dir\\evil.exe"));
        assert!(!is_safe_asset_file_name(""));
        assert!(!is_safe_asset_file_name(".hidden.exe"));
    }

    #[test]
    fn github_download_urls_reject_untrusted_hosts_and_schemes() {
        let parse = |value: &str| url::Url::parse(value).expect("valid test URL");
        assert!(is_trusted_github_download_url(&parse(
            "https://github.com/m7kor/RustyStremio/releases/download/v1.2.3/file.exe"
        )));
        assert!(is_trusted_github_download_url(&parse(
            "https://release-assets.githubusercontent.com/github-production-release-asset/file"
        )));
        assert!(is_trusted_github_download_url(&parse(
            "https://objects.githubusercontent.com/file"
        )));
        assert!(!is_trusted_github_download_url(&parse(
            "http://github.com/m7kor/RustyStremio/file"
        )));
        assert!(!is_trusted_github_download_url(&parse(
            "https://github.com.evil.example/file"
        )));
        assert!(!is_trusted_github_download_url(&parse(
            "https://github.com@evil.example/file"
        )));
        assert!(!is_trusted_github_download_url(&parse(
            "https://evil.githubusercontent.com.evil.example/file"
        )));
        assert!(!is_trusted_github_download_url(&parse(
            "https://github.com:8443/m7kor/RustyStremio/file"
        )));
    }

    #[cfg(target_os = "windows")]
    #[test]
    fn windows_installer_asset_selects_the_setup_executable() {
        let release = Release {
            version: "1.3.0".to_owned(),
            assets: vec![
                ReleaseAsset {
                    name: "rusty-stremio-v1.3.0-x86_64-pc-windows-msvc.zip".to_owned(),
                    download_url: "https://github.com/example/update.zip".to_owned(),
                },
                ReleaseAsset {
                    name: "RustyStremioSetup-v1.3.0-x64.exe".to_owned(),
                    download_url: "https://github.com/example/RustyStremioSetup-v1.3.0-x64.exe"
                        .to_owned(),
                },
            ],
            ..Release::default()
        };
        let (name, url) = native_installer_asset(&release).expect("setup executable");
        assert_eq!(name, "RustyStremioSetup-v1.3.0-x64.exe");
        assert!(url.ends_with("/RustyStremioSetup-v1.3.0-x64.exe"));
        assert!(has_native_installer(&release));
    }

    #[test]
    fn stable_release_filter_rejects_prereleases() {
        assert!(is_stable("v1.2.3"));
        assert!(!is_stable("v1.2.3-beta.1"));
    }

    #[test]
    fn latest_stable_release_is_selected_independently_of_api_order() {
        let releases = ["1.1.0", "1.3.0-beta.1", "1.2.0"]
            .into_iter()
            .map(|version| Release {
                version: version.to_owned(),
                ..Release::default()
            });

        let release = latest_stable_release(releases, "1.0.0").expect("new release");
        assert_eq!(release.version, "1.2.0");
    }

    #[test]
    fn latest_stable_release_skips_github_prerelease_flag() {
        let releases = [
            Release {
                version: "1.4.0".to_owned(),
                prerelease: true,
                ..Release::default()
            },
            Release {
                version: "1.2.0".to_owned(),
                ..Release::default()
            },
        ];

        let release = latest_stable_release(releases, "1.0.0").expect("stable release");
        assert_eq!(release.version, "1.2.0");
    }

    #[test]
    fn release_urls_and_api_lookups_use_the_versioned_tag() {
        assert_eq!(canonical_release_tag("1.2.3"), "v1.2.3");
        assert_eq!(canonical_release_tag("v1.2.3"), "v1.2.3");
        assert!(release_page_url("1.2.3").ends_with("/v1%2E2%2E3"));
    }

    #[test]
    fn updater_targets_the_published_repository() {
        assert_eq!(REPOSITORY_OWNER, "m7kor");
        assert_eq!(REPOSITORY_NAME, "RustyStremio");
    }

    #[test]
    fn release_notes_are_bounded() {
        let release = Release {
            body: Some("x".repeat(7_000)),
            ..Release::default()
        };
        assert!(release_notes_text(&release).chars().count() < 6_010);
    }

    #[test]
    fn ed25519_signature_verification_accepts_valid_and_rejects_tampered() {
        use ring::{
            rand::SystemRandom,
            signature::{Ed25519KeyPair, KeyPair},
        };

        let rng = SystemRandom::new();
        let pkcs8 = Ed25519KeyPair::generate_pkcs8(&rng).expect("generate ed25519 keypair");
        let key_pair = Ed25519KeyPair::from_pkcs8(pkcs8.as_ref()).expect("load keypair");
        let public_key_hex = hex::encode(key_pair.public_key().as_ref());

        let message = b"aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa  RustyStremioSetup-v1.3.0-x64.exe\n";
        let sig_hex = format!("{}\n", hex::encode(key_pair.sign(message).as_ref()));

        verify_ed25519_signature(message, &sig_hex, &public_key_hex)
            .expect("valid signature must pass");
        assert!(verify_ed25519_signature(b"tampered manifest", &sig_hex, &public_key_hex).is_err());

        let other_pkcs8 = Ed25519KeyPair::generate_pkcs8(&rng).expect("generate second keypair");
        let other_key = Ed25519KeyPair::from_pkcs8(other_pkcs8.as_ref()).expect("load keypair");
        let other_pub_hex = hex::encode(other_key.public_key().as_ref());
        assert!(verify_ed25519_signature(message, &sig_hex, &other_pub_hex).is_err());
        assert!(verify_ed25519_signature(message, "not-hex", &public_key_hex).is_err());
        assert!(verify_ed25519_signature(message, &sig_hex, "abcd").is_err());
    }

    fn generate_signing_keypair() -> (ring::signature::Ed25519KeyPair, String) {
        use ring::{
            rand::SystemRandom,
            signature::{Ed25519KeyPair, KeyPair},
        };
        let rng = SystemRandom::new();
        let pkcs8 = Ed25519KeyPair::generate_pkcs8(&rng).expect("generate ed25519 keypair");
        let key_pair = Ed25519KeyPair::from_pkcs8(pkcs8.as_ref()).expect("load keypair");
        let public_key_hex = hex::encode(key_pair.public_key().as_ref());
        (key_pair, public_key_hex)
    }

    #[tokio::test]
    async fn signed_release_pipeline_accepts_valid_and_rejects_tampering() {
        let (key_pair, public_key_hex) = generate_signing_keypair();
        let dir = std::env::temp_dir().join(format!(
            "rustystremio-updater-test-{}",
            uuid::Uuid::new_v4()
        ));
        std::fs::create_dir_all(&dir).expect("temp dir");
        let installer = dir.join("RustyStremioSetup-v1.3.0-x64.exe");
        let payload = b"rusty-stremio-installer-payload-v1";
        std::fs::write(&installer, payload).expect("write installer");
        let asset_name = "RustyStremioSetup-v1.3.0-x64.exe";
        let digest = hex::encode(sha2::Sha256::digest(payload));
        let manifest = format!(
            "{digest}  {asset_name}\n0000000000000000000000000000000000000000000000000000000000000000 *other.zip\n"
        );
        let signature = format!(
            "{}\n",
            hex::encode(key_pair.sign(manifest.as_bytes()).as_ref())
        );

        verify_staged_package(
            &installer,
            manifest.as_bytes(),
            Some(&signature),
            Some(&public_key_hex),
            true,
            asset_name,
        )
        .await
        .expect("valid signed release must verify");

        // A modified installer must fail the SHA-256 check even with a valid manifest signature.
        let tampered = dir.join("tampered.exe");
        std::fs::write(&tampered, b"tampered-installer").expect("write tampered");
        assert!(
            verify_staged_package(
                &tampered,
                manifest.as_bytes(),
                Some(&signature),
                Some(&public_key_hex),
                true,
                asset_name,
            )
            .await
            .is_err()
        );

        // A modified manifest must fail signature verification.
        let tampered_manifest = format!(
            "{}  {asset_name}\n",
            hex::encode(sha2::Sha256::digest(b"tampered-installer"))
        );
        assert!(
            verify_staged_package(
                &installer,
                tampered_manifest.as_bytes(),
                Some(&signature),
                Some(&public_key_hex),
                true,
                asset_name,
            )
            .await
            .is_err()
        );

        // A signature from another key must be rejected.
        let (other_key, _other_public) = generate_signing_keypair();
        let wrong_signature = format!(
            "{}\n",
            hex::encode(other_key.sign(manifest.as_bytes()).as_ref())
        );
        assert!(
            verify_staged_package(
                &installer,
                manifest.as_bytes(),
                Some(&wrong_signature),
                Some(&public_key_hex),
                true,
                asset_name,
            )
            .await
            .is_err()
        );

        // A signing key requires a signature, and release builds refuse missing keys.
        assert!(
            verify_staged_package(
                &installer,
                manifest.as_bytes(),
                None,
                Some(&public_key_hex),
                true,
                asset_name,
            )
            .await
            .is_err()
        );
        assert!(
            verify_staged_package(
                &installer,
                manifest.as_bytes(),
                None,
                None,
                true,
                asset_name,
            )
            .await
            .is_err()
        );
        // Debug builds may fall back to checksum-only verification.
        verify_staged_package(
            &installer,
            manifest.as_bytes(),
            None,
            None,
            false,
            asset_name,
        )
        .await
        .expect("debug unsigned fallback");

        // Missing asset entry is rejected even with a valid signature.
        let other_manifest =
            "0000000000000000000000000000000000000000000000000000000000000000  other.zip\n";
        let other_sig = format!(
            "{}\n",
            hex::encode(key_pair.sign(other_manifest.as_bytes()).as_ref())
        );
        assert!(
            verify_staged_package(
                &installer,
                other_manifest.as_bytes(),
                Some(&other_sig),
                Some(&public_key_hex),
                true,
                asset_name,
            )
            .await
            .is_err()
        );
        // Unsafe asset names are rejected before parsing the manifest.
        assert!(
            verify_staged_package(
                &installer,
                manifest.as_bytes(),
                Some(&signature),
                Some(&public_key_hex),
                true,
                "../escape.exe",
            )
            .await
            .is_err()
        );

        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn installer_handoff_preserves_the_staged_path() {
        let (request, launcher) = installer_handoff();
        request
            .queue(PathBuf::from("rusty-stremio-installer.exe"))
            .unwrap();

        assert_eq!(
            launcher.take_pending(),
            Some(PathBuf::from("rusty-stremio-installer.exe"))
        );
    }
}
