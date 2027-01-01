use std::{
    path::{Path, PathBuf},
    sync::OnceLock,
};

use anyhow::{Context, Result, anyhow};

static APP_PATHS: OnceLock<AppPaths> = OnceLock::new();

const PORTABLE_MARKER_FILE: &str = "portable.flag";
const PORTABLE_DATA_DIR: &str = "data";
const DATA_DIR_NAME: &str = "RustyStremio";
const LEGACY_DATA_DIR_NAME: &str = "stremio-native";

fn portable_root_for(executable: Option<&Path>, env_override: Option<PathBuf>) -> Option<PathBuf> {
    if let Some(root) = env_override {
        return Some(root);
    }
    let directory = executable?.parent()?;
    directory
        .join(PORTABLE_MARKER_FILE)
        .is_file()
        .then(|| directory.join(PORTABLE_DATA_DIR))
}

fn portable_root() -> Option<PathBuf> {
    // Prefer the new override name while keeping the historical variable as a
    // compatibility alias for existing scripts and test harnesses.
    let env_override = std::env::var_os("RUSTYSTREMIO_DATA_DIR")
        .filter(|value| !value.is_empty())
        .or_else(|| std::env::var_os("STREMIO_DATA_DIR").filter(|value| !value.is_empty()))
        .map(PathBuf::from);
    let executable = std::env::current_exe().ok();
    portable_root_for(executable.as_deref(), env_override)
}

fn copy_directory_recursive(source: &Path, destination: &Path) -> Result<()> {
    std::fs::create_dir_all(destination)
        .with_context(|| format!("failed to create {}", destination.display()))?;
    for entry in
        std::fs::read_dir(source).with_context(|| format!("failed to read {}", source.display()))?
    {
        let entry = entry?;
        let file_type = entry.file_type()?;
        let target = destination.join(entry.file_name());
        if file_type.is_dir() {
            copy_directory_recursive(&entry.path(), &target)?;
        } else if file_type.is_file() {
            std::fs::copy(entry.path(), &target).with_context(|| {
                format!(
                    "failed to migrate {} to {}",
                    entry.path().display(),
                    target.display()
                )
            })?;
        }
    }
    Ok(())
}

fn rewrite_json_path_value(value: &mut serde_json::Value, from: &str, to: &str) {
    match value {
        serde_json::Value::String(text) => {
            if let Some(rest) = text.strip_prefix(from)
                && (rest.is_empty() || rest.starts_with(['\\', '/']))
            {
                *text = format!("{to}{rest}");
            }
        }
        serde_json::Value::Array(items) => {
            for item in items {
                rewrite_json_path_value(item, from, to);
            }
        }
        serde_json::Value::Object(map) => {
            for item in map.values_mut() {
                rewrite_json_path_value(item, from, to);
            }
        }
        _ => {}
    }
}

/// Updates absolute paths embedded in migrated JSON settings (notably the
/// stream server's `cacheRoot`) so the first launch after migration cannot
/// recreate the legacy directory or point at the old cache location.
fn rewrite_migrated_settings_paths(target: &Path, legacy: &Path) {
    let from = legacy.to_string_lossy();
    let to = target.to_string_lossy();
    if from.is_empty() || from == to {
        return;
    }
    for relative in ["streaming-server/settings.json", "settings.json"] {
        let path = target.join(relative);
        let Ok(raw) = std::fs::read_to_string(&path) else {
            continue;
        };
        let Ok(mut value) = serde_json::from_str::<serde_json::Value>(&raw) else {
            continue;
        };
        rewrite_json_path_value(&mut value, &from, &to);
        let Ok(serialized) = serde_json::to_vec_pretty(&value) else {
            continue;
        };
        let temporary = path.with_extension(format!("json.tmp-{}", uuid::Uuid::new_v4()));
        if std::fs::write(&temporary, serialized).is_err() {
            let _ = std::fs::remove_file(&temporary);
            continue;
        }
        if std::fs::rename(&temporary, &path).is_err() {
            let _ = std::fs::remove_file(&temporary);
        }
    }
}

/// Moves data from the pre-rebrand `stremio-native` directory to the new
/// `RustyStremio` location on first launch. Rename is atomic on the same volume;
/// if it fails (for example due to a locked file), a staged recursive copy is
/// used and the legacy directory is left untouched as a backup.
fn migrate_legacy_data_root(legacy: &Path, target: &Path) -> Result<bool> {
    if target.exists() || !legacy.is_dir() {
        return Ok(false);
    }
    let Some(parent) = target.parent() else {
        return Ok(false);
    };
    std::fs::create_dir_all(parent)
        .with_context(|| format!("failed to create {}", parent.display()))?;
    if std::fs::rename(legacy, target).is_ok() {
        rewrite_migrated_settings_paths(target, legacy);
        return Ok(true);
    }
    let staging = parent.join(format!(
        "{DATA_DIR_NAME}.migrating-{}",
        uuid::Uuid::new_v4()
    ));
    let copied = copy_directory_recursive(legacy, &staging);
    if let Err(error) = copied {
        let _ = std::fs::remove_dir_all(&staging);
        return Err(error);
    }
    match std::fs::rename(&staging, target) {
        Ok(()) => {
            rewrite_migrated_settings_paths(target, legacy);
            Ok(true)
        }
        Err(error) => {
            let _ = std::fs::remove_dir_all(&staging);
            if target.exists() {
                Ok(false)
            } else {
                Err(error).with_context(|| {
                    format!(
                        "failed to activate migrated data directory {}",
                        target.display()
                    )
                })
            }
        }
    }
}

fn directory_contains_files(directory: &Path) -> bool {
    let Ok(entries) = std::fs::read_dir(directory) else {
        // Treat an unreadable directory as non-empty so migration never
        // removes or replaces data it could not inspect.
        return true;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if path.is_file() {
            return true;
        }
        if path.is_dir() && directory_contains_files(&path) {
            return true;
        }
    }
    false
}

fn resolve_platform_data_root(base: &Path) -> Result<PathBuf> {
    let target = base.join(DATA_DIR_NAME);
    let legacy = base.join(LEGACY_DATA_DIR_NAME);
    let target_is_empty = target.is_dir() && !directory_contains_files(&target);
    if (!target.exists() || target_is_empty) && legacy.is_dir() {
        if target_is_empty {
            let _ = std::fs::remove_dir_all(&target);
        }
        if migrate_legacy_data_root(&legacy, &target).is_err() {
            // Never strand the user on an empty profile when the existing
            // data directory cannot be moved. Keep using it until the next
            // launch can migrate successfully.
            return Ok(legacy);
        }
    }
    Ok(target)
}

fn platform_data_root() -> Result<PathBuf> {
    let platform_root = dirs::data_local_dir().ok_or_else(|| {
        anyhow!("the operating system did not provide a local application-data directory")
    })?;
    resolve_platform_data_root(&platform_root)
}

#[derive(Clone, Debug)]
pub(crate) struct AppPaths {
    root: PathBuf,
    database: PathBuf,
    logs: PathBuf,
    image_cache: PathBuf,
    streaming_server: PathBuf,
    streaming_server_cache: PathBuf,
    mpv: PathBuf,
    plugins: PathBuf,
    updates: PathBuf,
    downloads: PathBuf,
}

impl AppPaths {
    fn from_root(root: PathBuf) -> Self {
        let cache = root.join("cache");
        Self {
            database: root.join("stremio.db"),
            logs: root.join("logs"),
            image_cache: cache.join("image-cache-v1"),
            streaming_server: root.join("streaming-server"),
            streaming_server_cache: cache.join("streaming-server"),
            mpv: root.join("mpv"),
            plugins: root.join("plugins"),
            updates: root.join("updates"),
            downloads: root.join("downloads"),
            root,
        }
    }

    fn resolve() -> Result<Self> {
        let root = portable_root().map_or_else(platform_data_root, Ok)?;
        Ok(Self::from_root(root))
    }

    fn create_directories(&self) -> Result<()> {
        let directories = [
            &self.root,
            &self.logs,
            &self.image_cache,
            &self.streaming_server,
            &self.streaming_server.join("logs"),
            &self.streaming_server.join("localFiles"),
            &self.streaming_server_cache,
            &self.mpv,
            &self.plugins,
            &self.updates,
            &self.downloads,
        ];
        for directory in &directories {
            std::fs::create_dir_all(directory)
                .with_context(|| format!("failed to create {}", directory.display()))?;
        }
        // User data contains profile metadata, watch history, and logs. Keep
        // the data root and every subdirectory owner-only on Unix. On Windows
        // apply an explicit protected DACL granting only the current user (and
        // SYSTEM for backup/restore) so portable and redirected data roots are
        // not left with a shared parent directory's ACL.
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            for directory in &directories {
                let _ = std::fs::set_permissions(directory, std::fs::Permissions::from_mode(0o700));
            }
            let mut files = Vec::new();
            if let Some(parent) = self.database.parent() {
                let name = self
                    .database
                    .file_name()
                    .and_then(|value| value.to_str())
                    .unwrap_or("stremio.db");
                files.push(self.database.clone());
                files.push(parent.join(format!("{name}-wal")));
                files.push(parent.join(format!("{name}-shm")));
            }
            files.push(self.logs.join("stremio.log"));
            for file in files {
                if file.exists() {
                    let _ = std::fs::set_permissions(&file, std::fs::Permissions::from_mode(0o600));
                }
            }
        }
        #[cfg(windows)]
        if let Some(sid) = windows_current_user_sid() {
            for directory in &directories {
                let _ = windows_apply_owner_only_dacl(directory, &sid);
            }
        }
        Ok(())
    }

    pub(crate) fn root(&self) -> &Path {
        &self.root
    }

    pub(crate) fn database(&self) -> &Path {
        &self.database
    }

    pub(crate) fn logs(&self) -> &Path {
        &self.logs
    }

    pub(crate) fn image_cache(&self) -> &Path {
        &self.image_cache
    }

    pub(crate) fn streaming_server(&self) -> &Path {
        &self.streaming_server
    }

    pub(crate) fn streaming_server_cache(&self) -> &Path {
        &self.streaming_server_cache
    }

    pub(crate) fn mpv(&self) -> &Path {
        &self.mpv
    }

    #[cfg(any(feature = "plugins", test))]
    pub(crate) fn plugins(&self) -> &Path {
        &self.plugins
    }

    #[cfg(any(target_os = "windows", test))]
    pub(crate) fn updates(&self) -> &Path {
        &self.updates
    }

    pub(crate) fn downloads(&self) -> &Path {
        &self.downloads
    }
}

/// Best-effort owner-only permissions for data directories and existing data
/// files. Called after the logger and database create their files.
pub(crate) fn harden_data_permissions() {
    #[cfg(unix)]
    if let Some(paths) = APP_PATHS.get() {
        use std::os::unix::fs::PermissionsExt;
        let mut files = vec![
            paths.database().to_path_buf(),
            paths.logs().join("stremio.log"),
        ];
        if let Some(parent) = paths.database().parent() {
            let name = paths
                .database()
                .file_name()
                .and_then(|value| value.to_str())
                .unwrap_or("stremio.db");
            files.push(parent.join(format!("{name}-wal")));
            files.push(parent.join(format!("{name}-shm")));
        }
        for file in files {
            if file.exists() {
                let _ = std::fs::set_permissions(&file, std::fs::Permissions::from_mode(0o600));
            }
        }
    }
    #[cfg(windows)]
    if let Some(paths) = APP_PATHS.get() {
        let Some(sid) = windows_current_user_sid() else {
            return;
        };
        let mut targets = vec![
            paths.root().to_path_buf(),
            paths.logs().to_path_buf(),
            paths.image_cache().to_path_buf(),
            paths.streaming_server().to_path_buf(),
            paths.streaming_server_cache().to_path_buf(),
            paths.mpv().to_path_buf(),
            paths.downloads().to_path_buf(),
        ];
        for file in [
            paths.database().to_path_buf(),
            paths.logs().join("stremio.log"),
        ] {
            targets.push(file);
        }
        if let Some(parent) = paths.database().parent() {
            let name = paths
                .database()
                .file_name()
                .and_then(|value| value.to_str())
                .unwrap_or("stremio.db");
            targets.push(parent.join(format!("{name}-wal")));
            targets.push(parent.join(format!("{name}-shm")));
        }
        for target in targets {
            if target.exists() {
                let _ = windows_apply_owner_only_dacl(&target, &sid);
            }
        }
    }
}

#[cfg(windows)]
fn windows_current_user_sid() -> Option<String> {
    use windows_sys::Win32::Foundation::{CloseHandle, LocalFree};
    use windows_sys::Win32::Security::Authorization::ConvertSidToStringSidW;
    use windows_sys::Win32::Security::{GetTokenInformation, TOKEN_QUERY, TOKEN_USER, TokenUser};
    use windows_sys::Win32::System::Threading::{GetCurrentProcess, OpenProcessToken};

    // SAFETY: Win32 security calls use valid local out-parameters, the token
    // handle is closed on every path, the token buffer is sized from the
    // documented two-call pattern, TOKEN_USER is read with read_unaligned, and
    // ConvertSidToStringSidW's allocation is freed with LocalFree once.
    unsafe {
        let mut token = std::ptr::null_mut();
        if OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token) == 0 {
            return None;
        }
        let mut needed = 0_u32;
        GetTokenInformation(token, TokenUser, std::ptr::null_mut(), 0, &mut needed);
        if needed == 0 {
            CloseHandle(token);
            return None;
        }
        let mut buffer = vec![0_u8; needed as usize];
        if GetTokenInformation(
            token,
            TokenUser,
            buffer.as_mut_ptr().cast(),
            needed,
            &mut needed,
        ) == 0
        {
            CloseHandle(token);
            return None;
        }
        let user = std::ptr::read_unaligned(buffer.as_ptr().cast::<TOKEN_USER>());
        let mut sid_string = std::ptr::null_mut();
        let converted = ConvertSidToStringSidW(user.User.Sid, &mut sid_string);
        CloseHandle(token);
        if converted == 0 || sid_string.is_null() {
            return None;
        }
        let length = (0..)
            .position(|index| *sid_string.add(index) == 0)
            .unwrap_or_default();
        let sid = String::from_utf16_lossy(std::slice::from_raw_parts(sid_string, length));
        LocalFree(sid_string.cast());
        Some(sid)
    }
}

#[cfg(windows)]
fn windows_apply_owner_only_dacl(path: &Path, user_sid: &str) -> bool {
    use std::os::windows::ffi::OsStrExt;
    use windows_sys::Win32::Foundation::LocalFree;
    use windows_sys::Win32::Security::Authorization::{
        ConvertStringSecurityDescriptorToSecurityDescriptorW, SDDL_REVISION_1, SE_FILE_OBJECT,
        SetNamedSecurityInfoW,
    };
    use windows_sys::Win32::Security::{
        DACL_SECURITY_INFORMATION, GetSecurityDescriptorDacl, PROTECTED_DACL_SECURITY_INFORMATION,
    };

    // Protected DACL: inherit to files/folders, full control for the current
    // user and SYSTEM only. Administrators can still take ownership if needed.
    let sddl = format!("D:P(A;OICI;FA;;;{user_sid})(A;OICI;FA;;;SY)");
    let sddl_wide: Vec<u16> = sddl.encode_utf16().chain(std::iter::once(0)).collect();
    let path_wide: Vec<u16> = path
        .as_os_str()
        .encode_wide()
        .chain(std::iter::once(0))
        .collect();
    // SAFETY: Both wide strings are NUL-terminated and live across the calls.
    // The security descriptor returned by
    // ConvertStringSecurityDescriptorToSecurityDescriptorW is live until
    // LocalFree, its DACL pointer is borrowed for SetNamedSecurityInfoW, and
    // LocalFree releases it exactly once.
    unsafe {
        let mut descriptor = std::ptr::null_mut();
        if ConvertStringSecurityDescriptorToSecurityDescriptorW(
            sddl_wide.as_ptr(),
            SDDL_REVISION_1,
            &mut descriptor,
            std::ptr::null_mut(),
        ) == 0
        {
            return false;
        }
        let mut present = 0;
        let mut dacl = std::ptr::null_mut();
        let mut defaulted = 0;
        let has_dacl =
            GetSecurityDescriptorDacl(descriptor, &mut present, &mut dacl, &mut defaulted) != 0
                && present != 0;
        let applied = has_dacl
            && SetNamedSecurityInfoW(
                path_wide.as_ptr(),
                SE_FILE_OBJECT,
                DACL_SECURITY_INFORMATION | PROTECTED_DACL_SECURITY_INFORMATION,
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                dacl,
                std::ptr::null_mut(),
            ) == 0;
        LocalFree(descriptor.cast());
        applied
    }
}

pub(crate) fn initialize() -> Result<&'static AppPaths> {
    if let Some(paths) = APP_PATHS.get() {
        return Ok(paths);
    }

    let paths = AppPaths::resolve()?;
    paths.create_directories()?;
    let _ = APP_PATHS.set(paths);
    APP_PATHS
        .get()
        .ok_or_else(|| anyhow!("application path registry could not be initialized"))
}

pub(crate) fn get() -> &'static AppPaths {
    if let Some(paths) = APP_PATHS.get() {
        return paths;
    }
    tracing::warn!("application paths were not initialized before use; using default location");
    APP_PATHS.get_or_init(|| {
        let root = portable_root()
            .or_else(|| dirs::data_local_dir().map(|dir| dir.join(DATA_DIR_NAME)))
            .unwrap_or_else(|| std::env::temp_dir().join(DATA_DIR_NAME));
        let paths = AppPaths::from_root(root);
        if let Err(error) = paths.create_directories() {
            tracing::error!(%error, "failed to create fallback application directories");
        }
        paths
    })
}

/// Returns true when data is stored beside the executable (portable mode) or
/// redirected through `STREMIO_DATA_DIR` for isolated testing.
pub(crate) fn is_portable() -> bool {
    portable_root().is_some()
}

#[cfg(test)]
mod tests {
    use super::{
        AppPaths, PORTABLE_MARKER_FILE, copy_directory_recursive, portable_root_for,
        resolve_platform_data_root,
    };
    use std::path::{Path, PathBuf};

    #[test]
    fn portable_marker_redirects_data_beside_executable() {
        let directory =
            std::env::temp_dir().join(format!("stremio-portable-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&directory).expect("portable dir");
        let executable = directory.join("RustyStremio.exe");
        assert_eq!(portable_root_for(Some(&executable), None), None);
        std::fs::write(directory.join(PORTABLE_MARKER_FILE), b"portable").expect("marker");
        assert_eq!(
            portable_root_for(Some(&executable), None),
            Some(directory.join("data"))
        );
        assert_eq!(
            portable_root_for(
                Some(Path::new("ignored.exe")),
                Some(PathBuf::from("override"))
            ),
            Some(PathBuf::from("override"))
        );
        let _ = std::fs::remove_dir_all(directory);
    }

    #[test]
    fn resolver_uses_rustystremio_suffix() {
        let base =
            std::env::temp_dir().join(format!("rustystremio-paths-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&base).expect("temp base");
        let root =
            resolve_platform_data_root(&base).expect("platform data directory should resolve");
        assert_eq!(
            root.file_name().and_then(|name| name.to_str()),
            Some("RustyStremio")
        );
        let _ = std::fs::remove_dir_all(base);
    }

    #[test]
    fn migrates_legacy_data_directory_on_first_resolve() {
        let base =
            std::env::temp_dir().join(format!("rustystremio-migrate-{}", uuid::Uuid::new_v4()));
        let legacy = base.join("stremio-native");
        std::fs::create_dir_all(legacy.join("logs")).expect("legacy dirs");
        std::fs::write(legacy.join("stremio.db"), b"database").expect("legacy db");
        std::fs::write(legacy.join("logs").join("stremio.log"), b"log").expect("legacy log");
        std::fs::create_dir_all(legacy.join("streaming-server")).expect("server dir");
        let old_cache = legacy.join("cache").join("streaming-server");
        let settings = serde_json::json!({
            "cacheRoot": old_cache.to_string_lossy(),
            "other": "keep",
        });
        std::fs::write(
            legacy.join("streaming-server").join("settings.json"),
            serde_json::to_vec(&settings).expect("settings json"),
        )
        .expect("settings write");
        let root = resolve_platform_data_root(&base).expect("resolve");
        assert_eq!(root, base.join("RustyStremio"));
        assert!(!legacy.exists());
        assert_eq!(
            std::fs::read(root.join("stremio.db")).expect("db"),
            b"database"
        );
        assert!(root.join("logs").join("stremio.log").is_file());
        let migrated: serde_json::Value = serde_json::from_slice(
            &std::fs::read(root.join("streaming-server").join("settings.json")).expect("settings"),
        )
        .expect("migrated settings");
        assert_eq!(
            migrated["cacheRoot"].as_str().expect("cache root"),
            root.join("cache")
                .join("streaming-server")
                .to_string_lossy()
        );
        assert_eq!(migrated["other"], "keep");
        // A second resolve keeps the already-migrated directory untouched.
        assert_eq!(
            resolve_platform_data_root(&base).expect("resolve again"),
            root
        );
        let _ = std::fs::remove_dir_all(base);
    }

    #[test]
    fn migrates_over_an_empty_precreated_target_directory() {
        let base =
            std::env::temp_dir().join(format!("rustystremio-empty-{}", uuid::Uuid::new_v4()));
        let legacy = base.join("stremio-native");
        std::fs::create_dir_all(legacy.join("logs")).expect("legacy dirs");
        std::fs::write(legacy.join("stremio.db"), b"database").expect("legacy db");
        let target = base.join("RustyStremio");
        std::fs::create_dir_all(target.join("cache")).expect("precreated target");
        let root = resolve_platform_data_root(&base).expect("resolve");
        assert_eq!(root, target);
        assert_eq!(
            std::fs::read(root.join("stremio.db")).expect("db"),
            b"database"
        );
        let _ = std::fs::remove_dir_all(base);
    }

    #[test]
    fn copy_fallback_preserves_nested_data() {
        let base = std::env::temp_dir().join(format!("rustystremio-copy-{}", uuid::Uuid::new_v4()));
        let source = base.join("source");
        let destination = base.join("destination");
        std::fs::create_dir_all(source.join("nested")).expect("source dirs");
        std::fs::write(source.join("nested").join("file.bin"), b"data").expect("source file");
        copy_directory_recursive(&source, &destination).expect("copy");
        assert_eq!(
            std::fs::read(destination.join("nested").join("file.bin")).expect("copied"),
            b"data"
        );
        let _ = std::fs::remove_dir_all(base);
    }

    #[test]
    fn every_derived_path_stays_below_root() {
        let paths = AppPaths::from_root(PathBuf::from("platform-data").join("RustyStremio"));
        let derived = [
            paths.database(),
            paths.logs(),
            paths.image_cache(),
            paths.streaming_server(),
            paths.streaming_server_cache(),
            paths.mpv(),
            paths.plugins(),
            paths.updates(),
            paths.downloads(),
        ];

        assert!(
            derived
                .into_iter()
                .all(|path| path.starts_with(paths.root()))
        );
    }
}
