//! Conformance of the peer protocol: every status code of the protocol description.

mod common;
use common::*;
use hyper::{HeaderMap, Method, Uri};
use std::net::SocketAddr;
use std::sync::Arc;
use ubique::peer::handle_request;
use ubique::store::{PublishAttrs, FLAG_DISABLED};

#[tokio::test]
async fn status_codes_over_the_wire() {
    let td = tempfile::tempdir().unwrap();
    let node = start(test_config(td.path())).await;
    let a = node.peer_addr;
    let data = b"firmware payload".to_vec();
    let hash = publish(&node, "fw.cab", &data).await;

    // item request
    let r = peer_get(a, &format!("/whatever.bin?sha256={hash}"), &[]).await;
    assert_eq!(r.status, 200);
    assert_eq!(r.body.as_ref(), &data[..]);
    let server = r.headers["server"].to_str().unwrap().to_string();
    assert!(server.starts_with("ubique/"), "server header {server}");
    assert_eq!(r.headers["content-length"], data.len().to_string());
    assert_eq!(
        r.headers["content-disposition"],
        "attachment; filename=\"fw.cab\""
    );
    assert_eq!(
        r.headers["content-type"],
        "application/vnd.ms-cab-compressed"
    );
    // the path's basename does not select the item; only the hash does
    let r = peer_get(a, &format!("/some/other-name?sha256={hash}"), &[]).await;
    assert_eq!(r.status, 200);
    // behaviour observed on the upstream daemon: the hash is compared as given
    let r = peer_get(a, &format!("/x?sha256={}", hash.to_uppercase()), &[]).await;
    assert_eq!(r.status, 404);

    // malformed requests
    assert_eq!(peer_get(a, "/x", &[]).await.status, 400, "no query string");
    assert_eq!(
        peer_get(a, "/x?foo=bar", &[]).await.status,
        400,
        "no sha256 at all"
    );
    // unknown keys and pairs without '=' are ignored, as the upstream daemon does
    assert_eq!(
        peer_get(a, &format!("/x?sha256={hash}&foo=bar"), &[])
            .await
            .status,
        200
    );
    assert_eq!(
        peer_get(a, &format!("/x?foo&sha256={hash}"), &[])
            .await
            .status,
        200
    );
    assert_eq!(
        peer_get(a, "/x?sha256", &[]).await.status,
        400,
        "sha256 without a value is missing"
    );
    assert_eq!(
        peer_get(a, &format!("/x?sha256={hash}&sha256={hash}"), &[])
            .await
            .status,
        400,
        "repeated"
    );
    assert_eq!(
        peer_get(a, "/x?sha256=", &[]).await.status,
        406,
        "empty value"
    );
    assert_eq!(
        peer_get(a, "/x?sha256=zz&localhost=maybe", &[])
            .await
            .status,
        400,
        "localhost is checked first"
    );
    let r = peer_get(a, "/x?localhost=true", &[]).await;
    assert_eq!(r.status, 400, "missing sha256");
    assert!(String::from_utf8_lossy(&r.body).contains("sha256= argument required"));
    assert_eq!(peer_get(a, "/x?sha256=nothex", &[]).await.status, 406);
    assert_eq!(
        peer_get(a, &format!("/x?sha256={}", &hash[..63]), &[])
            .await
            .status,
        406
    );
    assert_eq!(
        peer_get(a, &format!("/x?sha256={hash}&localhost=maybe"), &[])
            .await
            .status,
        400
    );

    // methods
    for m in ["POST", "PUT", "DELETE", "PATCH"] {
        assert_eq!(
            peer_req(a, m, &format!("/x?sha256={hash}"), &[])
                .await
                .status,
            403,
            "{m}"
        );
    }

    // local clients: the index and assets
    for p in ["/", "/style.css", "/favicon.ico"] {
        assert_eq!(peer_get(a, p, &[]).await.status, 200, "{p}");
    }
    let idx = peer_get(a, "/", &[]).await;
    assert!(String::from_utf8_lossy(&idx.body).contains(&hash));

    // an unknown hash asked by a local client: nobody on the LAN has it -> 404
    let unknown = sha(b"unknown");
    assert_eq!(
        peer_get(a, &format!("/x?sha256={unknown}"), &[])
            .await
            .status,
        404
    );
    // localhost=false makes the daemon search the LAN even though it holds the item
    assert_eq!(
        peer_get(a, &format!("/x?sha256={hash}&localhost=false"), &[])
            .await
            .status,
        404
    );

    // disabled -> 423
    node.core.store.set_flags(&hash, FLAG_DISABLED).unwrap();
    assert_eq!(
        peer_get(a, &format!("/x?sha256={hash}"), &[]).await.status,
        423
    );
    node.core.store.set_flags(&hash, 0).unwrap();
    assert_eq!(
        peer_get(a, &format!("/x?sha256={hash}"), &[]).await.status,
        200
    );

    node.shutdown().await;
}

#[tokio::test]
async fn ranges_and_head() {
    let td = tempfile::tempdir().unwrap();
    let node = start(test_config(td.path())).await;
    let a = node.peer_addr;
    let data: Vec<u8> = (0..=255u8).cycle().take(10_000).collect();
    let hash = publish(&node, "big.bin", &data).await;
    let p = format!("/big.bin?sha256={hash}");

    let r = peer_get(a, &p, &[("range", "bytes=100-199".into())]).await;
    assert_eq!(r.status, 206);
    assert_eq!(r.body.as_ref(), &data[100..200]);
    assert_eq!(r.headers["content-range"], "bytes 100-199/10000");
    let r = peer_get(a, &p, &[("range", "bytes=9990-".into())]).await;
    assert_eq!(r.status, 206);
    assert_eq!(r.body.as_ref(), &data[9990..]);
    let r = peer_get(a, &p, &[("range", "bytes=20000-".into())]).await;
    assert_eq!(r.status, 416);
    assert_eq!(r.headers["content-range"], "bytes */10000");
    let r = peer_req(a, "HEAD", &p, &[]).await;
    assert_eq!(r.status, 200);
    assert_eq!(r.headers["content-length"], "10000");
    assert_eq!(r.headers["accept-ranges"], "bytes");
    assert!(r.body.is_empty());
    node.shutdown().await;
}

#[tokio::test]
async fn share_limit_and_counters() {
    let td = tempfile::tempdir().unwrap();
    let node = start(test_config(td.path())).await;
    let a = node.peer_addr;
    let p = td.path().join("x.bin");
    std::fs::write(&p, b"share me twice").unwrap();
    let m = node
        .core
        .store
        .publish_path(
            &p,
            PublishAttrs {
                share_limit: Some(2),
                ..Default::default()
            },
        )
        .await
        .unwrap();
    let path = format!("/x.bin?sha256={}", m.hash);
    assert_eq!(peer_get(a, &path, &[]).await.status, 200);
    assert_eq!(node.core.store.item_meta(&m.hash).unwrap().share_count, 1);
    assert_eq!(peer_get(a, &path, &[]).await.status, 200);
    // deleted at the limit: the third request finds nothing
    tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    assert_eq!(peer_get(a, &path, &[]).await.status, 404);
    let served = ubique::stats::Stats::get(&node.core.stats.bytes_served);
    assert_eq!(served, 2 * 14);
    node.shutdown().await;
}

fn lan(ip: &str) -> SocketAddr {
    format!("{ip}:40000").parse().unwrap()
}

async fn ask(core: &Arc<ubique::node::Core>, from: SocketAddr, method: Method, uri: &str) -> u16 {
    let uri: Uri = uri.parse().unwrap();
    handle_request(core.clone(), from, &method, &uri, &HeaderMap::new())
        .await
        .status()
        .as_u16()
}

#[tokio::test]
async fn non_loopback_clients() {
    let td = tempfile::tempdir().unwrap();
    let mut cfg = test_config(td.path());
    cfg.daemon.cooldown_secs = 30;
    let node = start(cfg).await;
    let hash = publish(&node, "fw.bin", b"lan item").await;
    let core = node.core.clone();
    let have = format!("/fw.bin?sha256={hash}");
    let lacking = format!("/fw.bin?sha256={}", sha(b"nope"));

    // served to a LAN client
    assert_eq!(
        ask(&core, lan("192.168.1.20"), Method::GET, &have).await,
        200
    );
    // repeat inside the cooldown
    assert_eq!(
        ask(&core, lan("192.168.1.20"), Method::GET, &have).await,
        403
    );
    // a different client is unaffected
    assert_eq!(
        ask(&core, lan("192.168.1.21"), Method::GET, &have).await,
        200
    );
    // item the daemon lacks: non-loopback clients may not trigger a LAN search
    assert_eq!(
        ask(&core, lan("10.0.0.9"), Method::GET, &lacking).await,
        403
    );
    // index and assets are for loopback only
    assert_eq!(ask(&core, lan("10.0.0.9"), Method::GET, "/").await, 403);
    assert_eq!(
        ask(&core, lan("10.0.0.9"), Method::GET, "/style.css").await,
        403
    );
    // public addresses are refused by default
    assert_eq!(ask(&core, lan("8.8.8.8"), Method::GET, &have).await, 403);
    // methods
    assert_eq!(ask(&core, lan("10.0.0.9"), Method::POST, &have).await, 403);
    // localhost=false from a LAN client: it may not make the daemon search
    assert_eq!(
        ask(
            &core,
            lan("10.0.0.10"),
            Method::GET,
            &format!("{have}&localhost=false")
        )
        .await,
        403
    );
    // paused: LAN clients are told to come back later
    core.set_paused(true, "test").await;
    assert_eq!(ask(&core, lan("10.0.0.11"), Method::GET, &have).await, 503);
    core.set_paused(false, "test").await;
    node.shutdown().await;
}

#[tokio::test]
async fn upload_concurrency_limit() {
    let td = tempfile::tempdir().unwrap();
    let mut cfg = test_config(td.path());
    cfg.limits.max_uploads = 1;
    cfg.limits.upload_rate = ubique::config::ByteSize(20_000);
    let node = start(cfg).await;
    let a = node.peer_addr;
    let hash = publish(&node, "slow.bin", &vec![7u8; 100_000]).await;
    let p = format!("/slow.bin?sha256={hash}");
    let first = tokio::spawn({
        let p = p.clone();
        async move { peer_get(a, &p, &[]).await.status }
    });
    tokio::time::sleep(std::time::Duration::from_millis(400)).await;
    assert_eq!(peer_get(a, &p, &[]).await.status, 503);
    assert_eq!(first.await.unwrap(), 200);
    node.shutdown().await;
}

#[tokio::test]
async fn slow_loris_header_timeout() {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let td = tempfile::tempdir().unwrap();
    let mut cfg = test_config(td.path());
    cfg.limits.header_timeout_secs = 1;
    let node = start(cfg).await;
    // a plain TCP connection that never completes the TLS handshake is dropped
    let mut s = tokio::net::TcpStream::connect(node.peer_addr)
        .await
        .unwrap();
    s.write_all(b"\x16\x03\x01").await.unwrap();
    let mut buf = [0u8; 16];
    let r = tokio::time::timeout(std::time::Duration::from_secs(4), s.read(&mut buf)).await;
    match r {
        Ok(Ok(0)) | Ok(Err(_)) => {}
        other => panic!("connection was not dropped: {other:?}"),
    }
    node.shutdown().await;
}
