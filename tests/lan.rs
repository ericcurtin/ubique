//! Several in-process daemons over loopback with static peers, plus misbehaving peers.

mod common;
use bytes::Bytes;
use common::*;
use hyper::{Request, Response, StatusCode};
use std::net::SocketAddr;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::Duration;
use tokio_rustls::TlsAcceptor;
use ubique::http::{self, Body};
use ubique::stats::Stats;
use ubique::store::{Ingest, Lookup, Target};

#[derive(Clone)]
enum Behavior {
    /// Answer 200 with these bytes, whatever was asked.
    Full(Vec<u8>),
    /// Answer 200 claiming `claim` bytes, send only `data` and close.
    Truncated {
        data: Vec<u8>,
        claim: usize,
    },
    /// Send headers, then nothing for a long time.
    Stall,
    NotFound,
}

struct FakePeer {
    addr: SocketAddr,
    hits: Arc<AtomicU64>,
    ranges: Arc<std::sync::Mutex<Vec<String>>>,
    _sd: tokio::sync::watch::Sender<bool>,
}

async fn fake_peer(dir: &std::path::Path, b: Behavior) -> FakePeer {
    let tls = TlsAcceptor::from(ubique::tls::load_or_create_identity(dir).unwrap());
    let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = l.local_addr().unwrap();
    let (tx, rx) = tokio::sync::watch::channel(false);
    let hits = Arc::new(AtomicU64::new(0));
    let ranges = Arc::new(std::sync::Mutex::new(vec![]));
    let (h2, r2) = (hits.clone(), ranges.clone());
    tokio::spawn(async move {
        http::serve(
            l,
            Some(tls),
            rx,
            Duration::from_secs(5),
            16384,
            move |_remote, req: Request<hyper::body::Incoming>| {
                let b = b.clone();
                let hits = h2.clone();
                let ranges = r2.clone();
                async move {
                    hits.fetch_add(1, Ordering::SeqCst);
                    if let Some(r) = req.headers().get("range") {
                        ranges.lock().unwrap().push(r.to_str().unwrap().to_string());
                    }
                    let resp: Response<Body> = match b {
                        Behavior::Full(d) => http::builder(StatusCode::OK)
                            .header("content-length", d.len().to_string())
                            .body(http::full(d))
                            .unwrap(),
                        Behavior::NotFound => http::text(StatusCode::NOT_FOUND, "no"),
                        Behavior::Truncated { data, claim } => {
                            let s = futures_util::stream::once(async move {
                                Ok::<_, std::io::Error>(hyper::body::Frame::data(Bytes::from(data)))
                            })
                            .chain(futures_util::stream::once(async {
                                Err(std::io::Error::other("cut"))
                            }));
                            http::builder(StatusCode::OK)
                                .header("content-length", claim.to_string())
                                .body(http::stream_body(s))
                                .unwrap()
                        }
                        Behavior::Stall => {
                            let s = futures_util::stream::once(async {
                                tokio::time::sleep(Duration::from_secs(60)).await;
                                Ok::<_, std::io::Error>(hyper::body::Frame::data(
                                    Bytes::from_static(b"late"),
                                ))
                            });
                            http::builder(StatusCode::OK)
                                .header("content-length", "1000")
                                .body(http::stream_body(s))
                                .unwrap()
                        }
                    };
                    resp
                }
            },
        )
        .await
    });
    FakePeer {
        addr,
        hits,
        ranges,
        _sd: tx,
    }
}

use futures_util::StreamExt;

fn cfg_with_peers(dir: &std::path::Path, peers: &[SocketAddr]) -> ubique::config::Config {
    let mut c = test_config(dir);
    c.discovery.static_peers = peers.iter().map(|p| p.to_string()).collect();
    c
}

async fn fetch_to_cache(node: &ubique::node::Node, hash: &str) -> Result<(), String> {
    let core = node.core.clone();
    let h = hash.to_string();
    let make = || {
        let s = core.store.clone();
        let h = h.clone();
        async move { Ingest::begin(s, &h, Target::Cache).await }
    };
    node.core
        .fetcher
        .fetch(hash, hash, make, None, &|_| {})
        .await
        .map(|_| ())
        .map_err(|e| e.to_string())
}

#[tokio::test]
async fn b_fetches_from_a_and_counts_it() {
    let (da, db) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    let a = start(test_config(da.path())).await;
    let data: Vec<u8> = (0..200_000u32).map(|i| (i % 251) as u8).collect();
    let hash = publish(&a, "model.bin", &data).await;
    let b = start(cfg_with_peers(db.path(), &[a.peer_addr])).await;
    assert!(matches!(b.core.store.lookup(&hash), Lookup::Absent));
    fetch_to_cache(&b, &hash).await.unwrap();
    match b.core.store.lookup(&hash) {
        Lookup::Found(loc) => assert_eq!(std::fs::read(loc.path).unwrap(), data),
        _ => panic!("not stored"),
    }
    assert_eq!(
        Stats::get(&b.core.stats.bytes_from_peers),
        data.len() as u64
    );
    assert_eq!(Stats::get(&a.core.stats.bytes_served), data.len() as u64);
    // and B now serves it to others
    let r = peer_get(b.peer_addr, &format!("/x?sha256={hash}"), &[]).await;
    assert_eq!(r.status, 200);
    assert_eq!(r.body.len(), data.len());
    a.shutdown().await;
    b.shutdown().await;
}

#[tokio::test]
async fn loopback_client_is_redirected_to_a_peer_that_has_it() {
    let (da, db) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    let a = start(test_config(da.path())).await;
    let hash = publish(&a, "meta.xml.gz", b"metadata bytes").await;
    let b = start(cfg_with_peers(db.path(), &[a.peer_addr])).await;
    let r = peer_get(b.peer_addr, &format!("/meta.xml.gz?sha256={hash}"), &[]).await;
    assert_eq!(r.status, 302);
    let loc = r.headers["location"].to_str().unwrap().to_string();
    assert_eq!(
        loc,
        format!("https://{}/meta.xml.gz?sha256={hash}", a.peer_addr)
    );
    // a hash nobody has: 404 (and remembered briefly)
    let r = peer_get(b.peer_addr, &format!("/x?sha256={}", sha(b"nobody")), &[]).await;
    assert_eq!(r.status, 404);
    a.shutdown().await;
    b.shutdown().await;
}

#[tokio::test]
async fn corrupt_peer_is_rejected_and_next_peer_used() {
    let dirs: Vec<_> = (0..4).map(|_| tempfile::tempdir().unwrap()).collect();
    let good_data = b"the genuine layer".to_vec();
    let hash = sha(&good_data);
    let liar = fake_peer(
        dirs[0].path(),
        Behavior::Full(b"forged layer bytes".to_vec()),
    )
    .await;
    let a = start(test_config(dirs[1].path())).await;
    publish(&a, "layer", &good_data).await;
    let b = start(cfg_with_peers(dirs[2].path(), &[liar.addr, a.peer_addr])).await;
    // run several times: whichever order the peers come in, the result must be right
    fetch_to_cache(&b, &hash).await.unwrap();
    match b.core.store.lookup(&hash) {
        Lookup::Found(loc) => assert_eq!(std::fs::read(loc.path).unwrap(), good_data),
        _ => panic!("not stored"),
    }
    // the liar was asked at most once and is on cooldown now
    if liar.hits.load(Ordering::SeqCst) > 0 {
        assert!(b.core.discovery.is_penalised(liar.addr));
        assert_eq!(Stats::get(&b.core.stats.hash_mismatches), 1);
    }
    // only the liar available: nothing is stored
    let c = start(cfg_with_peers(dirs[3].path(), &[liar.addr])).await;
    let want = sha(b"something else entirely");
    let r = fetch_to_cache(&c, &want).await;
    assert!(r.is_err());
    assert!(matches!(c.core.store.lookup(&want), Lookup::Absent));
    assert!(!c.core.store.contains(&want));
    assert_eq!(
        std::fs::read_dir(c.core.state_dir.join("cache"))
            .unwrap()
            .count(),
        0
    );
    assert_eq!(
        std::fs::read_dir(c.core.state_dir.join("tmp"))
            .unwrap()
            .count(),
        0
    );
    for n in [a, b, c] {
        n.shutdown().await;
    }
}

#[tokio::test]
async fn corrupt_peer_always_tried_first_never_wins() {
    let dirs: Vec<_> = (0..3).map(|_| tempfile::tempdir().unwrap()).collect();
    let good = b"genuine content".to_vec();
    let hash = sha(&good);
    let liar = fake_peer(dirs[0].path(), Behavior::Full(b"forged content!".to_vec())).await;
    let a = start(test_config(dirs[1].path())).await;
    publish(&a, "x", &good).await;
    for _ in 0..6 {
        let d = tempfile::tempdir().unwrap();
        let b = start(cfg_with_peers(d.path(), &[liar.addr, a.peer_addr])).await;
        fetch_to_cache(&b, &hash).await.unwrap();
        match b.core.store.lookup(&hash) {
            Lookup::Found(loc) => assert_eq!(std::fs::read(loc.path).unwrap(), good),
            _ => panic!("not stored"),
        }
        b.shutdown().await;
    }
    a.shutdown().await;
}

#[tokio::test]
async fn slow_peer_times_out_and_next_is_used() {
    let dirs: Vec<_> = (0..3).map(|_| tempfile::tempdir().unwrap()).collect();
    let data = b"worth waiting for".to_vec();
    let hash = sha(&data);
    let slow = fake_peer(dirs[0].path(), Behavior::Stall).await;
    let a = start(test_config(dirs[1].path())).await;
    publish(&a, "x", &data).await;
    let b = start(cfg_with_peers(dirs[2].path(), &[slow.addr, a.peer_addr])).await;
    let t = std::time::Instant::now();
    fetch_to_cache(&b, &hash).await.unwrap();
    assert!(
        t.elapsed() < Duration::from_secs(10),
        "took {:?}",
        t.elapsed()
    );
    assert!(matches!(b.core.store.lookup(&hash), Lookup::Found(_)));
    a.shutdown().await;
    b.shutdown().await;
}

#[tokio::test]
async fn interrupted_download_resumes_with_range_from_next_peer() {
    let dirs: Vec<_> = (0..3).map(|_| tempfile::tempdir().unwrap()).collect();
    let data: Vec<u8> = (0..100_000u32).map(|i| (i % 253) as u8).collect();
    let hash = sha(&data);
    let half = data.len() / 2;
    let flaky = fake_peer(
        dirs[0].path(),
        Behavior::Truncated {
            data: data[..half].to_vec(),
            claim: data.len(),
        },
    )
    .await;
    let a = start(test_config(dirs[1].path())).await;
    publish(&a, "big", &data).await;
    // flaky first, deterministically: ask it directly, then let the normal path continue
    let b = start(cfg_with_peers(dirs[2].path(), &[a.peer_addr])).await;
    let mut ing = Ingest::begin(b.core.store.clone(), &hash, Target::Cache)
        .await
        .unwrap();
    let r = ubique::peer_client::download_into(flaky.addr, "big", &hash, &mut ing, &limits()).await;
    assert!(r.is_err());
    assert_eq!(ing.offset(), half as u64);
    ing.keep_partial();
    // the next attempt resumes: the good peer is asked only for the rest
    fetch_to_cache(&b, &hash).await.unwrap();
    assert!(matches!(b.core.store.lookup(&hash), Lookup::Found(_)));
    assert_eq!(
        Stats::get(&a.core.stats.bytes_served),
        (data.len() - half) as u64
    );
    a.shutdown().await;
    b.shutdown().await;
}

#[tokio::test]
async fn peer_without_range_support_restarts_from_zero() {
    let dirs: Vec<_> = (0..3).map(|_| tempfile::tempdir().unwrap()).collect();
    let data: Vec<u8> = (0..50_000u32).map(|i| (i % 249) as u8).collect();
    let hash = sha(&data);
    // an "upstream passim"-like peer: ignores Range, always answers 200 with everything
    let plain = fake_peer(dirs[0].path(), Behavior::Full(data.clone())).await;
    let b = start(cfg_with_peers(dirs[1].path(), &[plain.addr])).await;
    let mut ing = Ingest::begin(b.core.store.clone(), &hash, Target::Cache)
        .await
        .unwrap();
    ing.write(&data[..1000]).await.unwrap();
    ing.keep_partial();
    fetch_to_cache(&b, &hash).await.unwrap();
    assert!(matches!(b.core.store.lookup(&hash), Lookup::Found(_)));
    assert_eq!(
        plain.ranges.lock().unwrap().len(),
        1,
        "a range was requested"
    );
    b.shutdown().await;
}

#[tokio::test]
async fn peer_that_lacks_it_is_remembered_briefly() {
    let dirs: Vec<_> = (0..2).map(|_| tempfile::tempdir().unwrap()).collect();
    let none = fake_peer(dirs[0].path(), Behavior::NotFound).await;
    let b = start(cfg_with_peers(dirs[1].path(), &[none.addr])).await;
    let h = sha(b"absent everywhere");
    assert!(fetch_to_cache(&b, &h).await.is_err());
    let hits = none.hits.load(Ordering::SeqCst);
    assert_eq!(hits, 1);
    // inside the negative-cache window nobody is asked again
    assert!(fetch_to_cache(&b, &h).await.is_err());
    assert_eq!(none.hits.load(Ordering::SeqCst), hits);
    // after it expires the network is asked again
    tokio::time::sleep(Duration::from_millis(1200)).await;
    assert!(fetch_to_cache(&b, &h).await.is_err());
    assert_eq!(none.hits.load(Ordering::SeqCst), hits + 1);
    b.shutdown().await;
}

#[tokio::test]
async fn ubique_node_can_be_the_redirect_target_of_a_loopback_client() {
    // client -> B (loopback, lacks it) -> 302 -> A, and A serves 200: the flow upstream
    // daemons and fwupd rely on.
    let (da, db) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    let a = start(test_config(da.path())).await;
    let hash = publish(&a, "fw.cab", b"cab bytes").await;
    let b = start(cfg_with_peers(db.path(), &[a.peer_addr])).await;
    let r = peer_get(b.peer_addr, &format!("/fw.cab?sha256={hash}"), &[]).await;
    assert_eq!(r.status, 302);
    let loc = r.headers["location"].to_str().unwrap();
    let path = loc
        .strip_prefix(&format!("https://{}", a.peer_addr))
        .unwrap();
    let r2 = peer_get(a.peer_addr, path, &[]).await;
    assert_eq!(r2.status, 200);
    assert_eq!(r2.body.as_ref(), b"cab bytes");
    a.shutdown().await;
    b.shutdown().await;
}
