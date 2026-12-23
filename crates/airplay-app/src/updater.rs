//! Background startup update checker for Windows releases hosted on GitHub.

use std::fmt;
use std::fs::File;
use std::io::{self, Read};
use std::path::Path;

use airplay_ui::UiHandle;
use sha2::{Digest, Sha256};
use tracing::debug;
#[cfg(target_os = "windows")]
use tracing::{error, info, warn};

/// GitHub Releases URL that redirects to the latest published release tag.
pub const LATEST_RELEASE_URL: &str = "https://github.com/napaDD/rust-air-play/releases/latest";
/// Expected Windows installer asset filename on GitHub Releases.
pub const INSTALLER_ASSET_NAME: &str = "RustPlay-Setup.exe";
/// Expected SHA-256 manifest asset filename on GitHub Releases.
pub const CHECKSUMS_ASSET_NAME: &str = "SHA256SUMS.txt";
/// Compiled application version.
pub const CURRENT_VERSION: &str = env!("CARGO_PKG_VERSION");

const RELEASE_DOWNLOAD_BASE: &str = "https://github.com/napaDD/rust-air-play/releases/download";
const SHA256_BUF_SIZE: usize = 64 * 1024;

#[cfg(target_os = "windows")]
const CREATE_NO_WINDOW: u32 = 0x0800_0000;

/// Strict `major.minor.patch` semantic version used for stable auto-updates.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub struct SemVer {
    pub major: u64,
    pub minor: u64,
    pub patch: u64,
}

impl fmt::Display for SemVer {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}.{}.{}", self.major, self.minor, self.patch)
    }
}

/// Parses a stable `major.minor.patch` version string (with optional leading `v` and `+build` suffix).
///
/// Pre-release suffixes (containing `-`) are rejected so stable installations never auto-update to pre-releases.
#[must_use]
pub fn parse_semver(raw: &str) -> Option<SemVer> {
    let trimmed = raw.trim();
    let without_v = trimmed
        .strip_prefix('v')
        .or_else(|| trimmed.strip_prefix('V'))
        .unwrap_or(trimmed);
    let without_build = without_v
        .split_once('+')
        .map_or(without_v, |(core, _)| core);
    if without_build.contains('-') {
        return None;
    }
    let mut parts = without_build.split('.');
    let major = parts.next()?.parse::<u64>().ok()?;
    let minor = parts.next()?.parse::<u64>().ok()?;
    let patch = parts.next()?.parse::<u64>().ok()?;
    if parts.next().is_some() {
        return None;
    }
    Some(SemVer {
        major,
        minor,
        patch,
    })
}

/// Returns `true` when `candidate` is a valid stable version strictly newer than `current`.
#[must_use]
pub fn is_newer_version(current: &str, candidate: &str) -> bool {
    match (parse_semver(current), parse_semver(candidate)) {
        (Some(cur), Some(cand)) => cand > cur,
        _ => false,
    }
}

/// Extracts the release tag from a resolved GitHub `/releases/tag/<tag>` URL.
#[must_use]
pub fn extract_tag_from_release_url(effective_url: &str) -> Option<&str> {
    let trimmed = effective_url.trim();
    let without_query = trimmed.split(['?', '#']).next().unwrap_or(trimmed);
    let clean = without_query.trim_end_matches('/');
    let (_, tag) = clean.rsplit_once("/releases/tag/")?;
    if tag.is_empty() || tag.contains('/') {
        return None;
    }
    Some(tag)
}

/// Validates that a GitHub release tag contains only safe URL path characters and no `..` segment.
#[must_use]
pub fn is_safe_tag(tag: &str) -> bool {
    !tag.is_empty()
        && !tag.contains("..")
        && tag
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'-' | b'_'))
}

/// Builds `(installer_url, checksums_url)` for a validated release tag.
#[must_use]
pub fn release_asset_urls(tag: &str) -> Option<(String, String)> {
    if !is_safe_tag(tag) {
        return None;
    }
    let installer = format!("{RELEASE_DOWNLOAD_BASE}/{tag}/{INSTALLER_ASSET_NAME}");
    let checksums = format!("{RELEASE_DOWNLOAD_BASE}/{tag}/{CHECKSUMS_ASSET_NAME}");
    Some((installer, checksums))
}

/// Parses the lowercase 64-character SHA-256 hex digest for `asset_name` from a `SHA256SUMS.txt` file.
#[must_use]
pub fn parse_sha256_for_asset(checksums_text: &str, asset_name: &str) -> Option<String> {
    for raw_line in checksums_text.lines() {
        let line = raw_line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let mut parts = line.splitn(2, |c: char| c.is_ascii_whitespace());
        let hash = parts.next()?.trim();
        let rest = parts.next()?.trim();
        let file_name = rest
            .strip_prefix('*')
            .unwrap_or(rest)
            .strip_prefix("./")
            .unwrap_or(rest.strip_prefix('*').unwrap_or(rest));
        if file_name == asset_name
            && hash.len() == 64
            && hash.bytes().all(|b| b.is_ascii_hexdigit())
        {
            return Some(hash.to_ascii_lowercase());
        }
    }
    None
}

/// Streams a file through SHA-256 and returns its lowercase hex digest.
pub fn compute_file_sha256(path: &Path) -> io::Result<String> {
    let mut file = File::open(path)?;
    let mut hasher = Sha256::new();
    let mut buf = vec![0u8; SHA256_BUF_SIZE];
    loop {
        let n = file.read(&mut buf)?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
    }
    Ok(hex::encode(hasher.finalize()))
}

fn env_disables_update_check() -> bool {
    std::env::var("RUSTPLAY_NO_UPDATE").is_ok_and(|v| v == "1" || v.eq_ignore_ascii_case("true"))
}

/// Spawns a non-blocking background check for newer RustPlay releases on startup.
///
/// In debug builds, the check is skipped unless `force_check` is `true` so local development
/// is never interrupted. Checks are also skipped when `disabled` is `true` or
/// `RUSTPLAY_NO_UPDATE` is set to `1`/`true`.
pub fn spawn_startup_update_check(ui: UiHandle, disabled: bool, force_check: bool) {
    if disabled || env_disables_update_check() {
        debug!("startup update check disabled");
        return;
    }

    if cfg!(debug_assertions) && !force_check {
        debug!("skipping startup update check in debug build (pass --check-updates to force)");
        return;
    }

    #[cfg(not(target_os = "windows"))]
    {
        let _ = ui;
        debug!("automatic installer update check is only supported on Windows");
    }

    #[cfg(target_os = "windows")]
    {
        if let Err(err) = std::thread::Builder::new()
            .name(String::from("rustplay-updater"))
            .spawn(move || windows_impl::check_and_prompt_update(ui))
        {
            warn!(error = %err, "failed to spawn background update checker thread");
        }
    }
}

#[cfg(target_os = "windows")]
mod windows_impl {
    use std::fs;
    use std::os::windows::process::CommandExt;
    use std::path::PathBuf;
    use std::process::{Command, Stdio};

    use super::*;

    fn curl_executable() -> PathBuf {
        if let Some(root) = std::env::var_os("SystemRoot") {
            let candidate = PathBuf::from(root).join("System32").join("curl.exe");
            if candidate.is_file() {
                return candidate;
            }
        }
        PathBuf::from("curl.exe")
    }

    fn user_agent() -> String {
        format!("RustPlay/{CURRENT_VERSION}")
    }

    fn fetch_latest_tag() -> Option<String> {
        let output = Command::new(curl_executable())
            .creation_flags(CREATE_NO_WINDOW)
            .stdin(Stdio::null())
            .stderr(Stdio::null())
            .args([
                "-fsSLI",
                "-o",
                "NUL",
                "-w",
                "%{url_effective}",
                "--max-time",
                "8",
                "--connect-timeout",
                "5",
                "-A",
            ])
            .arg(user_agent())
            .arg(LATEST_RELEASE_URL)
            .output()
            .ok()?;

        if !output.status.success() {
            debug!(status = %output.status, "update check request did not succeed");
            return None;
        }

        let effective_url = String::from_utf8_lossy(&output.stdout);
        extract_tag_from_release_url(&effective_url).map(str::to_owned)
    }

    fn prompt_install_update(new_version: &SemVer) -> bool {
        let script = r#"
Add-Type -AssemblyName PresentationFramework
$msg = "A new version of RustPlay (v$env:RUSTPLAY_NEW_VER) is available (current: v$env:RUSTPLAY_CUR_VER).`n`nDownload and install the update now?"
$res = [System.Windows.MessageBox]::Show($msg, "RustPlay Update", [System.Windows.MessageBoxButton]::YesNo, [System.Windows.MessageBoxImage]::Information)
Write-Output $res
"#;
        let output = Command::new("powershell.exe")
            .creation_flags(CREATE_NO_WINDOW)
            .stdin(Stdio::null())
            .stderr(Stdio::null())
            .env("RUSTPLAY_CUR_VER", CURRENT_VERSION)
            .env("RUSTPLAY_NEW_VER", new_version.to_string())
            .args([
                "-NoProfile",
                "-NonInteractive",
                "-ExecutionPolicy",
                "Bypass",
                "-Command",
                script,
            ])
            .output();

        match output {
            Ok(out) if out.status.success() => String::from_utf8_lossy(&out.stdout).trim() == "Yes",
            Ok(out) => {
                warn!(status = %out.status, "update confirmation dialog failed");
                false
            }
            Err(err) => {
                warn!(error = %err, "failed to display update confirmation dialog");
                false
            }
        }
    }

    fn show_error_dialog(message: &str) {
        let script = r#"
Add-Type -AssemblyName PresentationFramework
[void][System.Windows.MessageBox]::Show($env:RUSTPLAY_ERR_MSG, "RustPlay Update Failed", [System.Windows.MessageBoxButton]::OK, [System.Windows.MessageBoxImage]::Error)
"#;
        let _ = Command::new("powershell.exe")
            .creation_flags(CREATE_NO_WINDOW)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .env("RUSTPLAY_ERR_MSG", message)
            .args([
                "-NoProfile",
                "-NonInteractive",
                "-ExecutionPolicy",
                "Bypass",
                "-Command",
                script,
            ])
            .status();
    }

    fn fetch_checksums(checksums_url: &str) -> Result<String, String> {
        let output = Command::new(curl_executable())
            .creation_flags(CREATE_NO_WINDOW)
            .stdin(Stdio::null())
            .args(["-fsSL", "--max-time", "15", "--connect-timeout", "5", "-A"])
            .arg(user_agent())
            .arg(checksums_url)
            .output()
            .map_err(|err| format!("failed to run curl.exe for checksums: {err}"))?;

        if !output.status.success() {
            return Err(format!(
                "failed to download {CHECKSUMS_ASSET_NAME} (exit {})",
                output.status
            ));
        }

        String::from_utf8(output.stdout)
            .map_err(|err| format!("invalid UTF-8 in {CHECKSUMS_ASSET_NAME}: {err}"))
    }

    fn download_installer(installer_url: &str, dest: &Path) -> Result<(), String> {
        let status = Command::new(curl_executable())
            .creation_flags(CREATE_NO_WINDOW)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .args([
                "-fsSL",
                "--max-time",
                "300",
                "--connect-timeout",
                "10",
                "-A",
            ])
            .arg(user_agent())
            .arg("-o")
            .arg(dest)
            .arg(installer_url)
            .status()
            .map_err(|err| format!("failed to run curl.exe for installer: {err}"))?;

        if !status.success() {
            return Err(format!(
                "failed to download {INSTALLER_ASSET_NAME} (exit {status})"
            ));
        }
        Ok(())
    }

    enum LaunchOutcome {
        Launched,
        Cancelled,
    }

    fn wait_for_file_unlocked(path: &Path) {
        for attempt in 0..10 {
            match fs::OpenOptions::new().read(true).write(true).open(path) {
                Ok(_) => return,
                Err(err) if matches!(err.raw_os_error(), Some(32 | 33)) && attempt < 9 => {
                    std::thread::sleep(std::time::Duration::from_millis(350));
                }
                Err(_) => return,
            }
        }
    }

    fn launch_installer_elevated(installer_path: &Path) -> Result<LaunchOutcome, String> {
        wait_for_file_unlocked(installer_path);

        let script = r#"
$ErrorActionPreference = 'Stop'
$argsList = @('/SILENT', '/CLOSEAPPLICATIONS', '/RESTARTAPPLICATIONS', '/LAUNCH')
for ($i = 0; $i -lt 8; $i++) {
    try {
        Start-Process -FilePath $env:RUSTPLAY_INSTALLER -ArgumentList $argsList -Verb RunAs
        exit 0
    }
    catch {
        $ex = $_.Exception
        if ($ex -isnot [System.ComponentModel.Win32Exception] -and $ex.InnerException -is [System.ComponentModel.Win32Exception]) {
            $ex = $ex.InnerException
        }
        $code = if ($ex -is [System.ComponentModel.Win32Exception]) { $ex.NativeErrorCode } else { -1 }
        if ($code -eq 1223) {
            Write-Output 'CANCELLED'
            exit 0
        }
        if (($code -eq 32 -or $code -eq 33) -and $i -lt 7) {
            Start-Sleep -Milliseconds 600
            continue
        }
        [Console]::Error.WriteLine($_.Exception.Message)
        exit 1
    }
}
exit 1
"#;

        let output = Command::new("powershell.exe")
            .creation_flags(CREATE_NO_WINDOW)
            .stdin(Stdio::null())
            .env("RUSTPLAY_INSTALLER", installer_path)
            .args([
                "-NoProfile",
                "-NonInteractive",
                "-ExecutionPolicy",
                "Bypass",
                "-Command",
                script,
            ])
            .output()
            .map_err(|err| format!("failed to invoke powershell.exe: {err}"))?;

        if output.status.success() {
            if String::from_utf8_lossy(&output.stdout).trim() == "CANCELLED" {
                Ok(LaunchOutcome::Cancelled)
            } else {
                Ok(LaunchOutcome::Launched)
            }
        } else {
            let stderr = String::from_utf8_lossy(&output.stderr).trim().to_owned();
            if stderr.is_empty() {
                Err(format!(
                    "elevated installer launch failed (exit {})",
                    output.status
                ))
            } else {
                Err(stderr)
            }
        }
    }

    pub(super) fn check_and_prompt_update(ui: UiHandle) {
        let Some(tag) = fetch_latest_tag() else {
            return;
        };
        let Some(candidate_ver) = parse_semver(&tag) else {
            debug!(tag = %tag, "ignoring non-stable or unparseable release tag");
            return;
        };
        if !is_newer_version(CURRENT_VERSION, &tag) {
            debug!(current = CURRENT_VERSION, latest = %candidate_ver, "RustPlay is up to date");
            return;
        }
        let Some((installer_url, checksums_url)) = release_asset_urls(&tag) else {
            warn!(tag = %tag, "rejected unsafe release tag");
            return;
        };

        info!(current = CURRENT_VERSION, latest = %candidate_ver, "newer RustPlay release available");
        if !prompt_install_update(&candidate_ver) {
            info!("user declined update prompt");
            return;
        }

        let checksums_text = match fetch_checksums(&checksums_url) {
            Ok(text) => text,
            Err(err) => {
                warn!(error = %err, "aborting update because checksum manifest download failed");
                show_error_dialog(&format!(
                    "Could not verify the update signature ({CHECKSUMS_ASSET_NAME}).\n\n{err}"
                ));
                return;
            }
        };

        let Some(expected_sha256) = parse_sha256_for_asset(&checksums_text, INSTALLER_ASSET_NAME)
        else {
            warn!(
                asset = INSTALLER_ASSET_NAME,
                "checksum entry missing from SHA256SUMS.txt"
            );
            show_error_dialog(&format!(
                "The checksum for {INSTALLER_ASSET_NAME} was missing or invalid in {CHECKSUMS_ASSET_NAME}."
            ));
            return;
        };

        let update_dir = std::env::temp_dir().join("RustPlay-Update");
        if let Err(err) = fs::create_dir_all(&update_dir) {
            error!(error = %err, "failed to create temp update directory");
            show_error_dialog(&format!("Could not create temporary folder:\n{err}"));
            return;
        }

        let installer_path = update_dir.join(format!("RustPlay-Setup-{tag}.exe"));
        if let Err(err) = download_installer(&installer_url, &installer_path) {
            let _ = fs::remove_file(&installer_path);
            warn!(error = %err, "installer download failed");
            show_error_dialog(&format!(
                "Could not download RustPlay v{candidate_ver}.\n\n{err}"
            ));
            return;
        }

        let actual_sha256 = match compute_file_sha256(&installer_path) {
            Ok(hash) => hash,
            Err(err) => {
                let _ = fs::remove_file(&installer_path);
                error!(error = %err, "failed to compute SHA-256 of downloaded installer");
                show_error_dialog(&format!("Could not verify downloaded installer:\n{err}"));
                return;
            }
        };

        if actual_sha256 != expected_sha256 {
            let _ = fs::remove_file(&installer_path);
            error!(
                expected = %expected_sha256,
                actual = %actual_sha256,
                "downloaded installer SHA-256 mismatch; aborting update"
            );
            show_error_dialog(
                "The downloaded installer failed SHA-256 integrity verification and was deleted.",
            );
            return;
        }

        info!(
            path = %installer_path.display(),
            sha256 = %actual_sha256,
            "verified update installer; launching silent upgrade"
        );

        match launch_installer_elevated(&installer_path) {
            Ok(LaunchOutcome::Launched) => {
                ui.request_shutdown();
            }
            Ok(LaunchOutcome::Cancelled) => {
                info!("user cancelled UAC elevation for update installer");
            }
            Err(err) => {
                error!(error = %err, "failed to launch update installer");
                show_error_dialog(&format!("Could not start the installer:\n{err}"));
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use std::io::Write;

    use super::*;

    #[test]
    fn parse_semver_handles_valid_and_rejects_prerelease_or_invalid() {
        assert_eq!(
            parse_semver("0.1.0"),
            Some(SemVer {
                major: 0,
                minor: 1,
                patch: 0
            })
        );
        assert_eq!(
            parse_semver("  v1.2.3+build.45  "),
            Some(SemVer {
                major: 1,
                minor: 2,
                patch: 3
            })
        );
        assert_eq!(
            parse_semver("V2.10.4"),
            Some(SemVer {
                major: 2,
                minor: 10,
                patch: 4
            })
        );
        assert_eq!(parse_semver("1.2.3-beta.1"), None);
        assert_eq!(parse_semver("1.2.3-rc1"), None);
        assert_eq!(parse_semver("1.2"), None);
        assert_eq!(parse_semver("1.2.3.4"), None);
        assert_eq!(parse_semver("abc"), None);
    }

    #[test]
    fn is_newer_version_compares_numeric_components() {
        assert!(is_newer_version("0.1.0", "v0.1.1"));
        assert!(is_newer_version("0.1.9", "v0.1.10"));
        assert!(is_newer_version("0.9.9", "v1.0.0"));
        assert!(!is_newer_version("0.1.0", "v0.1.0"));
        assert!(!is_newer_version("0.2.0", "v0.1.9"));
        assert!(!is_newer_version("0.1.0", "v0.2.0-alpha.1"));
    }

    #[test]
    fn extract_tag_from_release_url_parses_tag_redirect() {
        assert_eq!(
            extract_tag_from_release_url(
                "https://github.com/napaDD/rust-air-play/releases/tag/v0.2.0"
            ),
            Some("v0.2.0")
        );
        assert_eq!(
            extract_tag_from_release_url(
                "https://github.com/napaDD/rust-air-play/releases/tag/v1.0.0/?ref=latest#top"
            ),
            Some("v1.0.0")
        );
        assert_eq!(
            extract_tag_from_release_url("https://github.com/napaDD/rust-air-play/releases"),
            None
        );
        assert_eq!(
            extract_tag_from_release_url(
                "https://github.com/napaDD/rust-air-play/releases/tag/v0.2.0/extra"
            ),
            None
        );
    }

    #[test]
    fn release_asset_urls_validates_safe_tag() {
        let (installer, checksums) = release_asset_urls("v0.2.0").expect("valid tag");
        assert_eq!(
            installer,
            "https://github.com/napaDD/rust-air-play/releases/download/v0.2.0/RustPlay-Setup.exe"
        );
        assert_eq!(
            checksums,
            "https://github.com/napaDD/rust-air-play/releases/download/v0.2.0/SHA256SUMS.txt"
        );
        assert!(release_asset_urls("../v0.2.0").is_none());
        assert!(release_asset_urls("v0.2.0/evil").is_none());
        assert!(release_asset_urls("").is_none());
        assert!(release_asset_urls("v0.2.0?x=1").is_none());
    }

    #[test]
    fn parse_sha256_for_asset_supports_standard_binary_and_dot_slash() {
        let upper_hex = "AABBCCDDEEFF00112233445566778899AABBCCDDEEFF00112233445566778899";
        let lower_hex = upper_hex.to_ascii_lowercase();

        let text_std = format!("# comment\n{upper_hex}  RustPlay-Setup.exe\n");
        assert_eq!(
            parse_sha256_for_asset(&text_std, INSTALLER_ASSET_NAME),
            Some(lower_hex.clone())
        );

        let text_bin = format!("{lower_hex} *./RustPlay-Setup.exe\n");
        assert_eq!(
            parse_sha256_for_asset(&text_bin, INSTALLER_ASSET_NAME),
            Some(lower_hex)
        );

        let text_short = "abcd  RustPlay-Setup.exe\n";
        assert_eq!(
            parse_sha256_for_asset(text_short, INSTALLER_ASSET_NAME),
            None
        );

        let text_other = format!("{upper_hex}  other.exe\n");
        assert_eq!(
            parse_sha256_for_asset(&text_other, INSTALLER_ASSET_NAME),
            None
        );
    }

    #[test]
    fn compute_file_sha256_matches_known_digest() {
        let path =
            std::env::temp_dir().join(format!("rustplay-updater-test-{}.bin", std::process::id()));
        {
            let mut file = File::create(&path).expect("create temp file");
            file.write_all(b"abc").expect("write temp file");
        }
        let digest = compute_file_sha256(&path).expect("compute sha256");
        let _ = std::fs::remove_file(&path);
        assert_eq!(
            digest,
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
    }
}
