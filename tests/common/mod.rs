#![allow(dead_code)]
use bytes::Bytes;
use http_body_util::BodyExt;
use std::net::SocketAddr;
use std::path::Path;
use ubique::config::{Config, Mode};
use ubique::node::Node;
use ubique::peer_client::{request, ClientLimits};

pub fn test_config(dir: &Path) -> Config {
    let mut c = Config::default();
    c.daemon.port = 0;
    c.daemon.bind = "127.0.0.1".into();
    c.daemon.state_dir = dir.to_string_lossy().to_string();
    c.daemon.cooldown_secs = 0;
    c.discovery.mdns = false;
    c.discovery.peer_cooldown_secs = 60;
    c.discovery.negative_ttl_secs = 1;
    c.mirror.listen = "127.0.0.1:0".into();
    c.control.listen = "127.0.0.1:0".into();
    c.metering.respect_metered = false;
    c.limits.peer_stall_timeout_ms = 1500;
    c.limits.peer_connect_timeout_ms = 1500;
    c
}

pub async fn start(cfg: Config) -> Node {
    Node::start(cfg, Mode::User).await.expect("node starts")
}

pub fn limits() -> ClientLimits {
    ClientLimits::default()
}

pub struct Resp {
    pub status: u16,
    pub headers: hyper::HeaderMap,
    pub body: Bytes,
}

pub async fn peer_get(addr: SocketAddr, path: &str, extra: &[(&str, String)]) -> Resp {
    peer_req(addr, "GET", path, extra).await
}

pub async fn peer_req(
    addr: SocketAddr,
    method: &str,
    path: &str,
    extra: &[(&str, String)],
) -> Resp {
    let r = request(addr, method, path, extra, &limits())
        .await
        .expect("request");
    let status = r.status().as_u16();
    let headers = r.headers().clone();
    let body = r
        .into_body()
        .collect()
        .await
        .map(|b| b.to_bytes())
        .unwrap_or_default();
    Resp {
        status,
        headers,
        body,
    }
}

pub async fn http_get(addr: SocketAddr, path: &str, extra: &[(&str, &str)]) -> Resp {
    plain_req(addr, "GET", path, extra).await
}

/// Plain HTTP request (mirror, control).
pub async fn plain_req(addr: SocketAddr, method: &str, path: &str, extra: &[(&str, &str)]) -> Resp {
    use hyper_util::rt::TokioIo;
    let tcp = tokio::net::TcpStream::connect(addr).await.unwrap();
    let (mut sender, conn) = hyper::client::conn::http1::handshake(TokioIo::new(tcp))
        .await
        .unwrap();
    tokio::spawn(async move {
        let _ = conn.await;
    });
    let mut b = hyper::Request::builder()
        .method(method)
        .uri(path)
        .header("host", addr.to_string());
    for (k, v) in extra {
        b = b.header(*k, *v);
    }
    let req = b.body(http_body_util::Empty::<Bytes>::new()).unwrap();
    let r = sender.send_request(req).await.unwrap();
    let status = r.status().as_u16();
    let headers = r.headers().clone();
    let body = r
        .into_body()
        .collect()
        .await
        .map(|b| b.to_bytes())
        .unwrap_or_default();
    Resp {
        status,
        headers,
        body,
    }
}

pub fn sha(data: &[u8]) -> String {
    ubique::util::sha256_hex(data)
}

pub async fn publish(node: &Node, name: &str, data: &[u8]) -> String {
    let p = node.core.state_dir.join(format!("src-{name}"));
    std::fs::write(&p, data).unwrap();
    let m = node
        .core
        .store
        .publish_path(
            &p,
            ubique::store::PublishAttrs {
                filename: Some(name.to_string()),
                share_limit: Some(0),
                ..Default::default()
            },
        )
        .await
        .unwrap();
    m.hash
}
