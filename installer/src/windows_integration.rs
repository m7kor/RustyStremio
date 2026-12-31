use std::{
    path::{Path, PathBuf},
    process::Command,
};

#[cfg(windows)]
use std::os::windows::process::CommandExt as _;

#[cfg(windows)]
const CREATE_NO_WINDOW: u32 = 0x0800_0000;

const APP_EXE_NAME: &str = "RustyStremio.exe";
const LEGACY_EXE_NAME: &str = "stremio-native.exe";
const LEGACY_INNO_UNINSTALL_KEY: &str = r"HKCU\Software\Microsoft\Windows\CurrentVersion\Uninstall\{9B7477C6-8E3D-4EA7-A128-EB249D052C6C}_is1";
const LEGACY_UNINSTALL_KEY: &str =
    r"HKCU\Software\Microsoft\Windows\CurrentVersion\Uninstall\StremioNative";
const UNINSTALL_KEY: &str =
    r"HKCU\Software\Microsoft\Windows\CurrentVersion\Uninstall\RustyStremio";

fn hidden_command(program: impl AsRef<std::ffi::OsStr>) -> Command {
    let mut command = Command::new(program);
    #[cfg(windows)]
    {
        command.creation_flags(CREATE_NO_WINDOW);
    }
    command
}

pub fn default_install_dir() -> PathBuf {
    local_app_data().join("Programs").join("RustyStremio")
}

pub fn default_data_dir() -> PathBuf {
    local_app_data().join("RustyStremio")
}

fn legacy_data_dir() -> PathBuf {
    local_app_data().join("stremio-native")
}

fn local_app_data() -> PathBuf {
    std::env::var_os("LOCALAPPDATA")
        .map(PathBuf::from)
        .or_else(|| {
            std::env::var_os("USERPROFILE")
                .map(|profile| PathBuf::from(profile).join("AppData").join("Local"))
        })
        .unwrap_or_else(std::env::temp_dir)
}

pub fn kill_running_app() {
    for image in [APP_EXE_NAME, LEGACY_EXE_NAME] {
        let _ = hidden_command("taskkill")
            .args(["/IM", image, "/F", "/T"])
            .status();
    }
}

fn ps_quote(value: &str) -> String {
    value.replace('\'', "''")
}

fn run_powershell(script: &str) -> Result<(), String> {
    let output = hidden_command("powershell")
        .args([
            "-NoProfile",
            "-NonInteractive",
            "-ExecutionPolicy",
            "Bypass",
            "-Command",
            script,
        ])
        .output()
        .map_err(|error| error.to_string())?;
    if output.status.success() {
        Ok(())
    } else {
        let stderr = String::from_utf8_lossy(&output.stderr);
        Err(format!("PowerShell failed: {}", stderr.trim()))
    }
}

pub fn create_shortcuts(install_dir: &Path, desktop: bool) -> Result<(), String> {
    let exe = install_dir.join(APP_EXE_NAME);
    let exe = ps_quote(&exe.to_string_lossy());
    let working = ps_quote(&install_dir.to_string_lossy());
    let desktop_value = if desktop { "1" } else { "0" };
    let script = format!(
        r#"
$ErrorActionPreference = 'Stop'
$ws = New-Object -ComObject WScript.Shell
$exe = '{exe}'
$working = '{working}'
$wantsDesktop = '{desktop_value}' -eq '1'
$programs = [Environment]::GetFolderPath('Programs')
$desktop = [Environment]::GetFolderPath('Desktop')

function Remove-OwnedShortcut([string] $path) {{
    if (-not (Test-Path -LiteralPath $path)) {{ return }}
    try {{
        $sc = $ws.CreateShortcut($path)
        if ($sc.TargetPath -and ($sc.TargetPath -match '(?i)(?:stremio-native|rusty-stremio|RustyStremio)\.exe$')) {{
            Remove-Item -LiteralPath $path -Force
        }}
    }} catch {{ }}
}}

# Remove shortcuts created by earlier Stremio Native or Inno Setup installs,
# but only when they point at our executable, never someone else's app.
foreach ($dir in @($programs, $desktop)) {{
    if ($dir) {{
        foreach ($name in @('RustyStremio.lnk', 'Stremio Native.lnk', 'Stremio.lnk')) {{
            Remove-OwnedShortcut (Join-Path $dir $name)
        }}
    }}
}}

if ($programs) {{
    $sc = $ws.CreateShortcut((Join-Path $programs 'RustyStremio.lnk'))
    $sc.TargetPath = $exe
    $sc.WorkingDirectory = $working
    $sc.IconLocation = "$exe,0"
    $sc.Description = 'RustyStremio'
    $sc.Save()
}}
if ($desktop -and $wantsDesktop) {{
    $sc = $ws.CreateShortcut((Join-Path $desktop 'RustyStremio.lnk'))
    $sc.TargetPath = $exe
    $sc.WorkingDirectory = $working
    $sc.IconLocation = "$exe,0"
    $sc.Description = 'RustyStremio'
    $sc.Save()
}}
"#
    );
    run_powershell(&script)
}

pub fn remove_shortcuts() {
    let script = r#"
$ws = New-Object -ComObject WScript.Shell
$programs = [Environment]::GetFolderPath('Programs')
$desktop = [Environment]::GetFolderPath('Desktop')
$startup = [Environment]::GetFolderPath('Startup')

function Remove-OwnedShortcut([string] $path) {
    if (-not $path -or -not (Test-Path -LiteralPath $path)) { return }
    try {
        $sc = $ws.CreateShortcut($path)
        if ($sc.TargetPath -and ($sc.TargetPath -match '(?i)(?:stremio-native|rusty-stremio|RustyStremio)\.exe$')) {
            Remove-Item -LiteralPath $path -Force
        }
    } catch { }
}

foreach ($dir in @($programs, $desktop, $startup)) {
    if (-not $dir) { continue }
    foreach ($name in @('RustyStremio.lnk', 'Stremio Native.lnk', 'Stremio.lnk')) {
        Remove-OwnedShortcut (Join-Path $dir $name)
    }
}
"#;
    let _ = run_powershell(script);
}

pub fn has_desktop_shortcut(install_dir: &Path) -> bool {
    let exe = install_dir.join(APP_EXE_NAME);
    let exe = ps_quote(&exe.to_string_lossy());
    let script = format!(
        r#"
$ws = New-Object -ComObject WScript.Shell
$desktop = [Environment]::GetFolderPath('Desktop')
if (-not $desktop) {{ exit 1 }}
$exe = '{exe}'
foreach ($name in @('RustyStremio.lnk', 'Stremio Native.lnk', 'Stremio.lnk')) {{
    $path = Join-Path $desktop $name
    if (-not (Test-Path -LiteralPath $path)) {{ continue }}
    try {{
        $sc = $ws.CreateShortcut($path)
        if ($sc.TargetPath -and ($sc.TargetPath -ieq $exe)) {{ exit 0 }}
    }} catch {{ }}
}}
exit 1
"#
    );
    hidden_command("powershell")
        .args([
            "-NoProfile",
            "-NonInteractive",
            "-ExecutionPolicy",
            "Bypass",
            "-Command",
            &script,
        ])
        .status()
        .map(|status| status.success())
        .unwrap_or(false)
}

pub fn register_protocol(install_dir: &Path) {
    let exe = install_dir.join(APP_EXE_NAME);
    let exe_text = exe.to_string_lossy();
    let base = r"HKCU\Software\Classes\stremio";
    reg_add(base, None, "URL:RustyStremio - Stremio Protocol");
    reg_add(base, Some("URL Protocol"), "");
    reg_add(
        &format!("{base}\\DefaultIcon"),
        None,
        &format!("\"{exe_text}\",0"),
    );
    reg_add(
        &format!("{base}\\shell\\open\\command"),
        None,
        &format!("\"{exe_text}\" \"%1\""),
    );
}

pub fn register_uninstaller(install_dir: &Path, version: &str) {
    let uninstaller = install_dir.join("uninstall.exe");
    let exe = install_dir.join(APP_EXE_NAME);
    let key = UNINSTALL_KEY;
    reg_add(key, Some("DisplayName"), "RustyStremio");
    reg_add(key, Some("DisplayVersion"), version);
    reg_add(key, Some("Publisher"), "RustyStremio");
    reg_add(key, Some("InstallLocation"), &install_dir.to_string_lossy());
    reg_add(
        key,
        Some("DisplayIcon"),
        &format!("\"{}\",0", exe.to_string_lossy()),
    );
    reg_add(
        key,
        Some("UninstallString"),
        &format!(
            "\"{}\" --uninstall \"{}\"",
            uninstaller.to_string_lossy(),
            install_dir.to_string_lossy()
        ),
    );
    reg_add(key, Some("NoModify"), "1");
    reg_add(key, Some("NoRepair"), "1");
}

/// Remove the old Inno Setup / Stremio Native uninstall entries and legacy
/// install folders after the new installer has replaced their files.
pub fn cleanup_legacy_install(install_dir: &Path) {
    for key in [LEGACY_INNO_UNINSTALL_KEY, LEGACY_UNINSTALL_KEY] {
        let _ = hidden_command("reg").args(["delete", key, "/f"]).status();
    }
    for legacy in [
        local_app_data().join("Programs").join("stremio-native"),
        local_app_data().join("Programs").join("StremioNative"),
    ] {
        if legacy.exists() && !same_path(&legacy, install_dir) {
            let _ = std::fs::remove_dir_all(&legacy);
        }
    }
}

pub fn remove_registry() {
    let _ = hidden_command("reg")
        .args(["delete", UNINSTALL_KEY, "/f"])
        .status();
    for key in [LEGACY_INNO_UNINSTALL_KEY, LEGACY_UNINSTALL_KEY] {
        let _ = hidden_command("reg").args(["delete", key, "/f"]).status();
    }
    for (scheme, command_key) in [
        (
            r"HKCU\Software\Classes\stremio",
            r"HKCU\Software\Classes\stremio\shell\open\command",
        ),
        (
            r"HKCU\Software\Classes\magnet",
            r"HKCU\Software\Classes\magnet\shell\open\command",
        ),
    ] {
        if let Some(command) = registry_default_value(command_key) {
            let command = command.to_ascii_lowercase();
            if command.contains("stremio-native.exe")
                || command.contains("rusty-stremio.exe")
                || command.contains("rustystremio.exe")
            {
                let _ = hidden_command("reg")
                    .args(["delete", scheme, "/f"])
                    .status();
            }
        }
    }
}

fn registry_default_value(key: &str) -> Option<String> {
    let output = hidden_command("reg")
        .args(["query", key, "/ve"])
        .output()
        .ok()?;
    if !output.status.success() {
        return None;
    }
    let stdout = String::from_utf8_lossy(&output.stdout);
    stdout.lines().find_map(|line| {
        line.split_once("REG_SZ")
            .map(|(_, value)| value.trim().to_owned())
    })
}

fn reg_add(key: &str, value_name: Option<&str>, data: &str) {
    let mut command = hidden_command("reg");
    command.args(["add", key]);
    if let Some(name) = value_name {
        command.args(["/v", name]);
    } else {
        command.args(["/ve"]);
    }
    command.args(["/t", "REG_SZ", "/d", data, "/f"]);
    if let Ok(output) = command.output()
        && !output.status.success()
    {
        // Best effort: shortcuts and files still work if registry access is
        // restricted, but surface a clear message in the installer log.
        eprintln!(
            "reg add failed for {key}: {}",
            String::from_utf8_lossy(&output.stderr)
        );
    }
}

fn same_path(left: &Path, right: &Path) -> bool {
    if left == right {
        return true;
    }
    left.as_os_str()
        .to_string_lossy()
        .eq_ignore_ascii_case(&right.as_os_str().to_string_lossy())
}

fn schedule_install_dir_cleanup(install_dir: &Path) {
    let dir = ps_quote(&install_dir.to_string_lossy());
    let script = format!(
        r#"
$pidToWait = {pid}
Wait-Process -Id $pidToWait -Timeout 600 -ErrorAction SilentlyContinue
Remove-Item -LiteralPath '{dir}' -Recurse -Force -ErrorAction SilentlyContinue
"#,
        pid = std::process::id()
    );
    let _ = hidden_command("powershell")
        .args([
            "-NoProfile",
            "-NonInteractive",
            "-WindowStyle",
            "Hidden",
            "-ExecutionPolicy",
            "Bypass",
            "-Command",
            &script,
        ])
        .current_dir(std::env::temp_dir())
        .spawn();
}

pub fn remove_install_directory(install_dir: &Path, current_exe: &Path) -> Result<(), String> {
    if !install_dir.exists() {
        return Ok(());
    }
    let current = current_exe
        .canonicalize()
        .unwrap_or_else(|_| current_exe.to_path_buf());
    let install = install_dir
        .canonicalize()
        .unwrap_or_else(|_| install_dir.to_path_buf());
    let current_inside = current
        .parent()
        .is_some_and(|parent| same_path(parent, &install))
        || current.starts_with(&install);
    if !current_inside {
        std::fs::remove_dir_all(&install).map_err(|error| error.to_string())?;
        return Ok(());
    }

    // The running uninstaller cannot delete itself. Remove everything else now
    // and let a detached helper remove the executable and directory once this
    // process has actually exited.
    if let Ok(entries) = std::fs::read_dir(&install) {
        for entry in entries.flatten() {
            let path = entry.path();
            if same_path(&path, &current) {
                continue;
            }
            if path.is_dir() {
                let _ = std::fs::remove_dir_all(&path);
            } else {
                let _ = std::fs::remove_file(&path);
            }
        }
    }
    schedule_install_dir_cleanup(&install);
    Ok(())
}

pub fn remove_app_data() -> Result<(), String> {
    for data in [default_data_dir(), legacy_data_dir()] {
        if data.exists() {
            std::fs::remove_dir_all(&data).map_err(|error| error.to_string())?;
        }
    }
    Ok(())
}

pub fn launch_app(install_dir: &Path) -> Result<(), String> {
    let exe = install_dir.join(APP_EXE_NAME);
    Command::new(&exe)
        .current_dir(install_dir)
        .spawn()
        .map(|_| ())
        .map_err(|error| error.to_string())
}

pub fn open_folder(install_dir: &Path) {
    let _ = hidden_command("explorer").arg(install_dir).spawn();
}
