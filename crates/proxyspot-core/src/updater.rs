use crate::{AppConfig, ProxyProtocol};
use anyhow::{anyhow, Context, Result};
use serde::Deserialize;
#[cfg(windows)]
use std::io::Read;
#[cfg(windows)]
use std::process::Command;

pub const GITHUB_REPO: &str = "P4TR1CKDEV/proxyspot";

#[derive(Debug, Clone)]
pub struct UpdateInfo {
    pub current_version: String,
    pub latest_version: String,
    pub update_available: bool,
    pub release_notes: String,
    pub release_url: String,
    pub download_url: Option<String>,
}

#[derive(Deserialize)]
struct GhRelease {
    tag_name: String,
    html_url: String,
    #[serde(default)]
    body: String,
    #[serde(default)]
    assets: Vec<GhAsset>,
}

#[derive(Deserialize)]
struct GhAsset {
    name: String,
    browser_download_url: String,
}

fn current_arch_label() -> &'static str {
    #[cfg(target_arch = "x86_64")]
    {
        "amd64"
    }
    #[cfg(target_arch = "x86")]
    {
        "x86"
    }
    #[cfg(target_arch = "aarch64")]
    {
        "arm64"
    }
    #[cfg(not(any(target_arch = "x86_64", target_arch = "x86", target_arch = "aarch64")))]
    {
        "amd64"
    }
}

/// Compares semantic versions like `0.2.0` vs `v0.1.0`.
pub fn is_newer_version(current: &str, latest: &str) -> bool {
    let parse = |s: &str| -> (u32, u32, u32) {
        let clean = s.trim().trim_start_matches('v').trim_start_matches('V');
        let mut parts = clean.split('.');
        let maj = parts.next().and_then(|p| p.parse().ok()).unwrap_or(0);
        let min = parts.next().and_then(|p| p.parse().ok()).unwrap_or(0);
        let pat = parts
            .next()
            .and_then(|p| p.split('-').next())
            .and_then(|p| p.parse().ok())
            .unwrap_or(0);
        (maj, min, pat)
    };
    parse(latest) > parse(current)
}

fn update_agent(cfg: &AppConfig) -> Result<ureq::Agent> {
    let mut builder = ureq::AgentBuilder::new()
        .timeout_connect(std::time::Duration::from_secs(10))
        .timeout_read(std::time::Duration::from_secs(60));
    // The stock loopback profiles are examples until a user selects one.
    let profile = if cfg.routing.auto_hook_system_proxy {
        crate::detect_windows_system_proxy().or_else(|| {
            cfg.active_profile()
                .filter(|p| !AppConfig::default().profiles.contains(p))
                .cloned()
        })
    } else {
        cfg.active_profile().cloned()
    };
    if let Some(p) = profile {
        let scheme = match p.protocol {
            ProxyProtocol::Http => "http",
            ProxyProtocol::Socks5 => "socks5",
        };
        anyhow::ensure!(
            !p.host.is_empty() && !p.host.contains(['@', '/', ':', ' ']) && p.port != 0,
            "Invalid update proxy host or port"
        );
        let auth = match p.username.as_deref() {
            Some(u) if !u.is_empty() => {
                anyhow::ensure!(!u.contains(':'), "Unsupported proxy username");
                format!("{}:{}@", u, p.password.as_deref().unwrap_or(""))
            }
            _ => String::new(),
        };
        let proxy = ureq::Proxy::new(format!("{scheme}://{auth}{}", p.addr()))
            .map_err(|_| anyhow!("Invalid update proxy settings"))?;
        builder = builder.proxy(proxy);
    }
    Ok(builder.build())
}

/// Checks GitHub Releases for a newer ProxySpot standalone binary for this architecture.
pub fn check_for_update(current_version: &str, cfg: &AppConfig) -> Result<UpdateInfo> {
    let url = format!(
        "https://api.github.com/repos/{}/releases/latest",
        GITHUB_REPO
    );
    let resp = update_agent(cfg)?
        .get(&url)
        .set("User-Agent", "ProxySpot-Updater")
        .set("Accept", "application/vnd.github+json")
        .call()
        .context("Failed to contact GitHub Releases API")?;

    let rel: GhRelease = resp
        .into_json()
        .context("Failed to parse GitHub release JSON")?;

    let arch = current_arch_label();
    let expected_exe = format!("proxyspot-windows-{}.exe", arch);

    let download_url = rel
        .assets
        .iter()
        .find(|a| a.name.eq_ignore_ascii_case(&expected_exe))
        .filter(|_| cfg!(windows))
        .map(|a| a.browser_download_url.clone());

    let latest_clean = rel.tag_name.trim_start_matches('v').to_string();
    let update_available = is_newer_version(current_version, &rel.tag_name);

    Ok(UpdateInfo {
        current_version: current_version.to_string(),
        latest_version: latest_clean,
        update_available,
        release_notes: rel.body,
        release_url: rel.html_url,
        download_url,
    })
}

/// Downloads the new standalone `.exe` and launches a tiny detached PowerShell swapper
/// that replaces the current executable once it exits and restarts ProxySpot.
#[cfg(target_os="linux")]
pub fn download_and_apply_update(_: &str, _: &AppConfig) -> Result<()> {
    anyhow::bail!("Install the Linux update from GitHub Releases")
}

#[cfg(windows)]
pub fn download_and_apply_update(download_url: &str, cfg: &AppConfig) -> Result<()> {
    let current_exe = std::env::current_exe().context("Cannot resolve current exe path")?;
    let temp_new = std::env::temp_dir().join("ProxySpot-update-new.exe");

    let resp = update_agent(cfg)?
        .get(download_url)
        .set("User-Agent", "ProxySpot-Updater")
        .call()
        .context("Failed to download update binary")?;

    let mut bytes = Vec::new();
    resp.into_reader()
        .take(128 * 1024 * 1024)
        .read_to_end(&mut bytes)
        .context("Failed reading update payload")?;

    if bytes.len() < 100_000 {
        return Err(anyhow!("Downloaded update file looks unexpectedly small"));
    }

    std::fs::write(&temp_new, &bytes).context("Failed writing downloaded update to temp")?;

    let ps = format!(
        "Start-Sleep -Milliseconds 1200; Copy-Item -Force '{}' '{}'; Start-Process '{}'",
        temp_new.display().to_string().replace('\'', "''"),
        current_exe.display().to_string().replace('\'', "''"),
        current_exe.display().to_string().replace('\'', "''")
    );

    #[cfg(target_os = "windows")]
    {
        use std::os::windows::process::CommandExt;
        Command::new("powershell")
            .args(["-NoProfile", "-WindowStyle", "Hidden", "-Command", &ps])
            .creation_flags(0x08000000)
            .spawn()
            .context("Failed to launch updater swap script")?;
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(windows)]
    #[test]
    fn update_check_and_download_use_the_selected_http_proxy() {
        use std::io::{BufRead, BufReader, Write};
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let mut cfg = AppConfig::default();
        cfg.routing.auto_hook_system_proxy = false;
        let profile =
            crate::parse_proxy_spec(&format!("http://{}", listener.local_addr().unwrap())).unwrap();
        cfg.active_profile_id = Some(profile.id.clone());
        cfg.profiles = vec![profile];
        let mock = std::thread::spawn(move || {
            for host in ["api.github.com", "github.com"] {
                let (mut conn, _) = listener.accept().unwrap();
                let mut line = String::new();
                BufReader::new(&conn).read_line(&mut line).unwrap();
                assert!(line.starts_with(&format!("CONNECT {host}:443 ")));
                conn.write_all(b"HTTP/1.1 403 Forbidden\r\nContent-Length: 0\r\n\r\n")
                    .unwrap();
            }
        });
        assert!(check_for_update("0.0.0", &cfg).is_err());
        assert!(download_and_apply_update("https://github.com/invalid", &cfg).is_err());
        mock.join().unwrap();
    }

    #[test]
    fn compares_semver_tags_correctly() {
        assert!(is_newer_version("0.1.0", "v0.2.0"));
        assert!(is_newer_version("0.2.0", "1.0.0"));
        assert!(!is_newer_version("0.2.0", "v0.2.0"));
        assert!(!is_newer_version("0.3.0", "v0.2.9"));
    }
}
