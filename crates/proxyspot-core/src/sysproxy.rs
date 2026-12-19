use crate::config::{ProxyProfile, ProxyProtocol};

/// Read the current desktop proxy. The system service uses the saved profile.
pub fn detect_system_proxy() -> Option<ProxyProfile> {
    #[cfg(target_os = "windows")]
    {
        use winreg::enums::HKEY_CURRENT_USER;
        use winreg::RegKey;

        let hkcu = RegKey::predef(HKEY_CURRENT_USER);
        let key = hkcu
            .open_subkey("Software\\Microsoft\\Windows\\CurrentVersion\\Internet Settings")
            .ok()?;

        let enabled: u32 = key.get_value("ProxyEnable").unwrap_or(0);
        if enabled == 0 {
            return None;
        }

        let server: String = key.get_value("ProxyServer").ok()?;
        parse_proxy_spec(&server)
    }

    #[cfg(not(target_os = "windows"))]
    {
        if std::env::var_os("STATE_DIRECTORY").is_some() {
            return None;
        }
        [
            "ALL_PROXY",
            "all_proxy",
            "HTTPS_PROXY",
            "https_proxy",
            "HTTP_PROXY",
            "http_proxy",
        ]
        .iter()
        .filter_map(|name| std::env::var(name).ok())
        .filter(|s| {
            !s.contains("://")
                || ["http://", "socks5://", "socks5h://", "socks://"]
                    .iter()
                    .any(|scheme| s.starts_with(scheme))
        })
        .find_map(|s| parse_proxy_spec(&s.replace("socks5h://", "socks5://")))
        .or_else(gnome_proxy)
    }
}

#[cfg(target_os = "linux")]
fn gnome_proxy() -> Option<ProxyProfile> {
    fn get(name: &str, key: &str) -> Option<String> {
        let out = std::process::Command::new("gsettings")
            .args(["get", name, key])
            .output()
            .ok()?;
        out.status.success().then(|| {
            String::from_utf8_lossy(&out.stdout)
                .trim()
                .trim_matches('\'')
                .to_string()
        })
    }
    if get("org.gnome.system.proxy", "mode")? != "manual" {
        return None;
    }
    for kind in ["socks", "https", "http"] {
        let schema = format!("org.gnome.system.proxy.{kind}");
        let Some(host) = get(&schema, "host").filter(|s| !s.is_empty()) else {
            continue;
        };
        let Some(port) = get(&schema, "port").filter(|s| s != "0") else {
            continue;
        };
        let scheme = if kind == "socks" { "socks5" } else { "http" };
        if let Some(profile) = parse_proxy_spec(&format!("{scheme}://{host}:{port}")) {
            return Some(profile);
        }
    }
    None
}

/// Parses Windows `ProxyServer` strings or standard URLs:
/// - `127.0.0.1:7890`
/// - `socks5://127.0.0.1:10808`
/// - `http://user:pass@127.0.0.1:8080`
/// - `http=127.0.0.1:7890;https=127.0.0.1:7890;socks=127.0.0.1:7891`
pub fn parse_proxy_spec(spec: &str) -> Option<ProxyProfile> {
    let trimmed = spec.trim();
    if trimmed.is_empty() {
        return None;
    }

    // Handle Windows semicolon-separated per-protocol format (prefer socks over http).
    if trimmed.contains('=') && !trimmed.contains("://") {
        let mut socks_candidate: Option<&str> = None;
        let mut http_candidate: Option<&str> = None;
        for part in trimmed.split(';') {
            let Some((scheme, addr)) = part.split_once('=') else {
                continue;
            };
            match scheme.trim().to_ascii_lowercase().as_str() {
                "socks" | "socks5" => socks_candidate = Some(addr.trim()),
                "http" | "https" if http_candidate.is_none() => http_candidate = Some(addr.trim()),
                _ => {}
            }
        }
        if let Some(addr) = socks_candidate {
            return build_profile(
                "sys-socks5",
                "System Proxy (SOCKS5)",
                ProxyProtocol::Socks5,
                addr,
            );
        }
        if let Some(addr) = http_candidate {
            return build_profile("sys-http", "System Proxy (HTTP)", ProxyProtocol::Http, addr);
        }
        return None;
    }

    if let Some(rest) = trimmed
        .strip_prefix("socks5://")
        .or_else(|| trimmed.strip_prefix("socks://"))
    {
        return build_profile(
            "sys-socks5",
            "System Proxy (SOCKS5)",
            ProxyProtocol::Socks5,
            rest,
        );
    }
    if let Some(rest) = trimmed
        .strip_prefix("http://")
        .or_else(|| trimmed.strip_prefix("https://"))
    {
        return build_profile("sys-http", "System Proxy (HTTP)", ProxyProtocol::Http, rest);
    }

    // Default bare host:port in Windows Internet Settings is HTTP CONNECT.
    build_profile("sys-http", "System Proxy", ProxyProtocol::Http, trimmed)
}

fn build_profile(
    id: &str,
    name: &str,
    protocol: ProxyProtocol,
    raw_addr: &str,
) -> Option<ProxyProfile> {
    let raw_addr = raw_addr.trim_end_matches('/');
    let (auth_part, host_port) = match raw_addr.rsplit_once('@') {
        Some((auth, hp)) => (Some(auth), hp),
        None => (None, raw_addr),
    };

    let (username, password) = match auth_part {
        Some(auth) => match auth.split_once(':') {
            Some((u, p)) => (Some(u.to_string()), Some(p.to_string())),
            None => (Some(auth.to_string()), None),
        },
        None => (None, None),
    };

    let (host, port_str) = host_port.rsplit_once(':')?;
    let port: u16 = port_str.parse().ok()?;
    if host.is_empty() {
        return None;
    }

    Some(ProxyProfile {
        id: id.to_string(),
        name: format!("{} ({}:{})", name, host, port),
        protocol,
        host: host.to_string(),
        port,
        username,
        password,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_windows_multi_protocol_string_preferring_socks() {
        let p = parse_proxy_spec("http=127.0.0.1:7890;https=127.0.0.1:7890;socks=127.0.0.1:10808")
            .unwrap();
        assert_eq!(p.protocol, ProxyProtocol::Socks5);
        assert_eq!(p.host, "127.0.0.1");
        assert_eq!(p.port, 10808);
    }

    #[test]
    fn parses_bare_host_port_as_http() {
        let p = parse_proxy_spec("127.0.0.1:7890").unwrap();
        assert_eq!(p.protocol, ProxyProtocol::Http);
        assert_eq!(p.host, "127.0.0.1");
        assert_eq!(p.port, 7890);
    }

    #[test]
    fn parses_authenticated_socks5_url() {
        let p = parse_proxy_spec("socks5://alice:secret@192.168.1.5:1080").unwrap();
        assert_eq!(p.protocol, ProxyProtocol::Socks5);
        assert_eq!(p.host, "192.168.1.5");
        assert_eq!(p.port, 1080);
        assert_eq!(p.username.as_deref(), Some("alice"));
        assert_eq!(p.password.as_deref(), Some("secret"));
    }
}
