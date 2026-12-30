use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};
use std::process::Command;
use thiserror::Error;

#[derive(Debug, Error)]
pub enum SysProxyError {
    #[error("io error: {0}")]
    Io(#[from] std::io::Error),
    #[error("platform command failed: {0}")]
    Command(String),
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SystemProxyState {
    pub active: bool,
    pub host: String,
    pub port: u16,
    pub platform: String,
    /// Saved previous settings so watchdog/atexit can restore clean network state (spec §4.1 & §7).
    pub previous_gnome_mode: Option<String>,
    pub previous_macos_services: Vec<String>,
}

/// Persisted system proxy state file (`~/.glint/system-proxy-state.json`) for crash recovery & watchdog.
fn state_file(glint_dir: &Path) -> PathBuf {
    glint_dir.join("system-proxy-state.json")
}

/// RAII Guard that automatically restores the OS system proxy when dropped (`atexit` safety net).
pub struct SystemProxyGuard {
    glint_dir: PathBuf,
    armed: bool,
}

impl SystemProxyGuard {
    pub fn enable(glint_dir: &Path, host: &str, port: u16) -> Result<Self, SysProxyError> {
        enable_system_proxy(glint_dir, host, port)?;
        Ok(Self {
            glint_dir: glint_dir.to_path_buf(),
            armed: true,
        })
    }

    pub fn disarm(&mut self) {
        self.armed = false;
    }
}

impl Drop for SystemProxyGuard {
    fn drop(&mut self) {
        if self.armed {
            let _ = disable_system_proxy(&self.glint_dir);
        }
    }
}

/// Recover from an earlier abnormal exit where system proxy was left enabled (spec §4.1 & §7).
pub fn recover_stale_system_proxy(glint_dir: &Path) -> Result<bool, SysProxyError> {
    let p = state_file(glint_dir);
    if !p.exists() {
        return Ok(false);
    }
    let raw = std::fs::read_to_string(&p)?;
    if let Ok(st) = serde_json::from_str::<SystemProxyState>(&raw) {
        if st.active {
            tracing::warn!("Detected stale Glint system proxy from previous crash — restoring OS network settings");
            disable_system_proxy(glint_dir)?;
            return Ok(true);
        }
    }
    Ok(false)
}

/// Enable OS-level HTTP/HTTPS system proxy across macOS / Windows / Linux (GNOME).
pub fn enable_system_proxy(glint_dir: &Path, host: &str, port: u16) -> Result<SystemProxyState, SysProxyError> {
    std::fs::create_dir_all(glint_dir)?;
    let mut state = SystemProxyState {
        active: true,
        host: host.to_string(),
        port,
        platform: std::env::consts::OS.to_string(),
        previous_gnome_mode: None,
        previous_macos_services: Vec::new(),
    };

    #[cfg(target_os = "macos")]
    {
        let services = list_macos_network_services()?;
        for svc in &services {
            let _ = Command::new("networksetup")
                .args(["-setwebproxy", svc, host, &port.to_string()])
                .status();
            let _ = Command::new("networksetup")
                .args(["-setsecurewebproxy", svc, host, &port.to_string()])
                .status();
            let _ = Command::new("networksetup")
                .args(["-setwebproxystate", svc, "on"])
                .status();
            let _ = Command::new("networksetup")
                .args(["-setsecurewebproxystate", svc, "on"])
                .status();
        }
        state.previous_macos_services = services;
    }

    #[cfg(target_os = "windows")]
    {
        windows_set_proxy(true, &format!("{host}:{port}"))?;
    }

    #[cfg(target_os = "linux")]
    {
        if let Ok(prev) = Command::new("gsettings")
            .args(["get", "org.gnome.system.proxy", "mode"])
            .output()
        {
            if prev.status.success() {
                state.previous_gnome_mode =
                    Some(String::from_utf8_lossy(&prev.stdout).trim().to_string());
                let _ = Command::new("gsettings")
                    .args(["set", "org.gnome.system.proxy.http", "host", host])
                    .status();
                let _ = Command::new("gsettings")
                    .args(["set", "org.gnome.system.proxy.http", "port", &port.to_string()])
                    .status();
                let _ = Command::new("gsettings")
                    .args(["set", "org.gnome.system.proxy.https", "host", host])
                    .status();
                let _ = Command::new("gsettings")
                    .args(["set", "org.gnome.system.proxy.https", "port", &port.to_string()])
                    .status();
                let _ = Command::new("gsettings")
                    .args(["set", "org.gnome.system.proxy", "mode", "manual"])
                    .status();
            }
        }
    }

    std::fs::write(state_file(glint_dir), serde_json::to_string_pretty(&state).unwrap_or_default())?;
    Ok(state)
}

/// Restore / disable OS-level HTTP/HTTPS system proxy cleanly.
pub fn disable_system_proxy(glint_dir: &Path) -> Result<(), SysProxyError> {
    let p = state_file(glint_dir);
    let saved: Option<SystemProxyState> = std::fs::read_to_string(&p)
        .ok()
        .and_then(|s| serde_json::from_str(&s).ok());

    #[cfg(target_os = "macos")]
    {
        let services = saved
            .as_ref()
            .map(|s| s.previous_macos_services.clone())
            .filter(|v| !v.is_empty())
            .unwrap_or_else(|| list_macos_network_services().unwrap_or_default());
        for svc in &services {
            let _ = Command::new("networksetup")
                .args(["-setwebproxystate", svc, "off"])
                .status();
            let _ = Command::new("networksetup")
                .args(["-setsecurewebproxystate", svc, "off"])
                .status();
        }
    }

    #[cfg(target_os = "windows")]
    {
        let _ = windows_set_proxy(false, "");
    }

    #[cfg(target_os = "linux")]
    {
        let mode = saved
            .as_ref()
            .and_then(|s| s.previous_gnome_mode.as_deref())
            .unwrap_or("'none'")
            .trim_matches('\'');
        let _ = Command::new("gsettings")
            .args(["set", "org.gnome.system.proxy", "mode", mode])
            .status();
    }

    if p.exists() {
        let _ = std::fs::remove_file(p);
    }
    Ok(())
}

/// Install Glint's local Root CA (`~/.glint/ca.pem`) into the OS trust store (spec §4.1).
/// - macOS: `security add-trusted-cert`
/// - Windows: `certutil -user -addstore Root` (zero admin UAC prompt!)
/// - Linux: returns guidance & env snippet (`SSL_CERT_FILE` / `NODE_EXTRA_CA_CERTS`).
pub fn install_root_ca(ca_cert_path: &Path) -> Result<String, SysProxyError> {
    if !ca_cert_path.exists() {
        return Err(SysProxyError::Command(format!(
            "CA certificate not found at {}",
            ca_cert_path.display()
        )));
    }

    #[cfg(target_os = "macos")]
    {
        let keychain = directories::BaseDirs::new()
            .map(|d| d.home_dir().join("Library/Keychains/login.keychain-db"))
            .unwrap_or_else(|| PathBuf::from("login.keychain-db"));
        let out = Command::new("security")
            .args([
                "add-trusted-cert",
                "-r",
                "trustRoot",
                "-k",
                &keychain.to_string_lossy(),
                &ca_cert_path.to_string_lossy(),
            ])
            .output()?;
        if out.status.success() {
            return Ok("Installed Glint Root CA into macOS Login Keychain.".into());
        }
        return Err(SysProxyError::Command(
            String::from_utf8_lossy(&out.stderr).into_owned(),
        ));
    }

    #[cfg(target_os = "windows")]
    {
        // Spec §4.1: `certutil -user -addstore Root` installs to CurrentUser Root without UAC elevation
        let out = Command::new("certutil")
            .args(["-user", "-addstore", "Root", &ca_cert_path.to_string_lossy()])
            .output()?;
        if out.status.success() {
            return Ok("Installed Glint Root CA into Windows CurrentUser Root store (no UAC needed).".into());
        }
        return Err(SysProxyError::Command(
            String::from_utf8_lossy(&out.stderr).into_owned(),
        ));
    }

    #[cfg(target_os = "linux")]
    {
        Ok(format!(
            "On Linux, use the certificate-free reverse proxy or export SSL_CERT_FILE=\"{}\" and NODE_EXTRA_CA_CERTS=\"{}\".",
            ca_cert_path.display(),
            ca_cert_path.display()
        ))
    }
}

/// Watchdog monitor loop: watches `parent_pid` and restores system proxy immediately if parent dies abnormally.
pub fn run_proxy_watchdog(parent_pid: u32, glint_dir: &Path) {
    use sysinfo::{Pid, ProcessesToUpdate, System};
    let mut sys = System::new();
    let target = Pid::from_u32(parent_pid);
    loop {
        std::thread::sleep(std::time::Duration::from_secs(2));
        sys.refresh_processes(ProcessesToUpdate::Some(&[target]), true);
        if sys.process(target).is_none() {
            let _ = recover_stale_system_proxy(glint_dir);
            break;
        }
    }
}

#[cfg(target_os = "macos")]
fn list_macos_network_services() -> Result<Vec<String>, SysProxyError> {
    let out = Command::new("networksetup")
        .arg("-listallnetworkservices")
        .output()?;
    let text = String::from_utf8_lossy(&out.stdout);
    let services = text
        .lines()
        .skip(1)
        .map(|l| l.trim())
        .filter(|l| !l.is_empty() && !l.starts_with('*'))
        .map(|l| l.to_string())
        .collect();
    Ok(services)
}

#[cfg(target_os = "windows")]
fn windows_set_proxy(enable: bool, server: &str) -> Result<(), SysProxyError> {
    use windows_sys::Win32::Networking::WinInet::{
        InternetSetOptionW, INTERNET_OPTION_REFRESH, INTERNET_OPTION_SETTINGS_CHANGED,
    };

    let key = r"HKCU\Software\Microsoft\Windows\CurrentVersion\Internet Settings";
    let enable_val = if enable { "1" } else { "0" };
    let status = Command::new("reg")
        .args(["add", key, "/v", "ProxyEnable", "/t", "REG_DWORD", "/d", enable_val, "/f"])
        .status()?;
    if !status.success() {
        return Err(SysProxyError::Command("reg add ProxyEnable failed".into()));
    }
    if enable {
        let _ = Command::new("reg")
            .args(["add", key, "/v", "ProxyServer", "/t", "REG_SZ", "/d", server, "/f"])
            .status();
        let _ = Command::new("reg")
            .args([
                "add",
                key,
                "/v",
                "ProxyOverride",
                "/t",
                "REG_SZ",
                "/d",
                "localhost;127.*;<local>",
                "/f",
            ])
            .status();
    }
    // Notify WinINet immediately so browsers & apps pick up the change without restart (spec §4.1)
    unsafe {
        InternetSetOptionW(std::ptr::null_mut(), INTERNET_OPTION_SETTINGS_CHANGED, std::ptr::null_mut(), 0);
        InternetSetOptionW(std::ptr::null_mut(), INTERNET_OPTION_REFRESH, std::ptr::null_mut(), 0);
    }
    Ok(())
}
