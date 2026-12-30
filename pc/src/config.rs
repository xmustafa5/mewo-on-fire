//! config.json, TLS identity (cert.der/key.der), devices.json.

use std::fs;
use std::time::{SystemTime, UNIX_EPOCH};

use anyhow::{anyhow, Context, Result};
use rand::RngCore;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::paths;

pub const DEFAULT_PORT: u16 = 47821;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Config {
    #[serde(default)]
    pub pc_id: String,
    #[serde(default)]
    pub name: String,
    #[serde(default = "default_port")]
    pub port: u16,
    /// More addresses for the phones to try, after the ones found on the
    /// network interfaces: a VPN address or a DNS name that reaches this PC
    /// from outside the LAN.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub extra_hosts: Vec<String>,
    /// Relay for phones outside the LAN (`wss://…`, set with
    /// `mewo relay <url>`); empty = none.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub relay: String,
    /// v4.10: the relay is turned off; its address is kept for the next time.
    #[serde(default, skip_serializing_if = "is_false")]
    pub relay_off: bool,
    /// Secret that keeps this PC's place on the relay.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub relay_key: String,
    /// Ask Claude for suggested next messages (`mewo suggestions on`,
    /// see suggest.rs).
    #[serde(default, skip_serializing_if = "is_false")]
    pub suggestions: bool,
    /// v2.6: the GitHub account (a `gh auth login` user) the daemon and its
    /// sessions act as, whatever account gh has active; empty = the active one.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub github_user: String,
    /// v2.7: work hours for the build autopilot, `"09:00-18:00"` local
    /// time (empty = always) and the days it works, 1 = Monday … 7 =
    /// Sunday (empty = every day). Outside them nothing starts; what
    /// runs finishes.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub work_hours: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub work_days: Vec<u8>,
    /// v3.1: a "Build with me" session opens as Claude Code in a terminal
    /// (the Mewo Session window's other body) instead of the chat. Set by
    /// hand in config.json; read each time a session opens.
    #[serde(default, skip_serializing_if = "is_false")]
    pub session_terminal: bool,
    /// v4.3: do not ask Claude to mark the messages the user has to send to
    /// other people (`mewo outbox off`, see outbox.rs). Asked unless set.
    #[serde(default, skip_serializing_if = "is_false")]
    pub outbox_off: bool,
    /// v4.6: tell a session that stopped because the internet dropped to
    /// carry on once it is back (reconnect.rs). Off unless the user ticks it.
    #[serde(default, skip_serializing_if = "is_false")]
    pub auto_continue: bool,
}

fn is_false(b: &bool) -> bool {
    !*b
}

fn default_port() -> u16 {
    DEFAULT_PORT
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Device {
    pub id: String,
    pub name: String,
    pub token: String,
    #[serde(default)]
    pub created: u64,
}

/// Self-signed certificate + PKCS#8 key (both DER) and the cert fingerprint.
pub struct Identity {
    pub cert_der: Vec<u8>,
    pub key_der: Vec<u8>,
    pub fp: String,
}

/// Current unix time in milliseconds.
pub fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

/// `nbytes` random bytes, lowercase hex encoded (so 2*nbytes chars).
pub fn random_hex(nbytes: usize) -> String {
    let mut buf = vec![0u8; nbytes];
    rand::thread_rng().fill_bytes(&mut buf);
    hex::encode(buf)
}

#[cfg(not(target_os = "macos"))]
pub fn hostname() -> String {
    fs::read_to_string("/proc/sys/kernel/hostname")
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "linux-pc".to_string())
}

/// macOS: the computer name from System Settings ("Sam's MacBook Pro"), else
/// the Bonjour host name, else the kernel host name without its domain.
#[cfg(target_os = "macos")]
pub fn hostname() -> String {
    fn output_of(program: &str, args: &[&str]) -> Option<String> {
        let out = std::process::Command::new(program).args(args).output().ok()?;
        if !out.status.success() {
            return None;
        }
        let s = String::from_utf8_lossy(&out.stdout).trim().to_string();
        if s.is_empty() {
            None
        } else {
            Some(s)
        }
    }
    output_of("/usr/sbin/scutil", &["--get", "ComputerName"])
        .or_else(|| output_of("/usr/sbin/scutil", &["--get", "LocalHostName"]))
        .or_else(|| output_of("/bin/hostname", &["-s"]))
        .unwrap_or_else(|| "mac".to_string())
}

/// Lowercase hex SHA-256 of the certificate DER bytes.
pub fn fingerprint(cert_der: &[u8]) -> String {
    hex::encode(Sha256::digest(cert_der))
}

fn is_hex(s: &str, len: usize) -> bool {
    s.len() == len && s.chars().all(|c| c.is_ascii_hexdigit())
}

impl Config {
    /// The relay in use: its address, or empty when there is none or it is
    /// turned off.
    pub fn active_relay(&self) -> &str {
        if self.relay_off { "" } else { &self.relay }
    }
}

/// Sets the relay, or with an empty `url` turns it off (its address stays in
/// the file, v4.10). The key is made once and kept, so the place on a relay
/// stays this PC's.
pub fn set_relay(url: &str) -> Result<Config> {
    let mut cfg = load_or_create()?;
    let url = url.trim().trim_end_matches('/');
    cfg.relay_off = url.is_empty() && !cfg.relay.is_empty();
    if !url.is_empty() {
        cfg.relay = url.to_string();
        if cfg.relay_key.is_empty() {
            cfg.relay_key = random_hex(24);
        }
    }
    save_config(&cfg)?;
    Ok(cfg)
}

/// v4.10: the address in config.json, also while the relay is off.
pub fn saved_relay() -> String {
    fs::read_to_string(paths::config_file())
        .ok()
        .and_then(|text| serde_json::from_str::<Config>(&text).ok())
        .map(|cfg| cfg.relay)
        .unwrap_or_default()
}

/// Whether the hooks should ask Claude for suggestions. Read by the hooks on
/// every prompt, so it only looks at the file (never creates it).
pub fn suggestions_enabled() -> bool {
    fs::read_to_string(paths::config_file())
        .ok()
        .and_then(|text| serde_json::from_str::<Config>(&text).ok())
        .is_some_and(|cfg| cfg.suggestions)
}

/// v3.1: `session_terminal` in config.json.
pub fn session_terminal() -> bool {
    fs::read_to_string(paths::config_file())
        .ok()
        .and_then(|text| serde_json::from_str::<Config>(&text).ok())
        .is_some_and(|cfg| cfg.session_terminal)
}

pub fn set_suggestions(on: bool) -> Result<()> {
    let mut cfg = load_or_create()?;
    cfg.suggestions = on;
    save_config(&cfg)
}

/// v4.3: whether the hooks should ask Claude to mark the messages the user
/// has to send (outbox.rs). On unless config.json says `outbox_off`, so
/// also when the file is missing or unreadable. Read by the hooks on every
/// prompt, so it only looks at the file (never creates it).
pub fn outbox_enabled() -> bool {
    !fs::read_to_string(paths::config_file())
        .ok()
        .and_then(|text| serde_json::from_str::<Config>(&text).ok())
        .is_some_and(|cfg| cfg.outbox_off)
}

pub fn set_outbox(on: bool) -> Result<()> {
    let mut cfg = load_or_create()?;
    cfg.outbox_off = !on;
    save_config(&cfg)
}

/// v4.6: carry on by itself after the internet dropped. Read when it
/// matters, so a tick counts at once (never creates the file).
pub fn auto_continue() -> bool {
    fs::read_to_string(paths::config_file())
        .ok()
        .and_then(|text| serde_json::from_str::<Config>(&text).ok())
        .is_some_and(|cfg| cfg.auto_continue)
}

pub fn set_auto_continue(on: bool) -> Result<()> {
    let mut cfg = load_or_create()?;
    cfg.auto_continue = on;
    save_config(&cfg)
}

pub fn set_work_hours(hours: &str, days: &[u8]) -> Result<()> {
    let mut cfg = load_or_create()?;
    cfg.work_hours = hours.trim().to_string();
    cfg.work_days = days.iter().copied().filter(|d| (1..=7).contains(d)).collect();
    save_config(&cfg)?;
    *WORK.lock().unwrap_or_else(|p| p.into_inner()) = (cfg.work_hours.clone(), cfg.work_days.clone());
    Ok(())
}

/// The work hours as loaded, for the loops (they have no Config in hand).
static WORK: std::sync::Mutex<(String, Vec<u8>)> = std::sync::Mutex::new((String::new(), Vec::new()));

pub fn remember_work_hours(cfg: &Config) {
    *WORK.lock().unwrap_or_else(|p| p.into_inner()) = (cfg.work_hours.clone(), cfg.work_days.clone());
}

pub fn work_hours() -> (String, Vec<u8>) {
    WORK.lock().unwrap_or_else(|p| p.into_inner()).clone()
}

pub fn set_github_user(user: &str) -> Result<()> {
    let mut cfg = load_or_create()?;
    cfg.github_user = user.trim().to_string();
    save_config(&cfg)
}

fn save_config(cfg: &Config) -> Result<()> {
    let text = serde_json::to_string_pretty(cfg)?;
    let path = paths::config_file();
    paths::write_atomic(&path, format!("{text}\n").as_bytes(), 0o644)
        .with_context(|| format!("writing {}", path.display()))
}

/// Load `config.json`, creating it (random pc_id, hostname, default port) if missing.
pub fn load_or_create() -> Result<Config> {
    let path = paths::config_file();
    match fs::read_to_string(&path) {
        Ok(text) => {
            let mut cfg: Config = serde_json::from_str(&text)
                .with_context(|| format!("invalid JSON in {}", path.display()))?;
            let mut dirty = false;
            if !is_hex(&cfg.pc_id, 16) {
                cfg.pc_id = random_hex(8);
                dirty = true;
            }
            if cfg.name.trim().is_empty() {
                cfg.name = hostname();
                dirty = true;
            }
            if cfg.port == 0 {
                cfg.port = DEFAULT_PORT;
                dirty = true;
            }
            if dirty {
                save_config(&cfg)?;
            }
            Ok(cfg)
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            let cfg = Config {
                pc_id: random_hex(8),
                name: hostname(),
                port: DEFAULT_PORT,
                extra_hosts: Vec::new(),
                relay: String::new(),
                relay_off: false,
                relay_key: String::new(),
                suggestions: false,
                github_user: String::new(),
                work_hours: String::new(),
                work_days: Vec::new(),
                session_terminal: false,
                outbox_off: false,
                auto_continue: false,
            };
            save_config(&cfg)?;
            Ok(cfg)
        }
        Err(e) => Err(anyhow!("reading {}: {e}", path.display())),
    }
}

/// Port from an existing config.json (never creates the file), else the default.
pub fn configured_port() -> u16 {
    fs::read_to_string(paths::config_file())
        .ok()
        .and_then(|t| serde_json::from_str::<Config>(&t).ok())
        .map(|c| c.port)
        .filter(|p| *p != 0)
        .unwrap_or(DEFAULT_PORT)
}

/// Load cert.der/key.der, generating a new self-signed pair on first run.
pub fn load_or_create_identity() -> Result<Identity> {
    let cert_path = paths::cert_file();
    let key_path = paths::key_file();

    if let (Ok(cert_der), Ok(key_der)) = (fs::read(&cert_path), fs::read(&key_path)) {
        if !cert_der.is_empty() && !key_der.is_empty() {
            let fp = fingerprint(&cert_der);
            return Ok(Identity {
                cert_der,
                key_der,
                fp,
            });
        }
    }

    let certified = rcgen::generate_simple_self_signed(vec![
        "mewo-on-fire".to_string(),
        "localhost".to_string(),
    ])
    .map_err(|e| anyhow!("generating self-signed certificate: {e}"))?;
    let cert_der: Vec<u8> = certified.cert.der().to_vec();
    let key_der: Vec<u8> = certified.key_pair.serialize_der();

    paths::write_atomic(&key_path, &key_der, 0o600)
        .with_context(|| format!("writing {}", key_path.display()))?;
    paths::write_atomic(&cert_path, &cert_der, 0o644)
        .with_context(|| format!("writing {}", cert_path.display()))?;

    let fp = fingerprint(&cert_der);
    eprintln!("mewo: generated new TLS certificate (fp {fp})");
    Ok(Identity {
        cert_der,
        key_der,
        fp,
    })
}

/// Load devices.json. A missing file means no devices; a corrupt file is moved
/// aside (devices.json.corrupt) so it is not silently overwritten.
pub fn load_devices() -> Vec<Device> {
    let path = paths::devices_file();
    let text = match fs::read_to_string(&path) {
        Ok(t) => t,
        Err(_) => return Vec::new(),
    };
    if text.trim().is_empty() {
        return Vec::new();
    }
    match serde_json::from_str::<Vec<Device>>(&text) {
        Ok(devs) => devs,
        Err(e) => {
            let aside = path.with_file_name("devices.json.corrupt");
            eprintln!(
                "mewo: warning: {} is invalid ({e}); moved to {}",
                path.display(),
                aside.display()
            );
            let _ = fs::rename(&path, &aside);
            Vec::new()
        }
    }
}

/// Save devices.json with mode 600.
pub fn save_devices(devices: &[Device]) -> Result<()> {
    let path = paths::devices_file();
    let text = serde_json::to_string_pretty(devices)?;
    paths::write_atomic(&path, format!("{text}\n").as_bytes(), 0o600)
        .with_context(|| format!("writing {}", path.display()))
}

#[cfg(test)]
mod auto_continue_tests {
    use super::Config;

    /// v4.6: off until it is ticked, also in a config.json from before.
    #[test]
    fn carrying_on_by_itself_is_off_until_ticked() {
        let mut cfg: Config = serde_json::from_str("{\"pc_id\":\"0123456789abcdef\"}").expect("a config");
        assert!(!cfg.auto_continue);
        assert!(!serde_json::to_string(&cfg).expect("json").contains("auto_continue"));
        cfg.auto_continue = true;
        assert!(serde_json::to_string(&cfg).expect("json").contains("\"auto_continue\":true"));
    }
}

#[cfg(test)]
mod relay_tests {
    use super::Config;

    /// v4.10: off keeps the address; a config.json from before is on.
    #[test]
    fn a_relay_that_is_off_is_kept_but_not_used() {
        let mut cfg: Config = serde_json::from_str("{\"relay\":\"wss://relay.example\"}").expect("a config");
        assert_eq!(cfg.active_relay(), "wss://relay.example");
        assert!(!serde_json::to_string(&cfg).expect("json").contains("relay_off"));
        cfg.relay_off = true;
        assert_eq!((cfg.active_relay(), cfg.relay.as_str()), ("", "wss://relay.example"));
    }
}

#[cfg(test)]
mod outbox_tests {
    use super::Config;

    /// v4.3: a config.json from before, or one that does not say, asks for
    /// the messages to send; only "off" is written to the file.
    #[test]
    fn asking_for_messages_to_send_is_on_unless_the_file_says_off() {
        let cfg: Config = serde_json::from_str("{\"pc_id\":\"0123456789abcdef\",\"name\":\"pc\",\"port\":47821}").expect("a config");
        assert!(!cfg.outbox_off);
        assert!(!serde_json::to_string(&cfg).expect("json").contains("outbox_off"));
        let cfg: Config = serde_json::from_str("{\"outbox_off\":true}").expect("a config");
        assert!(cfg.outbox_off);
        assert!(serde_json::to_string(&cfg).expect("json").contains("\"outbox_off\":true"));
    }
}
