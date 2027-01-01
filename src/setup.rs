use crate::engine::{
    current_chrome_for_testing_platform, default_browser_cache_dir, locate_headless_shell_binary,
};
use anyhow::{bail, Context, Result};
use serde_json::Value;
use std::path::{Path, PathBuf};
use std::process::Command;

const CHROME_FOR_TESTING_URL: &str =
    "https://googlechromelabs.github.io/chrome-for-testing/last-known-good-versions-with-downloads.json";

/// Parse the Stable `chrome-headless-shell` download URL and version for `platform`
/// (e.g. `"linux64"`, `"linux-arm64"`, `"mac-arm64"`, `"mac-x64"`, `"win64"`) from
/// Google's Chrome for Testing JSON feed.
pub fn parse_chrome_for_testing_download(
    json_body: &str,
    platform: &str,
) -> Result<(String, String)> {
    let parsed: Value =
        serde_json::from_str(json_body).context("invalid JSON from Chrome for Testing feed")?;
    let stable = parsed
        .pointer("/channels/Stable")
        .context("missing channels.Stable in Chrome for Testing feed")?;
    let version = stable
        .get("version")
        .and_then(|v| v.as_str())
        .unwrap_or("unknown")
        .to_string();
    let downloads = stable
        .pointer("/downloads/chrome-headless-shell")
        .and_then(|v| v.as_array())
        .context("missing channels.Stable.downloads.chrome-headless-shell")?;
    for entry in downloads {
        if entry.get("platform").and_then(|v| v.as_str()) == Some(platform) {
            if let Some(url) = entry.get("url").and_then(|v| v.as_str()) {
                return Ok((version, url.to_string()));
            }
        }
    }
    bail!("no chrome-headless-shell download found for platform '{platform}'")
}

/// Expected binary path inside `install_dir` for a given Chrome-for-Testing `platform`.
pub fn expected_shell_binary_path(install_dir: &Path, platform: &str) -> PathBuf {
    let exe_name = if platform.starts_with("win") {
        "chrome-headless-shell.exe"
    } else {
        "chrome-headless-shell"
    };
    install_dir
        .join(format!("chrome-headless-shell-{platform}"))
        .join(exe_name)
}

/// Download and install `chrome-headless-shell` into `target_dir` (defaults to
/// [`default_browser_cache_dir`]) using platform-native tools (`curl`+`unzip` on Unix,
/// PowerShell `Invoke-WebRequest`+`Expand-Archive` on Windows) with zero extra Rust dependencies.
pub fn install_headless_shell(target_dir: Option<&Path>, force: bool) -> Result<PathBuf> {
    if !force && target_dir.is_none() {
        if let Ok(existing) = locate_headless_shell_binary() {
            return Ok(existing);
        }
    }

    let platform = current_chrome_for_testing_platform()?;
    let install_dir = match target_dir {
        Some(d) => d.to_path_buf(),
        None => default_browser_cache_dir(),
    };
    std::fs::create_dir_all(&install_dir).with_context(|| {
        format!(
            "failed to create install directory {}",
            install_dir.display()
        )
    })?;

    let expected_bin = expected_shell_binary_path(&install_dir, platform);
    if !force && expected_bin.exists() {
        return Ok(expected_bin);
    }

    let (version, download_url) = match std::env::var("ANTHOBROWSE_CHROME_VERSION")
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty() && !s.eq_ignore_ascii_case("latest"))
    {
        Some(pinned) => {
            let url = format!(
                "https://storage.googleapis.com/chrome-for-testing-public/{pinned}/{platform}/chrome-headless-shell-{platform}.zip"
            );
            (pinned, url)
        }
        None => {
            eprintln!("Resolving latest Stable chrome-headless-shell for {platform}...");
            let feed_json = fetch_text(CHROME_FOR_TESTING_URL)?;
            parse_chrome_for_testing_download(&feed_json, platform)?
        }
    };
    eprintln!("Downloading chrome-headless-shell {version} ({platform})...");

    let tmp_zip = install_dir.join(format!("chrome-headless-shell-{platform}.zip"));
    download_file(&download_url, &tmp_zip)?;

    let extract_dir = install_dir.join(format!("chrome-headless-shell-{platform}"));
    if extract_dir.exists() {
        let _ = std::fs::remove_dir_all(&extract_dir);
    }

    eprintln!("Extracting to {}...", install_dir.display());
    extract_zip(&tmp_zip, &install_dir)?;
    let _ = std::fs::remove_file(&tmp_zip);

    if !expected_bin.exists() {
        bail!(
            "archive extracted but expected binary was not found at {}",
            expected_bin.display()
        );
    }

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        let mut perms = std::fs::metadata(&expected_bin)?.permissions();
        perms.set_mode(0o755);
        std::fs::set_permissions(&expected_bin, perms)?;
    }

    #[cfg(target_os = "macos")]
    {
        // Clear any Gatekeeper quarantine attribute if present.
        let _ = Command::new("xattr")
            .args(["-dr", "com.apple.quarantine"])
            .arg(&extract_dir)
            .output();
    }

    Ok(expected_bin)
}

/// Probe `chrome-headless-shell --version` for a given binary path.
pub fn probe_shell_version(bin: &Path) -> Result<String> {
    let out = Command::new(bin)
        .arg("--version")
        .output()
        .with_context(|| format!("failed running `{} --version`", bin.display()))?;
    if !out.status.success() {
        bail!(
            "`{} --version` exited with status {}: {}",
            bin.display(),
            out.status,
            String::from_utf8_lossy(&out.stderr).trim()
        );
    }
    Ok(String::from_utf8_lossy(&out.stdout).trim().to_string())
}

#[cfg(not(target_os = "windows"))]
fn fetch_text(url: &str) -> Result<String> {
    let out = Command::new("curl")
        .args(["-fsSL", url])
        .output()
        .context("failed to spawn `curl` (please install curl)")?;
    if !out.status.success() {
        bail!(
            "curl failed ({}): {}",
            out.status,
            String::from_utf8_lossy(&out.stderr).trim()
        );
    }
    String::from_utf8(out.stdout).context("non-UTF-8 response from Chrome for Testing feed")
}

#[cfg(target_os = "windows")]
fn fetch_text(url: &str) -> Result<String> {
    let script = format!("(Invoke-WebRequest -UseBasicParsing -Uri '{url}').Content");
    let out = Command::new("powershell")
        .args([
            "-NoProfile",
            "-ExecutionPolicy",
            "Bypass",
            "-Command",
            &script,
        ])
        .output()
        .context("failed to spawn PowerShell")?;
    if !out.status.success() {
        bail!(
            "PowerShell Invoke-WebRequest failed ({}): {}",
            out.status,
            String::from_utf8_lossy(&out.stderr).trim()
        );
    }
    String::from_utf8(out.stdout).context("non-UTF-8 response from Chrome for Testing feed")
}

#[cfg(not(target_os = "windows"))]
fn download_file(url: &str, dest: &Path) -> Result<()> {
    let status = Command::new("curl")
        .args(["-fL", "--progress-bar", url, "-o"])
        .arg(dest)
        .status()
        .context("failed to spawn `curl`")?;
    if !status.success() {
        bail!("curl download failed with status {status}");
    }
    Ok(())
}

#[cfg(target_os = "windows")]
fn download_file(url: &str, dest: &Path) -> Result<()> {
    let dest_str = dest.display().to_string().replace('\'', "''");
    let script = format!(
        "$ProgressPreference = 'SilentlyContinue'; Invoke-WebRequest -UseBasicParsing -Uri '{url}' -OutFile '{dest_str}'"
    );
    let status = Command::new("powershell")
        .args([
            "-NoProfile",
            "-ExecutionPolicy",
            "Bypass",
            "-Command",
            &script,
        ])
        .status()
        .context("failed to spawn PowerShell")?;
    if !status.success() {
        bail!("PowerShell download failed with status {status}");
    }
    Ok(())
}

#[cfg(not(target_os = "windows"))]
fn extract_zip(zip_path: &Path, dest_dir: &Path) -> Result<()> {
    let status = Command::new("unzip")
        .args(["-qo"])
        .arg(zip_path)
        .arg("-d")
        .arg(dest_dir)
        .status()
        .context("failed to spawn `unzip` (please install unzip)")?;
    if !status.success() {
        bail!("unzip failed with status {status}");
    }
    Ok(())
}

#[cfg(target_os = "windows")]
fn extract_zip(zip_path: &Path, dest_dir: &Path) -> Result<()> {
    let zip_str = zip_path.display().to_string().replace('\'', "''");
    let dst_str = dest_dir.display().to_string().replace('\'', "''");
    let script = format!("Expand-Archive -Path '{zip_str}' -DestinationPath '{dst_str}' -Force");
    let status = Command::new("powershell")
        .args([
            "-NoProfile",
            "-ExecutionPolicy",
            "Bypass",
            "-Command",
            &script,
        ])
        .status()
        .context("failed to spawn PowerShell")?;
    if !status.success() {
        bail!("PowerShell Expand-Archive failed with status {status}");
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_chrome_for_testing_feed_for_all_platforms() {
        let sample = r#"{
            "channels": {
                "Stable": {
                    "version": "135.0.7049.84",
                    "downloads": {
                        "chrome-headless-shell": [
                            {"platform": "linux64", "url": "https://example.com/linux64.zip"},
                            {"platform": "linux-arm64", "url": "https://example.com/linux-arm64.zip"},
                            {"platform": "mac-arm64", "url": "https://example.com/mac-arm64.zip"},
                            {"platform": "win64", "url": "https://example.com/win64.zip"}
                        ]
                    }
                }
            }
        }"#;
        let (ver, url) = parse_chrome_for_testing_download(sample, "mac-arm64").unwrap();
        assert_eq!(ver, "135.0.7049.84");
        assert_eq!(url, "https://example.com/mac-arm64.zip");
        assert!(parse_chrome_for_testing_download(sample, "solaris").is_err());

        let base = Path::new("/tmp/antho");
        assert_eq!(
            expected_shell_binary_path(base, "linux64"),
            PathBuf::from("/tmp/antho/chrome-headless-shell-linux64/chrome-headless-shell")
        );
        assert_eq!(
            expected_shell_binary_path(base, "win64"),
            PathBuf::from("/tmp/antho/chrome-headless-shell-win64/chrome-headless-shell.exe")
        );
    }
}
