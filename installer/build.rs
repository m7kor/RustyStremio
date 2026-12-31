use std::path::Path;

fn app_version() -> String {
    let manifest = Path::new("../app/Cargo.toml");
    println!("cargo:rerun-if-changed=../app/Cargo.toml");
    if let Ok(contents) = std::fs::read_to_string(manifest) {
        for line in contents.lines() {
            let line = line.trim();
            if let Some(value) = line.strip_prefix("version = ") {
                let value = value.trim().trim_matches('"');
                if !value.is_empty() {
                    return value.to_owned();
                }
            }
        }
    }
    "0.0.0".to_owned()
}

#[cfg(windows)]
fn embed_windows_resources(version: &str) -> Result<(), Box<dyn std::error::Error>> {
    println!("cargo:rerun-if-changed=../app/assets/app.ico");
    let mut resources = winres::WindowsResource::new();
    resources.set_icon("../app/assets/app.ico");
    resources.set("FileDescription", "RustyStremio Setup");
    resources.set("ProductName", "RustyStremio");
    resources.set("OriginalFilename", "RustyStremioSetup.exe");
    resources.set("FileVersion", version);
    resources.set("ProductVersion", version);
    resources.compile()?;
    Ok(())
}

#[cfg(not(windows))]
fn embed_windows_resources(_version: &str) -> Result<(), Box<dyn std::error::Error>> {
    Ok(())
}

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let version = app_version();
    println!("cargo:rerun-if-changed=ui/installer.slint");
    println!("cargo:rerun-if-changed=ui/assets/PlusJakartaSans.ttf");
    println!("cargo:rustc-env=RUSTYSTREMIO_INSTALLER_VERSION={version}");
    embed_windows_resources(&version)?;

    let compile_thread = std::thread::Builder::new()
        .stack_size(16 * 1024 * 1024)
        .spawn(move || {
            let config = slint_build::CompilerConfiguration::new();
            slint_build::compile_with_config("ui/installer.slint", config)
                .map_err(|error| error.to_string())
        })?;
    compile_thread
        .join()
        .map_err(|_| std::io::Error::other("Slint compiler thread panicked"))?
        .map_err(std::io::Error::other)?;
    Ok(())
}
