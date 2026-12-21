#[cfg(windows)]
fn main() -> std::process::ExitCode {
    if let Err(err) = run() {
        eprintln!("ruum-app build.rs: {err}");
        return std::process::ExitCode::FAILURE;
    }
    std::process::ExitCode::SUCCESS
}

#[cfg(windows)]
fn run() -> Result<(), String> {
    use std::{env, fs, path::PathBuf, process::Command};

    let manifest_dir = env::var_os("CARGO_MANIFEST_DIR")
        .ok_or_else(|| "CARGO_MANIFEST_DIR is not set".to_owned())?;
    let icon = PathBuf::from(manifest_dir)
        .join("../../assets/ruum.ico")
        .canonicalize()
        .map_err(|err| format!("Windows icon asset is missing: {err}"))?;
    let out_dir = env::var_os("OUT_DIR")
        .ok_or_else(|| "OUT_DIR is not set".to_owned())?;
    let out = PathBuf::from(out_dir);
    let rc = out.join("ruum.rc");
    let res = out.join("ruum.res");

    // rc.exe treats backslashes inside quoted paths as separators, not escapes.
    let icon_path = icon.to_string_lossy().replace('\\', "/");
    fs::write(&rc, format!("1 ICON \"{icon_path}\"\n")).map_err(|err| {
        format!("could not write Windows icon resource script: {err}")
    })?;

    // Cargo can run outside a Visual Studio prompt, where the SDK bin is not
    // on PATH even though the MSVC linker and Windows SDK are installed.
    let rc_exe = if let Some(explicit) = env::var_os("RUUM_RC") {
        PathBuf::from(explicit)
    } else {
        let sdk_bin = env::var_os("WindowsSdkDir")
            .map(PathBuf::from)
            .or_else(|| {
                env::var_os("ProgramFiles(x86)")
                    .map(|root| PathBuf::from(root).join("Windows Kits/10"))
            })
            .ok_or_else(|| {
                "Windows SDK is required to embed the icon".to_owned()
            })?
            .join("bin");
        let host = match env::consts::ARCH {
            "x86_64" => "x64",
            "aarch64" => "arm64",
            "x86" => "x86",
            other => {
                return Err(format!("unsupported Windows build host: {other}"));
            }
        };
        let mut versions: Vec<_> = fs::read_dir(&sdk_bin)
            .map_err(|err| {
                format!("Windows SDK bin directory is missing: {err}")
            })?
            .filter_map(Result::ok)
            .map(|entry| entry.path().join(host).join("rc.exe"))
            .filter(|path| path.is_file())
            .collect();
        versions.sort();
        versions.pop().ok_or_else(|| {
            "rc.exe is missing from the Windows SDK".to_owned()
        })?
    };
    let status = Command::new(rc_exe)
        .arg("/nologo")
        .arg(format!("/fo{}", res.display()))
        .arg(&rc)
        .status()
        .map_err(|err| {
            format!("could not start rc.exe to embed the Windows icon: {err}")
        })?;
    if !status.success() {
        return Err("rc.exe failed to compile the Windows icon".to_owned());
    }

    println!("cargo:rerun-if-changed={}", icon.display());
    println!("cargo:rustc-link-arg-bin=ruum-gui={}", res.display());
    Ok(())
}

#[cfg(not(windows))]
fn main() {}
