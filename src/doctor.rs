//! `ubique doctor` and the per-integration health shown on the status page.

use crate::config::Config;
use crate::node::Health;
use crate::setup::{self, Env, Integration, Opts};
use serde::Serialize;
use std::net::SocketAddr;
use std::time::Duration;

#[derive(Debug, Clone, Serialize)]
pub struct Finding {
    /// "ok", "info", "warn" or "fail"
    pub level: String,
    pub area: String,
    pub message: String,
    pub advice: Option<String>,
}

fn f(level: &str, area: &str, message: impl Into<String>, advice: Option<&str>) -> Finding {
    Finding {
        level: level.into(),
        area: area.into(),
        message: message.into(),
        advice: advice.map(String::from),
    }
}

pub fn which(name: &str) -> Option<std::path::PathBuf> {
    let path = std::env::var_os("PATH")?;
    for dir in std::env::split_paths(&path) {
        for ext in ["", ".exe"] {
            let p = dir.join(format!("{name}{ext}"));
            if p.is_file() {
                return Some(p);
            }
        }
    }
    None
}

fn client_binary(i: Integration) -> Option<&'static str> {
    match i {
        Integration::Docker => Some("docker"),
        Integration::Containerd => Some("containerd"),
        Integration::Podman => Some("podman"),
        Integration::Crio => Some("crio"),
        Integration::Llmman => Some("llmman"),
        Integration::Fwupd => Some("fwupdmgr"),
    }
}

/// The mirror address clients should use, derived from the listen setting.
pub fn client_mirror_addr(cfg: &Config) -> String {
    let l = &cfg.mirror.listen;
    match l.rsplit_once(':') {
        Some((host, port)) if host == "0.0.0.0" || host == "[::]" || host.is_empty() => {
            format!("127.0.0.1:{port}")
        }
        _ => l.clone(),
    }
}

pub fn integration_health(cfg: &Config) -> Vec<Health> {
    let env = Env::host();
    let o = Opts {
        mirror: client_mirror_addr(cfg),
        ..Opts::default()
    };
    let mut out = vec![];
    for i in Integration::all() {
        if i == Integration::Fwupd && env.os != "linux" {
            continue;
        }
        let present = client_binary(i)
            .map(|b| which(b).is_some())
            .unwrap_or(false);
        let mut user_o = o.clone();
        user_o.user = true;
        let configured = setup::configured(i, &env, &o)
            .or_else(|| setup::configured(i, &env, &user_o))
            .unwrap_or(false);
        let (state, detail) = match (present, configured) {
            (_, true) => ("ok", "configured to use ubique".to_string()),
            (true, false) => (
                "warn",
                format!("installed, not configured: ubique setup {}", i.name()),
            ),
            (false, false) => ("off", "not installed".to_string()),
        };
        out.push(Health {
            name: i.name().into(),
            state: state.into(),
            detail,
        });
    }
    out
}

/// Can multicast datagrams leave this machine and come back? Uses an unused port, not 5353.
pub async fn multicast_check() -> Result<String, String> {
    use std::net::{Ipv4Addr, SocketAddrV4};
    let group = Ipv4Addr::new(239, 255, 42, 99);
    let std_sock = {
        use socket2::{Domain, Protocol, Socket, Type};
        let s = Socket::new(Domain::IPV4, Type::DGRAM, Some(Protocol::UDP))
            .map_err(|e| e.to_string())?;
        s.set_reuse_address(true).map_err(|e| e.to_string())?;
        s.set_nonblocking(true).map_err(|e| e.to_string())?;
        s.bind(&SocketAddr::from(([0, 0, 0, 0], 0)).into())
            .map_err(|e| e.to_string())?;
        std::net::UdpSocket::from(s)
    };
    let sock = tokio::net::UdpSocket::from_std(std_sock).map_err(|e| e.to_string())?;
    let port = sock.local_addr().map_err(|e| e.to_string())?.port();
    let mut joined = 0;
    if let Ok(list) = if_addrs::get_if_addrs() {
        for i in list {
            if let if_addrs::IfAddr::V4(v4) = i.addr {
                if !v4.ip.is_loopback() && sock.join_multicast_v4(group, v4.ip).is_ok() {
                    joined += 1;
                }
            }
        }
    }
    if joined == 0 {
        return Err(
            "no network interface with an IPv4 address could join a multicast group".into(),
        );
    }
    let _ = sock.set_multicast_loop_v4(true);
    sock.send_to(b"ubique-doctor", SocketAddrV4::new(group, port))
        .await
        .map_err(|e| format!("cannot send multicast: {e}"))?;
    let mut buf = [0u8; 64];
    match tokio::time::timeout(Duration::from_millis(800), sock.recv_from(&mut buf)).await {
        Ok(Ok(_)) => Ok(format!("multicast works on {joined} interface(s)")),
        _ => Err("a multicast packet sent here did not come back".into()),
    }
}

async fn clock_skew(cfg: &Config) -> Option<i64> {
    let up = crate::registry::Upstream::new(cfg, &std::env::temp_dir());
    let secs = up.server_date("docker.io").await?;
    Some(crate::util::now_secs() - secs)
}

pub async fn run(cfg: &Config, state_dir: &std::path::Path, offline: bool) -> Vec<Finding> {
    let mut out = vec![];
    if let Err(e) = cfg.validate() {
        out.push(f(
            "fail",
            "config",
            e,
            Some("fix the configuration file: ubique config show"),
        ));
    } else {
        out.push(f("ok", "config", "configuration is valid", None));
    }
    // daemon
    let client = crate::client::ControlClient::from_config(cfg, state_dir);
    let mut status = None;
    if let Ok(c) = &client {
        if let Ok(r) = c.request("GET", "/api/v1/status", None).await {
            status = r.json().ok();
        }
    }
    match &status {
        Some(s) => {
            out.push(f(
                "ok",
                "daemon",
                format!(
                    "running as {} (version {}), peer port {}",
                    s["instance"].as_str().unwrap_or("?"),
                    s["version"].as_str().unwrap_or("?"),
                    s["peer_port"]
                ),
                None,
            ));
            if s["paused"].as_bool() == Some(true) {
                out.push(f(
                    "warn",
                    "daemon",
                    "sharing is paused",
                    Some("ubique resume"),
                ));
            }
            let peers = s["peers"].as_array().map(|a| a.len()).unwrap_or(0);
            if peers == 0 {
                out.push(f(
                    "info",
                    "peers",
                    "no peers seen yet",
                    Some("this is normal on a fresh install; peers appear once another machine runs ubique or passim on the same network, or after the first transfer"),
                ));
            } else {
                out.push(f("ok", "peers", format!("{peers} peer(s) seen"), None));
            }
            if let Some(h) = s["health"].as_array() {
                for item in h {
                    if item["name"] == "mdns" && item["state"] == "error" {
                        out.push(f("fail", "mdns", "multicast DNS could not start", Some("check that UDP port 5353 can be bound with address reuse and that an interface has an IPv4 address; static peers still work")));
                    }
                }
            }
        }
        None => out.push(f(
            "warn",
            "daemon",
            "the daemon is not running (or its control port is not reachable)",
            Some("start it with: ubique daemon   (or ubique service install)"),
        )),
    }
    if status.is_none() {
        let addr: SocketAddr = ([127, 0, 0, 1], cfg.daemon.port).into();
        let lim = crate::peer_client::ClientLimits::default();
        if let Ok(r) = crate::peer_client::request(addr, "GET", "/favicon.ico", &[], &lim).await {
            let server = r
                .headers()
                .get("server")
                .and_then(|v| v.to_str().ok())
                .unwrap_or("unknown")
                .to_string();
            let passim = server.to_ascii_lowercase().contains("passim");
            out.push(f(
                "fail",
                "port",
                format!(
                    "TCP port {} is already answered by another program (Server: {server}){}",
                    cfg.daemon.port,
                    if passim { ": the upstream passim daemon" } else { "" }
                ),
                Some("ubique will not take over the port: stop that program (for passim: systemctl disable --now passim) or choose another port with UBIQUE_PORT"),
            ));
        }
    }
    // port reachability from this machine's point of view
    let port = status
        .as_ref()
        .and_then(|s| s["peer_port"].as_u64())
        .unwrap_or(cfg.daemon.port as u64) as u16;
    if status.is_some() {
        let addr: SocketAddr = ([127, 0, 0, 1], port).into();
        let lim = crate::peer_client::ClientLimits::default();
        match crate::peer_client::request(addr, "GET", "/favicon.ico", &[], &lim).await {
            Ok(r) if r.status().is_success() => out.push(f("ok", "port", format!("peer port {port} answers over HTTPS"), None)),
            _ => out.push(f("fail", "port", format!("peer port {port} does not answer"), Some("check that nothing else uses the port and that the firewall allows TCP {port} from your LAN"))),
        }
        out.push(f("info", "port", format!("other machines must be able to reach TCP {port} on this one; the host firewall must allow it"), None));
    }
    // multicast
    if cfg.discovery.mdns {
        match multicast_check().await {
            Ok(m) => out.push(f("ok", "multicast", m, None)),
            Err(e) => out.push(f(
                "warn",
                "multicast",
                e,
                Some("peers cannot be found automatically; add them under [discovery] static_peers, or fix multicast (Wi-Fi isolation, VPN, container network)"),
            )),
        }
    } else {
        out.push(f(
            "info",
            "multicast",
            "mDNS is disabled in the configuration",
            None,
        ));
    }
    // clock
    if !offline {
        match clock_skew(cfg).await {
            Some(skew) if skew.abs() > 120 => out.push(f(
                "warn",
                "clock",
                format!("the system clock differs from a registry's by {skew} s"),
                Some("fix the clock: expiry and TLS checks depend on it"),
            )),
            Some(_) => out.push(f(
                "ok",
                "clock",
                "system clock agrees with a registry's",
                None,
            )),
            None => out.push(f(
                "info",
                "clock",
                "could not reach a registry to compare clocks",
                None,
            )),
        }
    }
    // metering
    if crate::metering::supported() {
        match crate::metering::is_metered().await {
            Some(true) => out.push(f(
                "warn",
                "metering",
                "the connection is metered: ubique stops advertising",
                Some("ubique resume only overrides a manual pause"),
            )),
            Some(false) => out.push(f("ok", "metering", "the connection is not metered", None)),
            None => out.push(f(
                "info",
                "metering",
                "NetworkManager is not available; metered connections cannot be detected",
                Some("use ubique pause when on a metered link"),
            )),
        }
    } else {
        out.push(f(
            "info",
            "metering",
            "metered connections are not detected on this platform",
            Some("use ubique pause / ubique resume"),
        ));
    }
    // integrations
    let env = Env::host();
    let o = Opts {
        mirror: client_mirror_addr(cfg),
        ..Opts::default()
    };
    let mirror_up = {
        let addr = o.mirror.parse::<SocketAddr>().ok();
        match addr {
            Some(a) => matches!(
                tokio::time::timeout(
                    Duration::from_millis(800),
                    tokio::net::TcpStream::connect(a)
                )
                .await,
                Ok(Ok(_))
            ),
            None => false,
        }
    };
    if cfg.mirror.enabled {
        if mirror_up {
            out.push(f(
                "ok",
                "mirror",
                format!("registry mirror answers on {}", o.mirror),
                None,
            ));
        } else if status.is_some() {
            out.push(f(
                "fail",
                "mirror",
                format!("registry mirror does not answer on {}", o.mirror),
                Some("check [mirror] listen in the configuration"),
            ));
        }
    }
    for i in Integration::all() {
        if i == Integration::Fwupd && env.os != "linux" {
            continue;
        }
        let present = client_binary(i)
            .map(|b| which(b).is_some())
            .unwrap_or(false);
        let mut uo = o.clone();
        uo.user = true;
        let configured = setup::configured(i, &env, &o)
            .or_else(|| setup::configured(i, &env, &uo))
            .unwrap_or(false);
        let area = i.name();
        if configured {
            out.push(f("ok", area, "configured to use ubique", None));
        } else if present {
            out.push(f(
                "warn",
                area,
                "installed but not configured to use ubique",
                Some(&format!(
                    "ubique setup {} --dry-run   then without --dry-run",
                    i.name()
                )),
            ));
        } else {
            out.push(f("info", area, "not installed here", None));
        }
    }
    #[cfg(target_os = "linux")]
    {
        match crate::dbus::name_owner().await {
            Some(owner) if status.is_some() => out.push(f("ok", "dbus", format!("org.freedesktop.Passim is owned by {owner}"), None)),
            Some(owner) => {
                let who = match crate::dbus::owner_process(&owner).await {
                    Some((comm, pid)) => format!("{owner} (process {comm}, pid {pid})"),
                    None => owner,
                };
                let passim = who.contains("passim");
                out.push(f(
                    "fail",
                    "dbus",
                    format!(
                        "org.freedesktop.Passim is already owned by {who}{}; ubique cannot provide the D-Bus service and refuses to start as a system daemon while it does",
                        if passim { ": this is the upstream passim daemon" } else { "" }
                    ),
                    Some("stop the upstream passim daemon before starting ubique: systemctl disable --now passim"),
                ));
            }
            None => out.push(f("info", "dbus", "org.freedesktop.Passim is not owned (no system bus, or ubique is not running as root)", None)),
        }
    }
    out
}

pub fn render(findings: &[Finding]) -> String {
    let mut s = String::new();
    for x in findings {
        let tag = match x.level.as_str() {
            "ok" => "[ ok ]",
            "info" => "[info]",
            "warn" => "[warn]",
            _ => "[FAIL]",
        };
        s.push_str(&format!("{tag} {:<11} {}\n", x.area, x.message));
        if let Some(a) = &x.advice {
            s.push_str(&format!("                   -> {a}\n"));
        }
    }
    s
}
