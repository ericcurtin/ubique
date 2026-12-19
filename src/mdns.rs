//! Multicast DNS service discovery in pure Rust.
//!
//! The daemon registers one service instance of type `_cache._tcp` and answers per-hash
//! subtype queries (`_<60 hex>._sub._cache._tcp.local`) on demand from the store index,
//! so the periodic traffic does not depend on how many items are held. The socket is bound
//! with address reuse so it coexists with a system responder (Avahi, mDNSResponder,
//! the Windows DNS client) on UDP 5353.

use crate::dns::*;
use crate::util::hash_prefix60;
use socket2::{Domain, Protocol, SockRef, Socket, Type};
use std::collections::HashMap;
use std::io;
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tokio::net::UdpSocket;
use tokio::sync::Notify;

pub const MDNS_GROUP_V4: Ipv4Addr = Ipv4Addr::new(224, 0, 0, 251);
const RECORD_TTL: u32 = 120;

/// What the responder needs to know about the local content.
pub trait HashIndex: Send + Sync {
    /// True when something shareable has a hash starting with `prefix`.
    fn has_prefix(&self, prefix: &str) -> bool;
}

impl HashIndex for crate::store::Store {
    fn has_prefix(&self, prefix: &str) -> bool {
        self.has_shareable_prefix(prefix)
    }
}

#[derive(Clone, Debug)]
pub struct MdnsConfig {
    /// Local address to bind (0.0.0.0:5353 for real use).
    pub bind: SocketAddr,
    /// Multicast group and port.
    pub group: SocketAddr,
    /// False in tests: queries go to unicast `targets` and answers are unicast back.
    pub multicast: bool,
    /// Service instance name, for example "Ubique-1A2B".
    pub instance: String,
    /// Port advertised in the SRV record.
    pub service_port: u16,
    pub announce_interval: Duration,
    /// Test mode: the IPv4 addresses to advertise.
    pub fixed_addrs: Vec<Ipv4Addr>,
    /// Start out answering and announcing (false for query-only use such as `ubique fetch`).
    pub advertise: bool,
}

impl MdnsConfig {
    pub fn real(instance: String, service_port: u16, mdns_port: u16) -> Self {
        MdnsConfig {
            bind: SocketAddr::from(([0, 0, 0, 0], mdns_port)),
            group: SocketAddr::from((MDNS_GROUP_V4, mdns_port)),
            multicast: true,
            instance,
            service_port,
            announce_interval: Duration::from_secs(90),
            fixed_addrs: vec![],
            advertise: true,
        }
    }
}

#[derive(Clone, Copy, Debug)]
struct Iface {
    ip: Ipv4Addr,
    mask: Ipv4Addr,
}

#[derive(Default)]
struct Cache {
    ptrs: HashMap<String, Vec<(String, Instant)>>,
    srv: HashMap<String, (String, u16, Instant)>,
    addrs: HashMap<String, Vec<(IpAddr, Instant)>>,
}

struct Inner {
    cfg: MdnsConfig,
    sock: UdpSocket,
    index: Arc<dyn HashIndex>,
    advertising: AtomicBool,
    stopped: AtomicBool,
    sent_bytes: AtomicU64,
    sent_packets: AtomicU64,
    cache: Mutex<Cache>,
    notify: Notify,
    send_lock: tokio::sync::Mutex<()>,
    targets: Mutex<Vec<SocketAddr>>,
    ifaces: Mutex<Vec<Iface>>,
    instance_fqdn: String,
    host_fqdn: String,
}

pub struct Mdns {
    inner: Arc<Inner>,
}

fn make_socket(bind: SocketAddr) -> io::Result<std::net::UdpSocket> {
    let s = Socket::new(Domain::for_address(bind), Type::DGRAM, Some(Protocol::UDP))?;
    s.set_reuse_address(true)?;
    #[cfg(all(
        unix,
        not(any(target_os = "solaris", target_os = "illumos", target_os = "cygwin"))
    ))]
    s.set_reuse_port(true)?;
    s.set_nonblocking(true)?;
    s.bind(&bind.into())?;
    Ok(s.into())
}

fn local_ifaces(cfg: &MdnsConfig) -> Vec<Iface> {
    if !cfg.multicast {
        return cfg
            .fixed_addrs
            .iter()
            .map(|ip| Iface {
                ip: *ip,
                mask: Ipv4Addr::new(255, 0, 0, 0),
            })
            .collect();
    }
    let mut out = vec![];
    if let Ok(list) = if_addrs::get_if_addrs() {
        for i in list {
            if let if_addrs::IfAddr::V4(v4) = i.addr {
                if !v4.ip.is_loopback() && !v4.ip.is_link_local() {
                    out.push(Iface {
                        ip: v4.ip,
                        mask: v4.netmask,
                    });
                }
            }
        }
    }
    out
}

fn same_subnet(i: &Iface, other: Ipv4Addr) -> bool {
    let m = u32::from(i.mask);
    (u32::from(i.ip) & m) == (u32::from(other) & m)
}

pub fn subtype_name(hash: &str) -> String {
    format!("_{}._sub._cache._tcp.local", hash_prefix60(hash))
}

impl Mdns {
    pub async fn start(cfg: MdnsConfig, index: Arc<dyn HashIndex>) -> io::Result<Mdns> {
        let std_sock = make_socket(cfg.bind)?;
        let sock = UdpSocket::from_std(std_sock)?;
        if cfg.multicast {
            let _ = sock.set_multicast_loop_v4(true);
            let _ = SockRef::from(&sock).set_multicast_ttl_v4(255);
        }
        let ifaces = local_ifaces(&cfg);
        if cfg.multicast {
            if let IpAddr::V4(g) = cfg.group.ip() {
                for i in &ifaces {
                    let _ = sock.join_multicast_v4(g, i.ip);
                }
            }
        }
        let host_label = cfg.instance.to_ascii_lowercase();
        let advertise = cfg.advertise;
        let inner = Arc::new(Inner {
            instance_fqdn: format!("{}._cache._tcp.local", cfg.instance),
            host_fqdn: format!("{host_label}.local"),
            cfg,
            sock,
            index,
            advertising: AtomicBool::new(advertise),
            stopped: AtomicBool::new(false),
            sent_bytes: AtomicU64::new(0),
            sent_packets: AtomicU64::new(0),
            cache: Mutex::new(Cache::default()),
            notify: Notify::new(),
            send_lock: tokio::sync::Mutex::new(()),
            targets: Mutex::new(vec![]),
            ifaces: Mutex::new(ifaces),
        });
        let a = inner.clone();
        tokio::spawn(async move { a.recv_loop().await });
        let a = inner.clone();
        tokio::spawn(async move { a.announce_loop().await });
        let a = inner.clone();
        tokio::spawn(async move { a.iface_loop().await });
        Ok(Mdns { inner })
    }

    pub fn local_addr(&self) -> io::Result<SocketAddr> {
        self.inner.sock.local_addr()
    }

    /// Test mode: where unicast queries are sent.
    pub fn add_target(&self, addr: SocketAddr) {
        self.inner.targets.lock().unwrap().push(addr);
    }

    pub fn sent_bytes(&self) -> u64 {
        self.inner.sent_bytes.load(Ordering::Relaxed)
    }

    pub fn sent_packets(&self) -> u64 {
        self.inner.sent_packets.load(Ordering::Relaxed)
    }

    /// Start or stop answering and announcing (metered connection, "ubique pause").
    pub async fn set_advertising(&self, on: bool) {
        let was = self.inner.advertising.swap(on, Ordering::SeqCst);
        if was && !on {
            self.inner.send_announcement(0).await;
        } else if !was && on {
            self.inner.send_announcement(RECORD_TTL).await;
        }
    }

    pub fn stop(&self) {
        self.inner.stopped.store(true, Ordering::SeqCst);
    }

    /// Find peers holding `hash`. Returns as soon as there is an answer (after a short
    /// grace period for more), or at `timeout`.
    pub async fn lookup(&self, hash: &str, timeout: Duration) -> Vec<SocketAddr> {
        let inner = &self.inner;
        let sub = subtype_name(hash);
        let start = Instant::now();
        let deadline = start + timeout;
        let mut next_query = start;
        let mut interval = Duration::from_millis(400);
        let mut first_found: Option<Instant> = None;
        loop {
            let now = Instant::now();
            if now >= deadline {
                break;
            }
            if now >= next_query {
                let mut qs = vec![(sub.clone(), TYPE_PTR)];
                qs.extend(inner.followups(&sub));
                inner.send_query(qs).await;
                next_query = now + interval;
                interval *= 2;
            }
            let found = inner.resolve(&sub);
            if !found.is_empty() {
                let t = *first_found.get_or_insert(now);
                if now.duration_since(t) >= Duration::from_millis(150) {
                    return found;
                }
            }
            let _ = tokio::time::timeout(Duration::from_millis(25), inner.notify.notified()).await;
        }
        inner.resolve(&sub)
    }
}

impl Inner {
    fn is_self(&self, addr: IpAddr, port: u16) -> bool {
        if port != self.cfg.service_port {
            return false;
        }
        match addr {
            IpAddr::V4(a) => self.ifaces.lock().unwrap().iter().any(|i| i.ip == a),
            _ => false,
        }
    }

    fn own_records(&self, iface_ip: Option<Ipv4Addr>, ttl: u32) -> Vec<Record> {
        let mut out = vec![
            Record {
                name: self.instance_fqdn.clone(),
                cache_flush: true,
                ttl,
                data: RData::Srv {
                    priority: 0,
                    weight: 0,
                    port: self.cfg.service_port,
                    target: self.host_fqdn.clone(),
                },
            },
            Record {
                name: self.instance_fqdn.clone(),
                cache_flush: true,
                ttl,
                data: RData::Txt(vec![]),
            },
        ];
        let ifs = self.ifaces.lock().unwrap().clone();
        for i in ifs {
            if iface_ip.is_none() || iface_ip == Some(i.ip) {
                out.push(Record {
                    name: self.host_fqdn.clone(),
                    cache_flush: true,
                    ttl,
                    data: RData::A(i.ip),
                });
            }
        }
        out
    }

    /// Build the answer to a query, or None when there is nothing to say.
    fn build_response(&self, q: &Message, iface_ip: Option<Ipv4Addr>) -> Option<Message> {
        let mut answers = vec![];
        let mut additionals = vec![];
        let mut need_own = false;
        for question in &q.questions {
            let name = question.name.to_ascii_lowercase();
            let wants = |t: u16| question.qtype == t || question.qtype == TYPE_ANY;
            let ptr_answer = Record {
                name: question.name.clone(),
                cache_flush: false,
                ttl: RECORD_TTL,
                data: RData::Ptr(self.instance_fqdn.clone()),
            };
            let known = q.answers.iter().any(|a| {
                a.name.eq_ignore_ascii_case(&question.name)
                    && a.ttl >= RECORD_TTL / 2
                    && matches!(&a.data, RData::Ptr(t) if t.eq_ignore_ascii_case(&self.instance_fqdn))
            });
            if name == "_cache._tcp.local" && wants(TYPE_PTR) {
                if !known {
                    answers.push(ptr_answer);
                    need_own = true;
                }
            } else if let Some(label) = name.strip_suffix("._sub._cache._tcp.local") {
                if wants(TYPE_PTR) && !known {
                    if let Some(prefix) = label.strip_prefix('_') {
                        if prefix.len() == 60 && self.index.has_prefix(prefix) {
                            answers.push(ptr_answer);
                            need_own = true;
                        }
                    }
                }
            } else if name == self.instance_fqdn.to_ascii_lowercase() {
                for r in self.own_records(iface_ip, RECORD_TTL) {
                    if r.name.eq_ignore_ascii_case(&self.instance_fqdn)
                        && (wants(r.rtype()) || question.qtype == TYPE_ANY)
                    {
                        answers.push(r);
                    }
                }
                if !answers.is_empty() {
                    need_own = true;
                }
            } else if name == self.host_fqdn.to_ascii_lowercase() && wants(TYPE_A) {
                for r in self.own_records(iface_ip, RECORD_TTL) {
                    if r.name.eq_ignore_ascii_case(&self.host_fqdn) {
                        answers.push(r);
                    }
                }
            }
        }
        if answers.is_empty() {
            return None;
        }
        if need_own {
            for r in self.own_records(iface_ip, RECORD_TTL) {
                if !answers.contains(&r) {
                    additionals.push(r);
                }
            }
        }
        Some(Message {
            id: 0,
            flags: FLAG_RESPONSE | FLAG_AUTHORITATIVE,
            questions: vec![],
            answers,
            authorities: vec![],
            additionals,
        })
    }

    fn iface_for(&self, src: Ipv4Addr) -> Option<Iface> {
        self.ifaces
            .lock()
            .unwrap()
            .iter()
            .find(|i| same_subnet(i, src))
            .copied()
    }

    async fn recv_loop(self: Arc<Self>) {
        let mut buf = vec![0u8; 9000];
        while !self.stopped.load(Ordering::SeqCst) {
            let (n, src) = match self.sock.recv_from(&mut buf).await {
                Ok(x) => x,
                Err(_) => {
                    tokio::time::sleep(Duration::from_millis(100)).await;
                    continue;
                }
            };
            let Ok(msg) = Message::parse(&buf[..n]) else {
                continue;
            };
            if msg.is_response() {
                self.absorb(&msg);
            } else if self.advertising.load(Ordering::SeqCst) {
                let iface = match src.ip() {
                    IpAddr::V4(a) => self.iface_for(a),
                    _ => None,
                };
                let Some(mut resp) = self.build_response(&msg, iface.map(|i| i.ip)) else {
                    continue;
                };
                let legacy = src.port() != self.cfg.group.port();
                let unicast =
                    !self.cfg.multicast || legacy || msg.questions.iter().any(|q| q.unicast);
                if legacy {
                    resp.id = msg.id;
                    resp.questions = msg.questions.clone();
                    for a in resp.answers.iter_mut() {
                        a.cache_flush = false;
                    }
                }
                let bytes = resp.encode();
                if unicast {
                    self.send_raw(&bytes, src, None).await;
                } else {
                    self.send_multicast(&bytes, iface).await;
                }
            }
        }
    }

    fn absorb(&self, msg: &Message) {
        let now = Instant::now();
        let mut c = self.cache.lock().unwrap();
        for r in msg.answers.iter().chain(&msg.additionals) {
            let exp = now + Duration::from_secs(r.ttl.min(3600) as u64);
            let key = r.name.to_ascii_lowercase();
            match &r.data {
                RData::Ptr(inst) => {
                    let v = c.ptrs.entry(key).or_default();
                    v.retain(|(n, _)| !n.eq_ignore_ascii_case(inst));
                    if r.ttl > 0 {
                        v.push((inst.clone(), exp));
                    }
                }
                RData::Srv { port, target, .. } => {
                    if r.ttl > 0 {
                        c.srv.insert(key, (target.to_ascii_lowercase(), *port, exp));
                    } else {
                        c.srv.remove(&key);
                    }
                }
                RData::A(a) => {
                    let v = c.addrs.entry(key).or_default();
                    v.retain(|(x, _)| *x != IpAddr::V4(*a));
                    if r.ttl > 0 {
                        v.push((IpAddr::V4(*a), exp));
                    }
                }
                RData::Aaaa(a) => {
                    let v = c.addrs.entry(key).or_default();
                    v.retain(|(x, _)| *x != IpAddr::V6(*a));
                    if r.ttl > 0 && !(a.segments()[0] & 0xffc0 == 0xfe80) {
                        v.push((IpAddr::V6(*a), exp));
                    }
                }
                _ => {}
            }
        }
        drop(c);
        self.notify.notify_waiters();
    }

    /// Peers currently known to hold the subtype, resolved to addresses.
    fn resolve(&self, sub: &str) -> Vec<SocketAddr> {
        let now = Instant::now();
        let c = self.cache.lock().unwrap();
        let mut out: Vec<SocketAddr> = vec![];
        if let Some(insts) = c.ptrs.get(&sub.to_ascii_lowercase()) {
            for (inst, exp) in insts {
                if *exp < now || inst.eq_ignore_ascii_case(&self.instance_fqdn) {
                    continue;
                }
                let Some((target, port, sexp)) = c.srv.get(&inst.to_ascii_lowercase()) else {
                    continue;
                };
                if *sexp < now {
                    continue;
                }
                if let Some(addrs) = c.addrs.get(target) {
                    // prefer IPv4: it is what the upstream daemon registers by default
                    let mut sorted: Vec<&(IpAddr, Instant)> =
                        addrs.iter().filter(|(_, e)| *e >= now).collect();
                    sorted.sort_by_key(|(a, _)| a.is_ipv6());
                    for (a, _) in sorted.into_iter().take(1) {
                        let sa = SocketAddr::new(*a, *port);
                        if !self.is_self(*a, *port) && !out.contains(&sa) {
                            out.push(sa);
                        }
                    }
                }
            }
        }
        out
    }

    /// Queries for records still missing after a PTR answer arrived.
    fn followups(&self, sub: &str) -> Vec<(String, u16)> {
        let now = Instant::now();
        let c = self.cache.lock().unwrap();
        let mut out = vec![];
        if let Some(insts) = c.ptrs.get(&sub.to_ascii_lowercase()) {
            for (inst, exp) in insts {
                if *exp < now || inst.eq_ignore_ascii_case(&self.instance_fqdn) {
                    continue;
                }
                match c.srv.get(&inst.to_ascii_lowercase()) {
                    None => out.push((inst.clone(), TYPE_SRV)),
                    Some((target, _, _)) => {
                        if c.addrs.get(target).map(|a| a.is_empty()).unwrap_or(true) {
                            out.push((target.clone(), TYPE_A));
                        }
                    }
                }
            }
        }
        out
    }

    async fn send_query(&self, qs: Vec<(String, u16)>) {
        let msg = Message::query(
            qs.into_iter()
                .map(|(name, qtype)| Question {
                    name,
                    qtype,
                    unicast: false,
                })
                .collect(),
        );
        let bytes = msg.encode();
        if self.cfg.multicast {
            self.send_multicast(&bytes, None).await;
        } else {
            let targets = self.targets.lock().unwrap().clone();
            for t in targets {
                self.send_raw(&bytes, t, None).await;
            }
        }
    }

    async fn send_announcement(&self, ttl: u32) {
        if !self.advertising.load(Ordering::SeqCst) && ttl > 0 {
            return;
        }
        let ifs = self.ifaces.lock().unwrap().clone();
        let one = |iface: Option<Iface>| {
            let msg = Message {
                id: 0,
                flags: FLAG_RESPONSE | FLAG_AUTHORITATIVE,
                questions: vec![],
                answers: vec![Record {
                    name: "_cache._tcp.local".into(),
                    cache_flush: false,
                    ttl,
                    data: RData::Ptr(self.instance_fqdn.clone()),
                }],
                authorities: vec![],
                additionals: self.own_records(iface.map(|i| i.ip), ttl),
            };
            msg.encode()
        };
        if self.cfg.multicast {
            if ifs.is_empty() {
                self.send_multicast(&one(None), None).await;
            }
            for i in ifs {
                self.send_multicast(&one(Some(i)), Some(i)).await;
            }
        } else {
            let bytes = one(None);
            let targets = self.targets.lock().unwrap().clone();
            for t in targets {
                self.send_raw(&bytes, t, None).await;
            }
        }
    }

    async fn send_multicast(&self, bytes: &[u8], iface: Option<Iface>) {
        let ifs: Vec<Iface> = match iface {
            Some(i) => vec![i],
            None => self.ifaces.lock().unwrap().clone(),
        };
        if ifs.is_empty() {
            self.send_raw(bytes, self.cfg.group, None).await;
        }
        for i in ifs {
            self.send_raw(bytes, self.cfg.group, Some(i.ip)).await;
        }
    }

    async fn send_raw(&self, bytes: &[u8], dest: SocketAddr, via: Option<Ipv4Addr>) {
        let _g = self.send_lock.lock().await;
        if let Some(ip) = via {
            let _ = SockRef::from(&self.sock).set_multicast_if_v4(&ip);
        }
        if self.sock.send_to(bytes, dest).await.is_ok() {
            self.sent_bytes
                .fetch_add(bytes.len() as u64, Ordering::Relaxed);
            self.sent_packets.fetch_add(1, Ordering::Relaxed);
        }
    }

    async fn announce_loop(self: Arc<Self>) {
        tokio::time::sleep(Duration::from_millis(200)).await;
        self.send_announcement(RECORD_TTL).await;
        tokio::time::sleep(Duration::from_secs(1).min(self.cfg.announce_interval)).await;
        self.send_announcement(RECORD_TTL).await;
        while !self.stopped.load(Ordering::SeqCst) {
            tokio::time::sleep(self.cfg.announce_interval).await;
            self.send_announcement(RECORD_TTL).await;
        }
    }

    async fn iface_loop(self: Arc<Self>) {
        if !self.cfg.multicast {
            return;
        }
        while !self.stopped.load(Ordering::SeqCst) {
            tokio::time::sleep(Duration::from_secs(30)).await;
            let now = local_ifaces(&self.cfg);
            if let IpAddr::V4(g) = self.cfg.group.ip() {
                for i in &now {
                    let _ = self.sock.join_multicast_v4(g, i.ip);
                }
            }
            *self.ifaces.lock().unwrap() = now;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    struct FixedIndex(Vec<String>);
    impl HashIndex for FixedIndex {
        fn has_prefix(&self, p: &str) -> bool {
            self.0.iter().any(|h| h.starts_with(p))
        }
    }

    fn test_cfg(instance: &str, port: u16) -> MdnsConfig {
        MdnsConfig {
            bind: "127.0.0.1:0".parse().unwrap(),
            group: "127.0.0.1:9".parse().unwrap(),
            multicast: false,
            instance: instance.into(),
            service_port: port,
            announce_interval: Duration::from_secs(3600),
            fixed_addrs: vec![Ipv4Addr::LOCALHOST],
            advertise: true,
        }
    }

    #[tokio::test]
    async fn subtype_lookup_between_two_responders() {
        let hash = crate::util::sha256_hex(b"findable");
        let a = Mdns::start(
            test_cfg("Ubique-AAAA", 27500),
            Arc::new(FixedIndex(vec![hash.clone()])),
        )
        .await
        .unwrap();
        let b = Mdns::start(test_cfg("Ubique-BBBB", 27600), Arc::new(FixedIndex(vec![])))
            .await
            .unwrap();
        b.add_target(a.local_addr().unwrap());
        a.add_target(b.local_addr().unwrap());
        let found = b.lookup(&hash, Duration::from_secs(2)).await;
        assert_eq!(
            found,
            vec!["127.0.0.1:27500".parse::<SocketAddr>().unwrap()]
        );
        // a hash nobody has
        let other = crate::util::sha256_hex(b"absent");
        let none = b.lookup(&other, Duration::from_millis(700)).await;
        assert!(none.is_empty());
        // while paused, nothing is answered
        a.set_advertising(false).await;
        let c = Mdns::start(test_cfg("Ubique-CCCC", 27700), Arc::new(FixedIndex(vec![])))
            .await
            .unwrap();
        c.add_target(a.local_addr().unwrap());
        assert!(c.lookup(&hash, Duration::from_millis(700)).await.is_empty());
        a.stop();
        b.stop();
        c.stop();
    }

    #[tokio::test]
    async fn own_instance_is_ignored() {
        let hash = crate::util::sha256_hex(b"mine");
        let a = Mdns::start(
            test_cfg("Ubique-SELF", 27500),
            Arc::new(FixedIndex(vec![hash.clone()])),
        )
        .await
        .unwrap();
        a.add_target(a.local_addr().unwrap());
        assert!(a.lookup(&hash, Duration::from_millis(600)).await.is_empty());
        a.stop();
    }
}
