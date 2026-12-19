//! Configuration: one TOML file, platform default locations, environment overrides.

use serde::{Deserialize, Deserializer, Serialize};
use std::path::{Path, PathBuf};

/// Byte size that may be written as an integer or as a string such as "20GiB".
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub struct ByteSize(pub u64);

impl<'de> Deserialize<'de> for ByteSize {
    fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        #[derive(Deserialize)]
        #[serde(untagged)]
        enum Raw {
            N(u64),
            S(String),
        }
        match Raw::deserialize(d)? {
            Raw::N(n) => Ok(ByteSize(n)),
            Raw::S(s) => crate::util::parse_size(&s)
                .map(ByteSize)
                .ok_or_else(|| serde::de::Error::custom(format!("invalid size {s:?}"))),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Mode {
    System,
    User,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Config {
    pub daemon: DaemonConfig,
    pub limits: LimitsConfig,
    pub cache: CacheConfig,
    pub discovery: DiscoveryConfig,
    #[serde(rename = "static")]
    pub static_dirs: Vec<StaticDir>,
    pub mirror: MirrorConfig,
    pub control: ControlConfig,
    pub metering: MeteringConfig,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct DaemonConfig {
    /// HTTPS peer protocol port.
    pub port: u16,
    /// Address the peer listener binds to.
    pub bind: String,
    /// Also listen on the IPv6 wildcard.
    pub ipv6: bool,
    /// Directory for certificate, token, checksum cache and items. Empty: platform default.
    pub state_dir: String,
    /// mDNS instance name. Empty: "Ubique-XXXX" with random hex.
    pub name: String,
    /// Refuse to publish or store items larger than this many bytes (0: no limit).
    pub max_item_size: ByteSize,
    /// Seconds a (client address, hash) pair must wait before being served again.
    pub cooldown_secs: u64,
    /// Kilograms of CO2e attributed to each gigabyte not downloaded from the internet.
    pub carbon_cost: f64,
    pub default_max_age: u32,
    pub default_share_limit: u32,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct LimitsConfig {
    /// Maximum simultaneous uploads to peers; more get 503.
    pub max_uploads: usize,
    /// Total upload rate in bytes per second (0: unlimited).
    pub upload_rate: ByteSize,
    /// Seconds a client has to send its request headers.
    pub header_timeout_secs: u64,
    /// Largest accepted request head in bytes.
    pub max_request_bytes: usize,
    /// Serve clients on public addresses too (default: private, link-local and loopback only).
    pub serve_public: bool,
    /// Milliseconds allowed to connect to a peer.
    pub peer_connect_timeout_ms: u64,
    /// Milliseconds without a byte from a peer before it is abandoned.
    pub peer_stall_timeout_ms: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct CacheConfig {
    /// Size bound of the pull-through cache area.
    pub max_size: ByteSize,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct DiscoveryConfig {
    /// Use multicast DNS to find peers and to be found.
    pub mdns: bool,
    /// Static peers "host:port", asked directly over the peer protocol.
    pub static_peers: Vec<String>,
    /// Seconds a "nobody has it" answer is remembered.
    pub negative_ttl_secs: u64,
    /// Seconds a misbehaving peer is skipped.
    pub peer_cooldown_secs: u64,
    /// Milliseconds to wait for mDNS answers.
    pub lookup_timeout_ms: u64,
    /// UDP port used for mDNS (5353 unless testing).
    pub mdns_port: u16,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct StaticDir {
    pub path: String,
    /// "flat" (any files, hashed) or "oci-blobs" (file names are sha256 digests).
    #[serde(default = "default_layout")]
    pub layout: String,
}

fn default_layout() -> String {
    "flat".into()
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct MirrorConfig {
    pub enabled: bool,
    /// Listen address of the plain-HTTP registry mirror.
    pub listen: String,
    /// Registry used when a request names none.
    pub default_registry: String,
    /// Use a remembered tag-to-digest mapping when the registry is unreachable.
    pub stale_tags: bool,
    pub stale_tag_max_age_secs: u64,
    pub allow_registries: Vec<String>,
    pub deny_registries: Vec<String>,
    pub allow_repositories: Vec<String>,
    pub deny_repositories: Vec<String>,
    /// Registries reached over plain HTTP (for example a local test registry).
    pub http_registries: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct ControlConfig {
    /// Loopback listener for the status page, metrics and the control API.
    pub listen: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct MeteringConfig {
    /// Stop advertising while NetworkManager reports a metered connection (Linux only).
    pub respect_metered: bool,
}

impl Default for DaemonConfig {
    fn default() -> Self {
        DaemonConfig {
            port: 27500,
            bind: "0.0.0.0".into(),
            ipv6: false,
            state_dir: String::new(),
            name: String::new(),
            max_item_size: ByteSize(0),
            cooldown_secs: 2,
            carbon_cost: 0.0,
            default_max_age: 86400,
            default_share_limit: 5,
        }
    }
}
impl Default for LimitsConfig {
    fn default() -> Self {
        LimitsConfig {
            max_uploads: 16,
            upload_rate: ByteSize(0),
            header_timeout_secs: 10,
            max_request_bytes: 16 * 1024,
            serve_public: false,
            peer_connect_timeout_ms: 5000,
            peer_stall_timeout_ms: 30000,
        }
    }
}
impl Default for CacheConfig {
    fn default() -> Self {
        CacheConfig {
            max_size: ByteSize(20 * 1024 * 1024 * 1024),
        }
    }
}
impl Default for DiscoveryConfig {
    fn default() -> Self {
        DiscoveryConfig {
            mdns: true,
            static_peers: vec![],
            negative_ttl_secs: 30,
            peer_cooldown_secs: 60,
            lookup_timeout_ms: 1500,
            mdns_port: 5353,
        }
    }
}
impl Default for MirrorConfig {
    fn default() -> Self {
        MirrorConfig {
            enabled: true,
            listen: "127.0.0.1:27501".into(),
            default_registry: "docker.io".into(),
            stale_tags: true,
            stale_tag_max_age_secs: 86400,
            allow_registries: vec![],
            deny_registries: vec![],
            allow_repositories: vec![],
            deny_repositories: vec![],
            http_registries: vec![],
        }
    }
}
impl Default for ControlConfig {
    fn default() -> Self {
        ControlConfig {
            listen: "127.0.0.1:27502".into(),
        }
    }
}
impl Default for MeteringConfig {
    fn default() -> Self {
        MeteringConfig {
            respect_metered: true,
        }
    }
}

/// Where the config file and data live by default.
pub fn default_config_path(mode: Mode) -> PathBuf {
    match (mode, std::env::consts::OS) {
        (Mode::System, "linux") => PathBuf::from("/etc/ubique/ubique.toml"),
        (Mode::System, "macos") => PathBuf::from("/Library/Application Support/ubique/ubique.toml"),
        (Mode::System, "windows") => program_data().join("ubique").join("ubique.toml"),
        (Mode::User, "linux") => xdg("XDG_CONFIG_HOME", ".config").join("ubique/ubique.toml"),
        (Mode::User, "macos") => home()
            .join("Library/Application Support/ubique")
            .join("ubique.toml"),
        (Mode::User, "windows") => env_path("APPDATA")
            .unwrap_or_else(|| home().join("AppData/Roaming"))
            .join("ubique")
            .join("ubique.toml"),
        (_, _) => PathBuf::from("ubique.toml"),
    }
}

pub fn default_state_dir(mode: Mode) -> PathBuf {
    match (mode, std::env::consts::OS) {
        (Mode::System, "linux") => PathBuf::from("/var/lib/ubique"),
        (Mode::System, "macos") => PathBuf::from("/Library/Application Support/ubique/state"),
        (Mode::System, "windows") => program_data().join("ubique").join("state"),
        (Mode::User, "linux") => xdg("XDG_DATA_HOME", ".local/share").join("ubique"),
        (Mode::User, "macos") => home().join("Library/Application Support/ubique/state"),
        (Mode::User, "windows") => env_path("LOCALAPPDATA")
            .unwrap_or_else(|| home().join("AppData/Local"))
            .join("ubique"),
        (_, _) => PathBuf::from("ubique-state"),
    }
}

fn env_path(k: &str) -> Option<PathBuf> {
    std::env::var_os(k)
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
}
fn home() -> PathBuf {
    env_path("HOME")
        .or_else(|| env_path("USERPROFILE"))
        .unwrap_or_else(|| PathBuf::from("."))
}
fn xdg(var: &str, fallback: &str) -> PathBuf {
    env_path(var).unwrap_or_else(|| home().join(fallback))
}
fn program_data() -> PathBuf {
    env_path("ProgramData").unwrap_or_else(|| PathBuf::from(r"C:\ProgramData"))
}

/// System mode when running with administrator privileges (Unix root), else per-user mode.
/// `UBIQUE_MODE=system|user` overrides.
pub fn detect_mode() -> Mode {
    match std::env::var("UBIQUE_MODE").as_deref() {
        Ok("system") => return Mode::System,
        Ok("user") => return Mode::User,
        _ => {}
    }
    #[cfg(unix)]
    {
        if unsafe { libc::geteuid() } == 0 {
            return Mode::System;
        }
    }
    Mode::User
}

impl Config {
    pub fn state_dir(&self, mode: Mode) -> PathBuf {
        if self.daemon.state_dir.is_empty() {
            default_state_dir(mode)
        } else {
            PathBuf::from(&self.daemon.state_dir)
        }
    }

    /// Parse TOML text. Unknown keys are an error so typos are noticed.
    pub fn from_toml(text: &str) -> Result<Config, String> {
        toml::from_str(text).map_err(|e| e.to_string())
    }

    /// Load the file at `path` (missing file: defaults), then apply environment overrides.
    pub fn load(path: Option<&Path>, mode: Mode) -> Result<(Config, PathBuf), String> {
        let path = match path {
            Some(p) => p.to_path_buf(),
            None => match std::env::var_os("UBIQUE_CONFIG") {
                Some(p) => PathBuf::from(p),
                None => default_config_path(mode),
            },
        };
        let mut cfg = match std::fs::read_to_string(&path) {
            Ok(t) => Config::from_toml(&t).map_err(|e| format!("{}: {e}", path.display()))?,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Config::default(),
            Err(e) => return Err(format!("{}: {e}", path.display())),
        };
        cfg.apply_env(&|k| std::env::var(k).ok())?;
        Ok((cfg, path))
    }

    /// Apply `UBIQUE_*` overrides. `get` looks a variable up (injectable for tests).
    pub fn apply_env(&mut self, get: &dyn Fn(&str) -> Option<String>) -> Result<(), String> {
        fn b(v: &str) -> bool {
            matches!(v.to_ascii_lowercase().as_str(), "1" | "true" | "yes" | "on")
        }
        fn num<T: std::str::FromStr>(k: &str, v: &str) -> Result<T, String> {
            v.parse().map_err(|_| format!("{k}: invalid number {v:?}"))
        }
        fn size(k: &str, v: &str) -> Result<ByteSize, String> {
            crate::util::parse_size(v)
                .map(ByteSize)
                .ok_or_else(|| format!("{k}: invalid size {v:?}"))
        }
        if let Some(v) = get("UBIQUE_PORT") {
            self.daemon.port = num("UBIQUE_PORT", &v)?;
        }
        if let Some(v) = get("UBIQUE_BIND") {
            self.daemon.bind = v;
        }
        if let Some(v) = get("UBIQUE_STATE_DIR") {
            self.daemon.state_dir = v;
        }
        if let Some(v) = get("UBIQUE_NAME") {
            self.daemon.name = v;
        }
        if let Some(v) = get("UBIQUE_MAX_ITEM_SIZE") {
            self.daemon.max_item_size = size("UBIQUE_MAX_ITEM_SIZE", &v)?;
        }
        if let Some(v) = get("UBIQUE_UPLOAD_RATE") {
            self.limits.upload_rate = size("UBIQUE_UPLOAD_RATE", &v)?;
        }
        if let Some(v) = get("UBIQUE_COOLDOWN") {
            self.daemon.cooldown_secs = num("UBIQUE_COOLDOWN", &v)?;
        }
        if let Some(v) = get("UBIQUE_CACHE_MAX_SIZE") {
            self.cache.max_size = size("UBIQUE_CACHE_MAX_SIZE", &v)?;
        }
        if let Some(v) = get("UBIQUE_MDNS") {
            self.discovery.mdns = b(&v);
        }
        if let Some(v) = get("UBIQUE_STATIC_PEERS") {
            self.discovery.static_peers = v
                .split(',')
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty())
                .collect();
        }
        if let Some(v) = get("UBIQUE_MIRROR_LISTEN") {
            self.mirror.listen = v;
        }
        if let Some(v) = get("UBIQUE_MIRROR") {
            self.mirror.enabled = b(&v);
        }
        if let Some(v) = get("UBIQUE_CONTROL_LISTEN") {
            self.control.listen = v;
        }
        if let Some(v) = get("UBIQUE_HTTP_REGISTRIES") {
            self.mirror.http_registries = v
                .split(',')
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty())
                .collect();
        }
        Ok(())
    }

    pub fn validate(&self) -> Result<(), String> {
        for s in &self.static_dirs {
            if s.layout != "flat" && s.layout != "oci-blobs" {
                return Err(format!(
                    "static directory {}: layout must be \"flat\" or \"oci-blobs\"",
                    s.path
                ));
            }
        }
        Ok(())
    }

    pub fn to_toml(&self) -> String {
        toml::to_string_pretty(self).unwrap_or_default()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn defaults_roundtrip() {
        let c = Config::default();
        let t = c.to_toml();
        let back = Config::from_toml(&t).unwrap();
        assert_eq!(back.daemon.port, 27500);
        assert_eq!(back.mirror.listen, "127.0.0.1:27501");
    }

    #[test]
    fn partial_file_and_sizes() {
        let c = Config::from_toml(
            "[cache]\nmax_size = \"2GiB\"\n[daemon]\nport = 1234\n[[static]]\npath = \"/x\"\nlayout = \"oci-blobs\"\n",
        )
        .unwrap();
        assert_eq!(c.cache.max_size.0, 2 * 1024 * 1024 * 1024);
        assert_eq!(c.daemon.port, 1234);
        assert_eq!(c.static_dirs[0].layout, "oci-blobs");
        assert!(c.validate().is_ok());
    }

    #[test]
    fn unknown_key_rejected() {
        assert!(Config::from_toml("[daemon]\nprot = 1\n").is_err());
    }

    #[test]
    fn env_overrides() {
        let mut c = Config::default();
        let env = |k: &str| match k {
            "UBIQUE_PORT" => Some("4000".to_string()),
            "UBIQUE_STATIC_PEERS" => Some("a:1, b:2".to_string()),
            "UBIQUE_MDNS" => Some("0".to_string()),
            _ => None,
        };
        c.apply_env(&env).unwrap();
        assert_eq!(c.daemon.port, 4000);
        assert_eq!(c.discovery.static_peers, vec!["a:1", "b:2"]);
        assert!(!c.discovery.mdns);
    }
}
