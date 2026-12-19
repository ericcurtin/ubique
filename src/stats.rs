//! Counters and recent activity, shown on the status page and in /metrics.

use crate::util::now_secs;
use serde::Serialize;
use std::collections::{HashMap, VecDeque};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Mutex;

#[derive(Debug, Clone, Serialize)]
pub struct Transfer {
    pub time: i64,
    /// "upload", "peer-fetch", "upstream-fetch" or "local-hit"
    pub kind: String,
    pub hash: String,
    pub peer: String,
    pub bytes: u64,
    pub ok: bool,
    pub note: String,
}

#[derive(Debug, Clone, Serialize)]
pub struct PeerSeen {
    pub addr: String,
    pub via: String,
    pub first_seen: i64,
    pub last_seen: i64,
    pub bytes_from: u64,
    pub bytes_to: u64,
    pub failures: u64,
}

#[derive(Default)]
pub struct Stats {
    pub bytes_served: AtomicU64,
    pub bytes_from_peers: AtomicU64,
    pub bytes_from_upstream: AtomicU64,
    pub uploads: AtomicU64,
    pub uploads_active: AtomicU64,
    pub peer_fetches: AtomicU64,
    pub peer_failures: AtomicU64,
    pub hash_mismatches: AtomicU64,
    pub mirror_requests: AtomicU64,
    pub mirror_local_hits: AtomicU64,
    pub mirror_peer_hits: AtomicU64,
    pub mirror_upstream_fetches: AtomicU64,
    pub mirror_declined: AtomicU64,
    transfers: Mutex<VecDeque<Transfer>>,
    peers: Mutex<HashMap<String, PeerSeen>>,
}

impl Stats {
    pub fn add(c: &AtomicU64, n: u64) {
        c.fetch_add(n, Ordering::Relaxed);
    }

    pub fn get(c: &AtomicU64) -> u64 {
        c.load(Ordering::Relaxed)
    }

    pub fn record(&self, t: Transfer) {
        let mut g = self.transfers.lock().unwrap();
        if g.len() >= 100 {
            g.pop_front();
        }
        g.push_back(t);
    }

    pub fn transfer(&self, kind: &str, hash: &str, peer: &str, bytes: u64, ok: bool, note: &str) {
        self.record(Transfer {
            time: now_secs(),
            kind: kind.into(),
            hash: hash.into(),
            peer: peer.into(),
            bytes,
            ok,
            note: note.into(),
        });
    }

    pub fn recent(&self) -> Vec<Transfer> {
        self.transfers
            .lock()
            .unwrap()
            .iter()
            .rev()
            .cloned()
            .collect()
    }

    pub fn peer_seen(&self, addr: &str, via: &str, bytes_from: u64, bytes_to: u64, failed: bool) {
        let now = now_secs();
        let mut g = self.peers.lock().unwrap();
        let p = g.entry(addr.to_string()).or_insert_with(|| PeerSeen {
            addr: addr.to_string(),
            via: via.to_string(),
            first_seen: now,
            last_seen: now,
            bytes_from: 0,
            bytes_to: 0,
            failures: 0,
        });
        p.last_seen = now;
        p.bytes_from += bytes_from;
        p.bytes_to += bytes_to;
        if failed {
            p.failures += 1;
        }
    }

    pub fn peers(&self) -> Vec<PeerSeen> {
        let mut v: Vec<PeerSeen> = self.peers.lock().unwrap().values().cloned().collect();
        v.sort_by_key(|p| std::cmp::Reverse(p.last_seen));
        v
    }
}
