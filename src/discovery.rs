//! Finding peers: mDNS plus a static list, with negative caching and a bad-peer cooldown.

use crate::mdns::Mdns;
use rand::seq::SliceRandom;
use std::collections::HashMap;
use std::net::SocketAddr;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Via {
    Mdns,
    Static,
}

impl Via {
    pub fn as_str(&self) -> &'static str {
        match self {
            Via::Mdns => "mdns",
            Via::Static => "static",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Peer {
    pub addr: SocketAddr,
    pub via: Via,
}

pub struct Discovery {
    static_peers: Vec<String>,
    mdns: Mutex<Option<Arc<Mdns>>>,
    bad: Mutex<HashMap<SocketAddr, Instant>>,
    miss: Mutex<HashMap<(SocketAddr, String), Instant>>,
    neg: Mutex<HashMap<String, Instant>>,
    negative_ttl: Duration,
    peer_cooldown: Duration,
    lookup_timeout: Duration,
}

impl Discovery {
    pub fn new(
        static_peers: Vec<String>,
        negative_ttl: Duration,
        peer_cooldown: Duration,
        lookup_timeout: Duration,
    ) -> Arc<Discovery> {
        Arc::new(Discovery {
            static_peers,
            mdns: Mutex::new(None),
            bad: Mutex::new(HashMap::new()),
            miss: Mutex::new(HashMap::new()),
            neg: Mutex::new(HashMap::new()),
            negative_ttl,
            peer_cooldown,
            lookup_timeout,
        })
    }

    pub fn set_mdns(&self, m: Arc<Mdns>) {
        *self.mdns.lock().unwrap() = Some(m);
    }

    pub fn mdns(&self) -> Option<Arc<Mdns>> {
        self.mdns.lock().unwrap().clone()
    }

    pub fn static_peer_count(&self) -> usize {
        self.static_peers.len()
    }

    async fn static_addrs(&self) -> Vec<SocketAddr> {
        let mut out = vec![];
        for p in &self.static_peers {
            if let Ok(mut it) = tokio::net::lookup_host(p.as_str()).await {
                // one address per name, IPv4 preferred
                let all: Vec<SocketAddr> = it.by_ref().collect();
                if let Some(a) = all.iter().find(|a| a.is_ipv4()).or(all.first()) {
                    out.push(*a);
                }
            }
        }
        out
    }

    /// Candidate peers for `hash`, in the order they should be tried: peers that announced
    /// the hash over mDNS first (random order), then static peers (random order, they may
    /// or may not have it). Peers on cooldown and peers that recently said "no" are left out.
    pub async fn find(&self, hash: &str) -> Vec<Peer> {
        let now = Instant::now();
        {
            let mut neg = self.neg.lock().unwrap();
            neg.retain(|_, t| now.duration_since(*t) < self.negative_ttl);
            if neg.contains_key(hash) {
                return vec![];
            }
        }
        let mut found: Vec<Peer> = vec![];
        if let Some(m) = self.mdns() {
            for a in m.lookup(hash, self.lookup_timeout).await {
                found.push(Peer {
                    addr: a,
                    via: Via::Mdns,
                });
            }
        }
        let mut statics: Vec<Peer> = vec![];
        for a in self.static_addrs().await {
            if !found.iter().any(|p| p.addr == a) {
                statics.push(Peer {
                    addr: a,
                    via: Via::Static,
                });
            }
        }
        {
            let now = Instant::now();
            let mut bad = self.bad.lock().unwrap();
            bad.retain(|_, t| now.duration_since(*t) < self.peer_cooldown);
            let mut miss = self.miss.lock().unwrap();
            miss.retain(|_, t| now.duration_since(*t) < self.negative_ttl);
            let ok = |p: &Peer| {
                !bad.contains_key(&p.addr) && !miss.contains_key(&(p.addr, hash.to_string()))
            };
            found.retain(ok);
            statics.retain(ok);
        }
        let mut rng = rand::rng();
        found.shuffle(&mut rng);
        statics.shuffle(&mut rng);
        found.extend(statics);
        found
    }

    /// The peer failed or served wrong bytes: skip it for a while.
    pub fn penalise(&self, addr: SocketAddr) {
        self.bad.lock().unwrap().insert(addr, Instant::now());
    }

    pub fn is_penalised(&self, addr: SocketAddr) -> bool {
        self.bad
            .lock()
            .unwrap()
            .get(&addr)
            .map(|t| t.elapsed() < self.peer_cooldown)
            .unwrap_or(false)
    }

    /// The peer answered "I do not have it".
    pub fn mark_miss(&self, addr: SocketAddr, hash: &str) {
        self.miss
            .lock()
            .unwrap()
            .insert((addr, hash.to_string()), Instant::now());
    }

    /// No peer could supply `hash`: remember that briefly so repeated requests do not
    /// re-ask the network.
    pub fn mark_nobody(&self, hash: &str) {
        self.neg
            .lock()
            .unwrap()
            .insert(hash.to_string(), Instant::now());
    }

    /// Forget a negative answer (content was published locally, for instance).
    pub fn clear_nobody(&self, hash: &str) {
        self.neg.lock().unwrap().remove(hash);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn disc(peers: Vec<&str>) -> Arc<Discovery> {
        Discovery::new(
            peers.into_iter().map(String::from).collect(),
            Duration::from_millis(300),
            Duration::from_millis(300),
            Duration::from_millis(100),
        )
    }

    #[tokio::test]
    async fn static_peers_cooldown_and_negative_cache() {
        let d = disc(vec!["127.0.0.1:1111", "127.0.0.1:2222"]);
        let h = "a".repeat(64);
        let peers = d.find(&h).await;
        assert_eq!(peers.len(), 2);
        let bad = peers[0].addr;
        d.penalise(bad);
        let peers = d.find(&h).await;
        assert_eq!(peers.len(), 1);
        assert_ne!(peers[0].addr, bad);
        d.mark_miss(peers[0].addr, &h);
        assert!(d.find(&h).await.is_empty());
        // a different hash is unaffected by the per-hash miss but still skips the bad peer
        let other = "b".repeat(64);
        assert_eq!(d.find(&other).await.len(), 1);
        d.mark_nobody(&other);
        assert!(d.find(&other).await.is_empty());
        tokio::time::sleep(Duration::from_millis(350)).await;
        assert_eq!(d.find(&other).await.len(), 2);
    }

    #[tokio::test]
    async fn random_order_covers_all_peers() {
        let d = disc(vec!["127.0.0.1:1", "127.0.0.1:2", "127.0.0.1:3"]);
        let h = "c".repeat(64);
        let mut firsts = std::collections::HashSet::new();
        for _ in 0..60 {
            firsts.insert(d.find(&h).await[0].addr);
        }
        assert_eq!(firsts.len(), 3);
    }
}
