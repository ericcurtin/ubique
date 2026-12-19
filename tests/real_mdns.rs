//! Real multicast DNS between two responders. Opt in with UBIQUE_REAL_MDNS=1: it sends
//! multicast packets on every network interface of the machine, so it belongs in a container
//! or on a CI runner, not on a shared LAN. It uses UDP port 15353, not the standard 5353.

use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;
use ubique::mdns::{HashIndex, Mdns, MdnsConfig};

struct Index(Vec<String>);
impl HashIndex for Index {
    fn has_prefix(&self, p: &str) -> bool {
        self.0.iter().any(|h| h.starts_with(p))
    }
}

#[tokio::test]
async fn two_responders_find_each_other_over_real_multicast() {
    if std::env::var("UBIQUE_REAL_MDNS").as_deref() != Ok("1") {
        eprintln!("skipped: set UBIQUE_REAL_MDNS=1 to send real multicast packets");
        return;
    }
    let hash = ubique::util::sha256_hex(b"real multicast");
    let a = Mdns::start(
        MdnsConfig::real("Ubique-RMA1".into(), 27500, 15353),
        Arc::new(Index(vec![hash.clone()])),
    )
    .await
    .expect("start A");
    let b = Mdns::start(
        MdnsConfig::real("Ubique-RMB2".into(), 27600, 15353),
        Arc::new(Index(vec![])),
    )
    .await
    .expect("start B");
    let found = b.lookup(&hash, Duration::from_secs(3)).await;
    assert!(
        found.iter().any(|a: &SocketAddr| a.port() == 27500),
        "B did not find A: {found:?}"
    );
    a.stop();
    b.stop();
}
