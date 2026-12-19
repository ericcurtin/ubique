//! F3 scale: 50,000 indexed hashes must not cost multicast traffic proportional to the
//! item count, and a lookup must still be answered within two seconds.

use std::net::{Ipv4Addr, SocketAddr};
use std::sync::Arc;
use std::time::{Duration, Instant};
use ubique::mdns::{Mdns, MdnsConfig};
use ubique::store::{Layout, Store, StoreConfig};
use ubique::util::sha256_hex;

fn cfg(instance: &str, port: u16) -> MdnsConfig {
    MdnsConfig {
        bind: "127.0.0.1:0".parse().unwrap(),
        group: "127.0.0.1:9".parse().unwrap(),
        multicast: false,
        instance: instance.into(),
        service_port: port,
        announce_interval: Duration::from_millis(100),
        fixed_addrs: vec![Ipv4Addr::LOCALHOST],
        advertise: true,
    }
}

async fn store_with(dir: &std::path::Path, n: usize) -> (Arc<Store>, Vec<String>) {
    let blobs = dir.join("blobs");
    std::fs::create_dir_all(&blobs).unwrap();
    let mut hashes = vec![];
    for i in 0..n {
        let h = sha256_hex(format!("blob-{i}").as_bytes());
        std::fs::write(blobs.join(&h), b"x").unwrap();
        hashes.push(h);
    }
    let s = Store::open(StoreConfig::new(dir.join("state"))).unwrap();
    s.set_static_dirs(vec![(blobs, Layout::OciBlobs)]);
    let s2 = s.clone();
    tokio::task::spawn_blocking(move || s2.rescan_static())
        .await
        .unwrap();
    (s, hashes)
}

async fn run_responder(store: Arc<Store>, port: u16) -> (Mdns, u64, u64) {
    let m = Mdns::start(cfg("Ubique-SCALE", port), store).await.unwrap();
    // a listener so unicast announcements have somewhere to go
    let sink = Mdns::start(cfg("Ubique-SINK", 1), Arc::new(Empty))
        .await
        .unwrap();
    m.add_target(sink.local_addr().unwrap());
    tokio::time::sleep(Duration::from_millis(2000)).await;
    let (b, p) = (m.sent_bytes(), m.sent_packets());
    sink.stop();
    (m, b, p)
}

struct Empty;
impl ubique::mdns::HashIndex for Empty {
    fn has_prefix(&self, _: &str) -> bool {
        false
    }
}

#[tokio::test]
async fn fifty_thousand_hashes_cost_no_extra_periodic_traffic_and_lookup_is_fast() {
    let td_small = tempfile::tempdir().unwrap();
    let td_big = tempfile::tempdir().unwrap();
    let (small, _) = store_with(td_small.path(), 3).await;
    let t = Instant::now();
    let (big, hashes) = store_with(td_big.path(), 50_000).await;
    eprintln!("indexed 50000 hashes in {:?}", t.elapsed());
    assert_eq!(big.len(), 50_000);

    let (m_small, bytes_small, pk_small) = run_responder(small, 27500).await;
    let (m_big, bytes_big, pk_big) = run_responder(big, 27500).await;
    eprintln!("periodic traffic in 2 s: 3 items = {bytes_small} B / {pk_small} packets; 50000 items = {bytes_big} B / {pk_big} packets");
    assert!(pk_small > 2 && pk_big > 2);
    // identical packet sizes: nothing in the periodic traffic depends on the item count
    assert_eq!(bytes_small / pk_small, bytes_big / pk_big);
    assert!(
        bytes_big < 20_000,
        "periodic traffic must stay small: {bytes_big}"
    );
    m_small.stop();

    // lookups against the big index
    let q = Mdns::start(cfg("Ubique-QUERY", 27600), Arc::new(Empty))
        .await
        .unwrap();
    q.add_target(m_big.local_addr().unwrap());
    let mut worst = Duration::ZERO;
    for h in [&hashes[0], &hashes[25_000], &hashes[49_999]] {
        let t = Instant::now();
        let found = q.lookup(h, Duration::from_secs(2)).await;
        let d = t.elapsed();
        worst = worst.max(d);
        assert_eq!(found, vec![SocketAddr::from(([127, 0, 0, 1], 27500))]);
        assert!(d < Duration::from_secs(2), "lookup took {d:?}");
    }
    eprintln!("slowest of three lookups in a 50000-item index: {worst:?}");
    // a hash that is not indexed gets no answer
    let none = q
        .lookup(&sha256_hex(b"not indexed"), Duration::from_millis(600))
        .await;
    assert!(none.is_empty());
    m_big.stop();
    q.stop();
}
