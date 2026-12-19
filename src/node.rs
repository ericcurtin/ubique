//! The running daemon: shared state and the listeners.

use crate::config::{Config, Mode};
use crate::control;
use crate::discovery::Discovery;
use crate::http::{self, RateLimiter};
use crate::mdns::{Mdns, MdnsConfig};
use crate::peer;
use crate::peer_client::{ClientLimits, PeerFetcher};
use crate::registry::Upstream;
use crate::stats::Stats;
use crate::store::{Layout, Store, StoreConfig};
use crate::util::{now_secs, random_hex};
use serde::Serialize;
use std::collections::HashMap;
use std::net::{IpAddr, SocketAddr};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU16, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tokio::net::TcpListener;
use tokio::sync::{broadcast, watch, Semaphore};
use tokio::task::JoinHandle;
use tokio_rustls::TlsAcceptor;

#[derive(Debug, Clone, Serialize)]
pub struct Health {
    pub name: String,
    /// "ok", "warn", "off" or "error"
    pub state: String,
    pub detail: String,
}

pub struct Core {
    pub cfg: Config,
    pub mode: Mode,
    pub state_dir: PathBuf,
    pub store: Arc<Store>,
    pub stats: Arc<Stats>,
    pub discovery: Arc<Discovery>,
    pub fetcher: PeerFetcher,
    pub upstream: Upstream,
    pub instance: String,
    pub token: String,
    pub paused: AtomicBool,
    user_paused: AtomicBool,
    metered: AtomicBool,
    peer_port: AtomicU16,
    pub started: Instant,
    pub upload_sem: Arc<Semaphore>,
    pub limiter: Option<Arc<RateLimiter>>,
    cooldowns: Mutex<HashMap<(IpAddr, String), Instant>>,
    pub changed_tx: broadcast::Sender<()>,
    pub flights: crate::mirror::Flights,
    pub listening: Mutex<Listening>,
}

#[derive(Default, Clone)]
pub struct Listening {
    pub peer: Option<SocketAddr>,
    pub mirror: Option<SocketAddr>,
    pub control: Option<SocketAddr>,
    pub mdns: Option<String>,
}

impl Core {
    pub fn new(cfg: Config, mode: Mode) -> Result<Arc<Core>, String> {
        cfg.validate()?;
        let state_dir = cfg.state_dir(mode);
        std::fs::create_dir_all(&state_dir).map_err(|e| format!("{}: {e}", state_dir.display()))?;
        let mut sc = StoreConfig::new(&state_dir);
        sc.max_item_size = cfg.daemon.max_item_size.0;
        sc.cache_max = cfg.cache.max_size.0;
        sc.default_max_age = cfg.daemon.default_max_age;
        sc.default_share_limit = cfg.daemon.default_share_limit;
        let store = Store::open(sc).map_err(|e| e.to_string())?;
        let dirs = cfg
            .static_dirs
            .iter()
            .map(|d| {
                (
                    PathBuf::from(&d.path),
                    if d.layout == "oci-blobs" {
                        Layout::OciBlobs
                    } else {
                        Layout::Flat
                    },
                )
            })
            .collect();
        store.set_static_dirs(dirs);
        let stats = Arc::new(Stats::default());
        let discovery = Discovery::new(
            cfg.discovery.static_peers.clone(),
            Duration::from_secs(cfg.discovery.negative_ttl_secs),
            Duration::from_secs(cfg.discovery.peer_cooldown_secs),
            Duration::from_millis(cfg.discovery.lookup_timeout_ms),
        );
        let limits = ClientLimits {
            connect_timeout: Duration::from_millis(cfg.limits.peer_connect_timeout_ms),
            stall_timeout: Duration::from_millis(cfg.limits.peer_stall_timeout_ms),
        };
        let instance = if cfg.daemon.name.is_empty() {
            format!("Ubique-{}", random_hex(2).to_ascii_uppercase())
        } else {
            cfg.daemon.name.clone()
        };
        let token = random_hex(32);
        let (tx, _) = broadcast::channel(16);
        let core = Core {
            fetcher: PeerFetcher {
                discovery: discovery.clone(),
                stats: stats.clone(),
                limits,
            },
            upstream: Upstream::new(&cfg, &state_dir),
            upload_sem: Arc::new(Semaphore::new(cfg.limits.max_uploads.max(1))),
            limiter: RateLimiter::new(cfg.limits.upload_rate.0),
            cfg,
            mode,
            state_dir,
            store,
            stats,
            discovery,
            instance,
            token,
            paused: AtomicBool::new(false),
            user_paused: AtomicBool::new(false),
            metered: AtomicBool::new(false),
            peer_port: AtomicU16::new(0),
            started: Instant::now(),
            cooldowns: Mutex::new(HashMap::new()),
            changed_tx: tx,
            flights: crate::mirror::Flights::default(),
            listening: Mutex::new(Listening::default()),
        };
        Ok(Arc::new(core))
    }

    pub fn peer_port(&self) -> u16 {
        self.peer_port.load(Ordering::SeqCst)
    }

    /// Per (client, hash) cooldown. Returns false when the client must wait.
    pub fn cooldown_ok(&self, ip: IpAddr, hash: &str) -> bool {
        let secs = self.cfg.daemon.cooldown_secs;
        if secs == 0 {
            return true;
        }
        let now = Instant::now();
        let mut g = self.cooldowns.lock().unwrap();
        if g.len() > 10_000 {
            g.retain(|_, t| now.duration_since(*t) < Duration::from_secs(secs));
        }
        let key = (ip.to_canonical(), hash.to_string());
        if let Some(t) = g.get(&key) {
            if now.duration_since(*t) < Duration::from_secs(secs) {
                return false;
            }
        }
        g.insert(key, now);
        true
    }

    /// Something visible changed (items, state): wake D-Bus signal emitters.
    pub fn changed(&self) {
        let _ = self.changed_tx.send(());
    }

    pub async fn set_paused(&self, user: bool, _why: &str) {
        self.user_paused.store(user, Ordering::SeqCst);
        self.apply_pause().await;
    }

    pub async fn set_metered(&self, metered: bool) {
        if self.metered.swap(metered, Ordering::SeqCst) != metered {
            self.apply_pause().await;
        }
    }

    async fn apply_pause(&self) {
        let p = self.user_paused.load(Ordering::SeqCst) || self.metered.load(Ordering::SeqCst);
        self.paused.store(p, Ordering::SeqCst);
        if let Some(m) = self.discovery.mdns() {
            m.set_advertising(!p).await;
        }
        self.changed();
    }

    pub fn is_metered(&self) -> bool {
        self.metered.load(Ordering::SeqCst)
    }

    pub fn health(&self) -> Vec<Health> {
        let l = self.listening.lock().unwrap().clone();
        let mut out = vec![];
        let h = |n: &str, s: &str, d: String| Health {
            name: n.into(),
            state: s.into(),
            detail: d,
        };
        out.push(match l.peer {
            Some(a) => h("peer protocol", "ok", format!("https on {a}")),
            None => h("peer protocol", "error", "not listening".into()),
        });
        out.push(match (&l.mdns, self.cfg.discovery.mdns) {
            (Some(i), _) => h("mdns", "ok", format!("registered as {i}")),
            (None, true) => h("mdns", "error", "could not start".into()),
            (None, false) => h("mdns", "off", "disabled in configuration".into()),
        });
        out.push(match l.mirror {
            Some(a) => h("registry mirror", "ok", format!("http on {a}")),
            None => h("registry mirror", "off", "disabled".into()),
        });
        if self.paused.load(Ordering::SeqCst) {
            out.push(h(
                "sharing",
                "warn",
                if self.is_metered() {
                    "paused: metered connection".into()
                } else {
                    "paused".into()
                },
            ));
        }
        out.extend(crate::doctor::integration_health(&self.cfg));
        out
    }
}

pub struct Node {
    pub core: Arc<Core>,
    pub peer_addr: SocketAddr,
    pub mirror_addr: Option<SocketAddr>,
    pub control_addr: SocketAddr,
    shutdown: watch::Sender<bool>,
    tasks: Vec<JoinHandle<()>>,
}

fn bind_v6_only(port: u16) -> std::io::Result<TcpListener> {
    use socket2::{Domain, Protocol, Socket, Type};
    let s = Socket::new(Domain::IPV6, Type::STREAM, Some(Protocol::TCP))?;
    s.set_only_v6(true)?;
    s.set_reuse_address(true)?;
    s.set_nonblocking(true)?;
    s.bind(&SocketAddr::from((std::net::Ipv6Addr::UNSPECIFIED, port)).into())?;
    s.listen(1024)?;
    TcpListener::from_std(s.into())
}

impl Node {
    pub async fn start(cfg: Config, mode: Mode) -> Result<Node, String> {
        let core = Core::new(cfg, mode)?;
        Node::start_with(core).await
    }

    pub async fn start_with(core: Arc<Core>) -> Result<Node, String> {
        let cfg = &core.cfg;
        let (sd_tx, sd_rx) = watch::channel(false);
        let mut tasks: Vec<JoinHandle<()>> = vec![];
        let tls = TlsAcceptor::from(crate::tls::load_or_create_identity(&core.state_dir)?);

        // control token
        let token_path = core.state_dir.join("control.token");
        crate::util::write_private_file(&token_path, core.token.as_bytes())
            .map_err(|e| format!("{}: {e}", token_path.display()))?;

        // peer listener
        let bind_ip: IpAddr = cfg
            .daemon
            .bind
            .parse()
            .map_err(|_| format!("daemon.bind: invalid address {:?}", cfg.daemon.bind))?;
        let peer_l = TcpListener::bind(SocketAddr::new(bind_ip, cfg.daemon.port))
            .await
            .map_err(|e| format!("cannot listen on {}:{}: {e}", bind_ip, cfg.daemon.port))?;
        let peer_addr = peer_l.local_addr().map_err(|e| e.to_string())?;
        core.peer_port.store(peer_addr.port(), Ordering::SeqCst);
        let hdr = Duration::from_secs(cfg.limits.header_timeout_secs);
        let maxbuf = cfg.limits.max_request_bytes;
        let mut listeners = vec![peer_l];
        if cfg.daemon.ipv6 && peer_addr.port() != 0 {
            match bind_v6_only(peer_addr.port()) {
                Ok(l) => listeners.push(l),
                Err(e) => crate::info!("IPv6 listener not started: {e}"),
            }
        }
        for l in listeners {
            let c = core.clone();
            let t = tls.clone();
            let rx = sd_rx.clone();
            tasks.push(tokio::spawn(async move {
                http::serve(l, Some(t), rx, hdr, maxbuf, move |remote, req| {
                    peer::handle(c.clone(), remote, req)
                })
                .await
            }));
        }

        // mirror listener
        let mut mirror_addr = None;
        if cfg.mirror.enabled {
            let l = TcpListener::bind(&cfg.mirror.listen)
                .await
                .map_err(|e| format!("cannot listen on {}: {e}", cfg.mirror.listen))?;
            mirror_addr = Some(l.local_addr().map_err(|e| e.to_string())?);
            let c = core.clone();
            let rx = sd_rx.clone();
            tasks.push(tokio::spawn(async move {
                http::serve(
                    l,
                    None,
                    rx,
                    hdr,
                    maxbuf.max(32 * 1024),
                    move |remote, req| crate::mirror::handle(c.clone(), remote, req),
                )
                .await
            }));
        }

        // control listener (loopback only)
        let cl = TcpListener::bind(&cfg.control.listen)
            .await
            .map_err(|e| format!("cannot listen on {}: {e}", cfg.control.listen))?;
        let control_addr = cl.local_addr().map_err(|e| e.to_string())?;
        {
            let c = core.clone();
            let rx = sd_rx.clone();
            tasks.push(tokio::spawn(async move {
                http::serve(cl, None, rx, hdr, maxbuf, move |remote, req| {
                    control::handle(c.clone(), remote, req)
                })
                .await
            }));
        }
        {
            let mut l = core.listening.lock().unwrap();
            l.peer = Some(peer_addr);
            l.mirror = mirror_addr;
            l.control = Some(control_addr);
        }

        // mDNS
        if cfg.discovery.mdns {
            let mc = MdnsConfig::real(
                core.instance.clone(),
                peer_addr.port(),
                cfg.discovery.mdns_port,
            );
            match Mdns::start(mc, core.store.clone()).await {
                Ok(m) => {
                    core.discovery.set_mdns(Arc::new(m));
                    core.listening.lock().unwrap().mdns = Some(core.instance.clone());
                }
                Err(e) => crate::info!("mDNS could not start: {e}"),
            }
        }

        // housekeeping: static scan, expiry, metering
        {
            let c = core.clone();
            let mut rx = sd_rx.clone();
            tasks.push(tokio::spawn(async move {
                let mut tick = 0u64;
                loop {
                    if tick % 5 == 0 {
                        let s = c.store.clone();
                        let _ = tokio::task::spawn_blocking(move || s.rescan_static()).await;
                        c.changed();
                    }
                    let gone = c.store.expire();
                    if !gone.is_empty() {
                        c.changed();
                    }
                    tick += 1;
                    tokio::select! {
                        _ = tokio::time::sleep(Duration::from_secs(60)) => {}
                        _ = rx.changed() => return,
                    }
                }
            }));
        }
        if cfg.metering.respect_metered {
            let c = core.clone();
            let mut rx = sd_rx.clone();
            tasks.push(tokio::spawn(async move {
                loop {
                    if let Some(m) = crate::metering::is_metered().await {
                        c.set_metered(m).await;
                    }
                    tokio::select! {
                        _ = tokio::time::sleep(Duration::from_secs(30)) => {}
                        _ = rx.changed() => return,
                    }
                }
            }));
        }
        let _ = now_secs();
        #[cfg(target_os = "linux")]
        if core.mode == Mode::System || std::env::var_os("UBIQUE_DBUS_BUS").is_some() {
            let c = core.clone();
            tasks.push(tokio::spawn(async move {
                if let Err(e) = crate::dbus::serve(c.clone()).await {
                    crate::info!("D-Bus service not started: {e}");
                } else {
                    let _ = c;
                }
            }));
        }
        Ok(Node {
            core,
            peer_addr,
            mirror_addr,
            control_addr,
            shutdown: sd_tx,
            tasks,
        })
    }

    pub async fn shutdown(self) {
        let _ = self.shutdown.send(true);
        if let Some(m) = self.core.discovery.mdns() {
            m.set_advertising(false).await;
            m.stop();
        }
        for t in self.tasks {
            let _ = tokio::time::timeout(Duration::from_secs(2), t).await;
        }
    }
}
