//! Client side of the peer protocol (HTTPS, certificate checks off, hash-verified content).

use crate::discovery::{Discovery, Peer};
use crate::stats::Stats;
use crate::store::{Ingest, ItemMeta, Progress, StoreError};
use bytes::Bytes;
use http_body_util::BodyExt;
use hyper::body::Incoming;
use hyper::{Request, Response, StatusCode};
use hyper_util::rt::TokioIo;
use rustls::pki_types::ServerName;
use std::future::Future;
use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;
use tokio::net::TcpStream;
use tokio::sync::watch;
use tokio_rustls::TlsConnector;

pub const PEER_HEADER: &str = "ubique-peer";

#[derive(Clone)]
pub struct ClientLimits {
    pub connect_timeout: Duration,
    pub stall_timeout: Duration,
}

impl Default for ClientLimits {
    fn default() -> Self {
        ClientLimits {
            connect_timeout: Duration::from_secs(5),
            stall_timeout: Duration::from_secs(30),
        }
    }
}

#[derive(Debug)]
pub enum PeerError {
    /// The peer does not have the item (or will not tell us).
    Miss(u16),
    Failed(String),
}

pub fn user_agent() -> String {
    format!("ubique/{}", env!("CARGO_PKG_VERSION"))
}

/// Send one request to a peer and return the response head with a streaming body.
pub async fn request(
    addr: SocketAddr,
    method: &str,
    path_and_query: &str,
    extra: &[(&str, String)],
    limits: &ClientLimits,
) -> Result<Response<Incoming>, String> {
    let tcp = tokio::time::timeout(limits.connect_timeout, TcpStream::connect(addr))
        .await
        .map_err(|_| "connect timeout".to_string())?
        .map_err(|e| format!("connect: {e}"))?;
    let _ = tcp.set_nodelay(true);
    let connector = TlsConnector::from(crate::tls::peer_client_config());
    let name = ServerName::try_from("localhost").unwrap();
    let tls = tokio::time::timeout(limits.connect_timeout, connector.connect(name, tcp))
        .await
        .map_err(|_| "tls timeout".to_string())?
        .map_err(|e| format!("tls: {e}"))?;
    let (mut sender, conn) = hyper::client::conn::http1::handshake(TokioIo::new(tls))
        .await
        .map_err(|e| format!("handshake: {e}"))?;
    tokio::spawn(async move {
        let _ = conn.await;
    });
    let host = match addr {
        SocketAddr::V4(a) => a.to_string(),
        SocketAddr::V6(a) => format!("[{}]:{}", a.ip(), a.port()),
    };
    let mut b = Request::builder()
        .method(method)
        .uri(path_and_query)
        .header("host", host)
        .header("user-agent", user_agent())
        .header("connection", "close");
    for (k, v) in extra {
        b = b.header(*k, v.as_str());
    }
    let req = b
        .body(http_body_util::Empty::<Bytes>::new())
        .map_err(|e| e.to_string())?;
    tokio::time::timeout(limits.stall_timeout, sender.send_request(req))
        .await
        .map_err(|_| "response timeout".to_string())?
        .map_err(|e| format!("request: {e}"))
}

/// Ask whether a peer has `hash` without downloading it (a one byte range request).
pub async fn probe(addr: SocketAddr, hash: &str, limits: &ClientLimits) -> bool {
    let path = format!("/{hash}?sha256={hash}");
    let extra = [
        ("range", "bytes=0-0".to_string()),
        (PEER_HEADER, "1".to_string()),
    ];
    match request(addr, "GET", &path, &extra, limits).await {
        Ok(r) => matches!(r.status(), StatusCode::OK | StatusCode::PARTIAL_CONTENT),
        Err(_) => false,
    }
}

/// Download `hash` from one peer into `ing`, resuming at the ingest's offset when the
/// peer supports ranges. Does not verify: the caller calls [`Ingest::finish`].
pub async fn download_into(
    peer: SocketAddr,
    name: &str,
    hash: &str,
    ing: &mut Ingest,
    limits: &ClientLimits,
) -> Result<u64, PeerError> {
    let offset = ing.offset();
    let path = format!(
        "/{}?sha256={}",
        percent_encoding::utf8_percent_encode(name, percent_encoding::NON_ALPHANUMERIC),
        hash
    );
    let mut extra = vec![(PEER_HEADER, "1".to_string())];
    if offset > 0 {
        extra.push(("range", format!("bytes={offset}-")));
    }
    let resp = request(peer, "GET", &path, &extra, limits)
        .await
        .map_err(PeerError::Failed)?;
    let status = resp.status();
    match status {
        StatusCode::OK => {
            if offset > 0 {
                ing.restart()
                    .await
                    .map_err(|e| PeerError::Failed(e.to_string()))?;
            }
        }
        StatusCode::PARTIAL_CONTENT => {
            let start = resp
                .headers()
                .get("content-range")
                .and_then(|v| v.to_str().ok())
                .and_then(|v| v.strip_prefix("bytes "))
                .and_then(|v| v.split('-').next())
                .and_then(|v| v.parse::<u64>().ok());
            if start != Some(offset) {
                return Err(PeerError::Failed("peer returned a different range".into()));
            }
        }
        s if s.is_redirection()
            || matches!(
                s,
                StatusCode::NOT_FOUND | StatusCode::FORBIDDEN | StatusCode::LOCKED
            ) =>
        {
            return Err(PeerError::Miss(s.as_u16()));
        }
        s => return Err(PeerError::Failed(format!("peer answered {s}"))),
    }
    let len = resp
        .headers()
        .get("content-length")
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.parse::<u64>().ok());
    let total = len.map(|l| l + ing.offset());
    ing.set_total(total);
    let mut body = resp.into_body();
    let mut got = 0u64;
    loop {
        let frame = tokio::time::timeout(limits.stall_timeout, body.frame())
            .await
            .map_err(|_| PeerError::Failed("peer stalled".into()))?;
        match frame {
            None => break,
            Some(Err(e)) => return Err(PeerError::Failed(format!("read: {e}"))),
            Some(Ok(f)) => {
                if let Ok(d) = f.into_data() {
                    got += d.len() as u64;
                    ing.write(&d).await.map_err(|e| match e {
                        StoreError::TooLarge { .. } => PeerError::Failed("item too large".into()),
                        e => PeerError::Failed(e.to_string()),
                    })?;
                }
            }
        }
    }
    if let Some(t) = total {
        if ing.offset() != t {
            return Err(PeerError::Failed("short body".into()));
        }
    }
    Ok(got)
}

#[derive(Debug)]
pub enum FetchError {
    NoPeers,
    AllFailed(String),
}

impl std::fmt::Display for FetchError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            FetchError::NoPeers => write!(f, "no peer has this content"),
            FetchError::AllFailed(s) => write!(f, "every peer failed: {s}"),
        }
    }
}
impl std::error::Error for FetchError {}

pub struct PeerFetcher {
    pub discovery: Arc<Discovery>,
    pub stats: Arc<Stats>,
    pub limits: ClientLimits,
}

impl PeerFetcher {
    /// Try peers one after another until one delivers content that hashes to `hash`.
    /// `make` creates a fresh [`Ingest`] for each attempt (a partial from a failed attempt
    /// is resumed, a hash mismatch starts over and penalises the peer).
    pub async fn fetch<F, Fut>(
        &self,
        hash: &str,
        name: &str,
        mut make: F,
        progress: Option<watch::Sender<Progress>>,
        on_ok: &(dyn Fn(&ItemMeta) + Sync),
    ) -> Result<(ItemMeta, Peer), FetchError>
    where
        F: FnMut() -> Fut,
        Fut: Future<Output = Result<Ingest, StoreError>>,
    {
        let peers = self.discovery.find(hash).await;
        if peers.is_empty() {
            self.discovery.mark_nobody(hash);
            return Err(FetchError::NoPeers);
        }
        for p in peers
            .iter()
            .filter(|p| p.via == crate::discovery::Via::Mdns)
        {
            self.stats
                .peer_seen(&p.addr.to_string(), p.via.as_str(), 0, 0, false);
        }
        let mut errors = vec![];
        let mut any_non_miss = false;
        for peer in peers {
            let mut ing = match make().await {
                Ok(i) => i,
                Err(e) => return Err(FetchError::AllFailed(e.to_string())),
            };
            if let Some(tx) = &progress {
                ing.set_progress(tx.clone());
            }
            let via = peer.via.as_str();
            match download_into(peer.addr, name, hash, &mut ing, &self.limits).await {
                Ok(got) => match ing
                    .finish_then(|m| {
                        on_ok(m);
                        Stats::add(&self.stats.bytes_from_peers, got);
                        Stats::add(&self.stats.peer_fetches, 1);
                        self.stats
                            .peer_seen(&peer.addr.to_string(), via, got, 0, false);
                        self.stats.transfer(
                            "peer-fetch",
                            hash,
                            &peer.addr.to_string(),
                            got,
                            true,
                            "",
                        );
                    })
                    .await
                {
                    Ok(meta) => return Ok((meta, peer)),
                    Err(StoreError::HashMismatch { actual, .. }) => {
                        any_non_miss = true;
                        Stats::add(&self.stats.hash_mismatches, 1);
                        self.discovery.penalise(peer.addr);
                        self.stats
                            .peer_seen(&peer.addr.to_string(), via, 0, 0, true);
                        self.stats.transfer(
                            "peer-fetch",
                            hash,
                            &peer.addr.to_string(),
                            got,
                            false,
                            "hash mismatch",
                        );
                        errors.push(format!("{}: content hashed to {actual}", peer.addr));
                    }
                    Err(e) => return Err(FetchError::AllFailed(e.to_string())),
                },
                Err(PeerError::Miss(code)) => {
                    drop(ing);
                    self.discovery.mark_miss(peer.addr, hash);
                    errors.push(format!("{}: answered {code}", peer.addr));
                }
                Err(PeerError::Failed(msg)) => {
                    any_non_miss = true;
                    self.discovery.penalise(peer.addr);
                    Stats::add(&self.stats.peer_failures, 1);
                    self.stats
                        .peer_seen(&peer.addr.to_string(), via, 0, 0, true);
                    self.stats
                        .transfer("peer-fetch", hash, &peer.addr.to_string(), 0, false, &msg);
                    ing.keep_partial();
                    errors.push(format!("{}: {msg}", peer.addr));
                }
            }
        }
        if !any_non_miss {
            self.discovery.mark_nobody(hash);
        }
        Err(FetchError::AllFailed(errors.join("; ")))
    }
}
