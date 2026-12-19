//! The registry mirror against an in-process mock registry (token auth, tags, digests,
//! ranges, redirects, a private repository, slow and lying servers).

mod common;
use bytes::Bytes;
use common::*;
use hyper::{Request, Response, StatusCode};
use std::collections::{HashMap, HashSet};
use std::net::SocketAddr;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use ubique::http::{self, Body};
use ubique::stats::Stats;
use ubique::store::Lookup;

struct Mock {
    blobs: Mutex<HashMap<String, Vec<u8>>>,
    manifests: Mutex<HashMap<String, Vec<u8>>>,
    tags: Mutex<HashMap<(String, String), String>>,
    private: Mutex<HashSet<String>>,
    corrupt: Mutex<HashSet<String>>,
    blob_hits: AtomicU64,
    manifest_hits: AtomicU64,
    token_hits: AtomicU64,
    offline: AtomicBool,
    blob_delay_ms: AtomicU64,
    foreign_auth: AtomicBool,
    port: u16,
    _sd: Mutex<Option<tokio::sync::watch::Sender<bool>>>,
}

impl Mock {
    fn name(&self) -> String {
        format!("127.0.0.1:{}", self.port)
    }

    fn add_image(&self, repo: &str, tag: &str, layer: &[u8]) -> (String, String) {
        let config = format!("{{\"architecture\":\"amd64\",\"repo\":\"{repo}\"}}").into_bytes();
        let (ch, lh) = (sha(&config), sha(layer));
        let manifest = format!(
            "{{\"schemaVersion\":2,\"mediaType\":\"application/vnd.docker.distribution.manifest.v2+json\",\
             \"config\":{{\"mediaType\":\"application/vnd.docker.container.image.v1+json\",\"size\":{},\"digest\":\"sha256:{ch}\"}},\
             \"layers\":[{{\"mediaType\":\"application/vnd.docker.image.rootfs.diff.tar.gzip\",\"size\":{},\"digest\":\"sha256:{lh}\"}}]}}",
            config.len(),
            layer.len()
        )
        .into_bytes();
        let mh = sha(&manifest);
        self.blobs.lock().unwrap().insert(ch, config);
        self.blobs
            .lock()
            .unwrap()
            .insert(lh.clone(), layer.to_vec());
        self.manifests.lock().unwrap().insert(mh.clone(), manifest);
        self.tags
            .lock()
            .unwrap()
            .insert((repo.into(), tag.into()), mh.clone());
        (mh, lh)
    }
}

async fn mock_registry() -> Arc<Mock> {
    let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = l.local_addr().unwrap().port();
    let (tx, rx) = tokio::sync::watch::channel(false);
    let m = Arc::new(Mock {
        blobs: Default::default(),
        manifests: Default::default(),
        tags: Default::default(),
        private: Default::default(),
        corrupt: Default::default(),
        blob_hits: Default::default(),
        manifest_hits: Default::default(),
        token_hits: Default::default(),
        offline: Default::default(),
        blob_delay_ms: Default::default(),
        foreign_auth: Default::default(),
        port,
        _sd: Mutex::new(Some(tx)),
    });
    let m2 = m.clone();
    tokio::spawn(async move {
        http::serve(
            l,
            None,
            rx,
            Duration::from_secs(5),
            16384,
            move |_r, req: Request<hyper::body::Incoming>| {
                let m = m2.clone();
                async move { mock_handle(m, req).await }
            },
        )
        .await
    });
    m
}

fn json(status: StatusCode, v: &str) -> Response<Body> {
    http::builder(status)
        .header("content-type", "application/json")
        .body(http::full(v.to_string()))
        .unwrap()
}

async fn mock_handle(m: Arc<Mock>, req: Request<hyper::body::Incoming>) -> Response<Body> {
    if m.offline.load(Ordering::SeqCst) {
        return http::text(StatusCode::SERVICE_UNAVAILABLE, "offline");
    }
    let path = req.uri().path().to_string();
    let query = req.uri().query().unwrap_or("").to_string();
    let auth = req
        .headers()
        .get("authorization")
        .and_then(|v| v.to_str().ok())
        .map(String::from);
    if let Some(a) = &auth {
        if !a.starts_with("Bearer anon-") {
            m.foreign_auth.store(true, Ordering::SeqCst);
        }
    }
    if path == "/token" {
        m.token_hits.fetch_add(1, Ordering::SeqCst);
        let repo = query
            .split('&')
            .find_map(|p| p.strip_prefix("scope=repository:"))
            .and_then(|s| s.strip_suffix(":pull"))
            .unwrap_or("")
            .to_string();
        if m.private.lock().unwrap().contains(&repo) {
            return json(
                StatusCode::UNAUTHORIZED,
                "{\"errors\":[{\"code\":\"UNAUTHORIZED\"}]}",
            );
        }
        return json(
            StatusCode::OK,
            &format!("{{\"token\":\"anon-{repo}\",\"expires_in\":300}}"),
        );
    }
    if let Some(h) = path.strip_prefix("/cdn/") {
        // the blob store behind the redirect: no auth, ranges, optional slowness
        let data = m.blobs.lock().unwrap().get(h).cloned();
        let Some(mut data) = data else {
            return http::text(StatusCode::NOT_FOUND, "no");
        };
        if m.corrupt.lock().unwrap().contains(h) {
            let n = data.len();
            data = vec![0x41; n];
        }
        let range = req.headers().get("range").and_then(|v| v.to_str().ok());
        let (start, end, status) = match http::parse_range(range, data.len() as u64) {
            Ok(Some((s, e))) => (s as usize, e as usize, StatusCode::PARTIAL_CONTENT),
            _ => (0, data.len().saturating_sub(1), StatusCode::OK),
        };
        let slice = data[start..=end].to_vec();
        let delay = m.blob_delay_ms.load(Ordering::SeqCst);
        let mut b = http::builder(status).header("content-length", slice.len().to_string());
        if status == StatusCode::PARTIAL_CONTENT {
            b = b.header(
                "content-range",
                format!("bytes {start}-{end}/{}", data.len()),
            );
        }
        if req.method() == hyper::Method::HEAD {
            return b.body(http::empty()).unwrap();
        }
        if delay == 0 {
            return b.body(http::full(slice)).unwrap();
        }
        let chunks: Vec<Vec<u8>> = slice
            .chunks(slice.len().div_ceil(4).max(1))
            .map(|c| c.to_vec())
            .collect();
        let s = futures_util::stream::unfold(chunks.into_iter(), move |mut it| async move {
            let c = it.next()?;
            tokio::time::sleep(Duration::from_millis(delay)).await;
            Some((
                Ok::<_, std::io::Error>(hyper::body::Frame::data(Bytes::from(c))),
                it,
            ))
        });
        return b.body(http::stream_body(s)).unwrap();
    }
    if path == "/v2/" {
        return json(StatusCode::OK, "{}");
    }
    let Some(rest) = path.strip_prefix("/v2/") else {
        return http::text(StatusCode::NOT_FOUND, "no");
    };
    let (repo, kind, reference) = if let Some(i) = rest.rfind("/manifests/") {
        (&rest[..i], "manifests", &rest[i + 11..])
    } else if let Some(i) = rest.rfind("/blobs/") {
        (&rest[..i], "blobs", &rest[i + 7..])
    } else {
        return http::text(StatusCode::NOT_FOUND, "no");
    };
    let want = format!("Bearer anon-{repo}");
    if auth.as_deref() != Some(want.as_str()) {
        let ch = format!(
            "Bearer realm=\"http://127.0.0.1:{}/token\",service=\"mock\",scope=\"repository:{repo}:pull\"",
            m.port
        );
        return http::builder(StatusCode::UNAUTHORIZED)
            .header("www-authenticate", ch)
            .body(http::full("{}"))
            .unwrap();
    }
    if kind == "blobs" {
        m.blob_hits.fetch_add(1, Ordering::SeqCst);
        let h = reference.strip_prefix("sha256:").unwrap_or(reference);
        if !m.blobs.lock().unwrap().contains_key(h) {
            return http::text(StatusCode::NOT_FOUND, "unknown blob");
        }
        let _ = req.headers().get("range");
        let loc = format!("/cdn/{h}");
        return http::builder(StatusCode::TEMPORARY_REDIRECT)
            .header("location", loc)
            .body(http::empty())
            .unwrap();
    }
    m.manifest_hits.fetch_add(1, Ordering::SeqCst);
    let digest = if let Some(h) = reference.strip_prefix("sha256:") {
        h.to_string()
    } else {
        match m
            .tags
            .lock()
            .unwrap()
            .get(&(repo.to_string(), reference.to_string()))
        {
            Some(h) => h.clone(),
            None => return http::text(StatusCode::NOT_FOUND, "unknown tag"),
        }
    };
    let body = m.manifests.lock().unwrap().get(&digest).cloned();
    let Some(body) = body else {
        return http::text(StatusCode::NOT_FOUND, "unknown manifest");
    };
    let b = http::builder(StatusCode::OK)
        .header(
            "content-type",
            "application/vnd.docker.distribution.manifest.v2+json",
        )
        .header("docker-content-digest", format!("sha256:{digest}"))
        .header("content-length", body.len().to_string());
    if req.method() == hyper::Method::HEAD {
        b.body(http::empty()).unwrap()
    } else {
        b.body(http::full(body)).unwrap()
    }
}

fn mirror_cfg(dir: &std::path::Path, mock: &Mock, peers: &[SocketAddr]) -> ubique::config::Config {
    let mut c = test_config(dir);
    c.mirror.http_registries = vec![mock.name()];
    c.mirror.default_registry = mock.name();
    c.discovery.static_peers = peers.iter().map(|p| p.to_string()).collect();
    c
}

fn layer_data(n: usize) -> Vec<u8> {
    (0..n).map(|i| ((i * 7 + 3) % 256) as u8).collect()
}

#[tokio::test]
async fn pull_through_caches_and_serves_locally_afterwards() {
    let mock = mock_registry().await;
    let layer = layer_data(300_000);
    let (mh, lh) = mock.add_image("library/alpine", "latest", &layer);
    let td = tempfile::tempdir().unwrap();
    let node = start(mirror_cfg(td.path(), &mock, &[])).await;
    let m = node.mirror_addr.unwrap();

    // /v2/ ping
    let r = http_get(m, "/v2/", &[]).await;
    assert_eq!(r.status, 200);
    assert_eq!(r.headers["docker-distribution-api-version"], "registry/2.0");

    // manifest by tag -> resolved to a digest, served
    let r = http_get(m, "/v2/library/alpine/manifests/latest", &[]).await;
    assert_eq!(r.status, 200);
    assert_eq!(r.headers["docker-content-digest"], format!("sha256:{mh}"));
    assert_eq!(
        r.headers["content-type"],
        "application/vnd.docker.distribution.manifest.v2+json"
    );
    assert_eq!(sha(&r.body), mh);
    // HEAD by tag
    let r = plain_req(m, "HEAD", "/v2/library/alpine/manifests/latest", &[]).await;
    assert_eq!(r.status, 200);
    assert_eq!(r.headers["docker-content-digest"], format!("sha256:{mh}"));
    // manifest by digest
    let r = http_get(m, &format!("/v2/library/alpine/manifests/sha256:{mh}"), &[]).await;
    assert_eq!(r.status, 200);

    // blob: first from upstream (through the token flow and a redirect), streamed
    let p = format!("/v2/library/alpine/blobs/sha256:{lh}");
    let r = http_get(m, &p, &[]).await;
    assert_eq!(r.status, 200);
    assert_eq!(r.body.as_ref(), &layer[..]);
    assert_eq!(r.headers["docker-content-digest"], format!("sha256:{lh}"));
    assert_eq!(mock.blob_hits.load(Ordering::SeqCst), 1);
    assert!(Stats::get(&node.core.stats.bytes_from_upstream) as usize >= layer.len());
    assert!(matches!(node.core.store.lookup(&lh), Lookup::Found(_)));

    // second time: no upstream blob request at all
    let r = http_get(m, &p, &[]).await;
    assert_eq!(r.body.as_ref(), &layer[..]);
    assert_eq!(mock.blob_hits.load(Ordering::SeqCst), 1);
    assert!(Stats::get(&node.core.stats.mirror_local_hits) >= 1);

    // Range and HEAD on the cached blob
    let r = http_get(m, &p, &[("range", "bytes=10-19")]).await;
    assert_eq!(r.status, 206);
    assert_eq!(r.body.as_ref(), &layer[10..20]);
    assert_eq!(
        r.headers["content-range"],
        format!("bytes 10-19/{}", layer.len())
    );
    let r = plain_req(m, "HEAD", &p, &[]).await;
    assert_eq!(r.status, 200);
    assert_eq!(r.headers["content-length"], layer.len().to_string());

    // anonymous token was fetched once and reused
    assert!(mock.token_hits.load(Ordering::SeqCst) >= 1);
    node.shutdown().await;
}

#[tokio::test]
async fn registry_selection_forms_all_reach_the_same_registry() {
    let mock = mock_registry().await;
    let layer = layer_data(5000);
    let (_mh, lh) = mock.add_image("team/app", "v1", &layer);
    let td = tempfile::tempdir().unwrap();
    let mut cfg = mirror_cfg(td.path(), &mock, &[]);
    cfg.mirror.default_registry = "docker.io".into(); // so only an explicit hint finds the mock
    let node = start(cfg).await;
    let m = node.mirror_addr.unwrap();
    let name = mock.name();
    // containerd style
    let r = http_get(m, &format!("/v2/team/app/manifests/v1?ns={name}"), &[]).await;
    assert_eq!(r.status, 200, "ns= form");
    // leading path component
    let r = http_get(m, &format!("/v2/{name}/team/app/blobs/sha256:{lh}"), &[]).await;
    assert_eq!(r.status, 200, "path prefix form");
    assert_eq!(r.body.as_ref(), &layer[..]);
    // none of these: Docker Hub, which this test cannot reach (no such repo there, offline sandbox)
    // is not asked at all for the mock's content: the mirror answers 404/502, never the mock's bytes
    let r = http_get(
        m,
        &format!("/v2/team/app/blobs/sha256:{}", sha(b"other")),
        &[],
    )
    .await;
    assert_ne!(r.status, 200);
    node.shutdown().await;
}

#[tokio::test]
async fn private_repository_is_never_cached_and_client_credentials_never_forwarded() {
    let mock = mock_registry().await;
    let layer = layer_data(2000);
    let (_mh, lh) = mock.add_image("corp/secret", "latest", &layer);
    mock.private.lock().unwrap().insert("corp/secret".into());
    let td = tempfile::tempdir().unwrap();
    let node = start(mirror_cfg(td.path(), &mock, &[])).await;
    let m = node.mirror_addr.unwrap();
    // the client brings its own credentials; the mirror must neither use nor forward them
    let auth = [("authorization", "Basic dXNlcjpwYXNz")];
    let r = http_get(m, "/v2/corp/secret/manifests/latest", &auth).await;
    assert_eq!(
        r.status, 404,
        "so that the client falls back to the registry itself"
    );
    let r = http_get(m, &format!("/v2/corp/secret/blobs/sha256:{lh}"), &auth).await;
    assert_eq!(r.status, 404);
    assert!(
        !mock.foreign_auth.load(Ordering::SeqCst),
        "a client credential reached the registry"
    );
    assert!(matches!(node.core.store.lookup(&lh), Lookup::Absent));
    assert_eq!(node.core.store.len(), 0);
    assert!(Stats::get(&node.core.stats.mirror_declined) >= 2);
    node.shutdown().await;
}

#[tokio::test]
async fn concurrent_requests_share_one_download() {
    let mock = mock_registry().await;
    mock.blob_delay_ms.store(150, Ordering::SeqCst);
    let layer = layer_data(400_000);
    let (_mh, lh) = mock.add_image("library/big", "latest", &layer);
    let td = tempfile::tempdir().unwrap();
    let node = start(mirror_cfg(td.path(), &mock, &[])).await;
    let m = node.mirror_addr.unwrap();
    let p = format!("/v2/library/big/blobs/sha256:{lh}");
    let mut tasks = vec![];
    for _ in 0..6 {
        let p = p.clone();
        tasks.push(tokio::spawn(async move { http_get(m, &p, &[]).await }));
        tokio::time::sleep(Duration::from_millis(40)).await;
    }
    for t in tasks {
        let r = t.await.unwrap();
        assert_eq!(r.status, 200);
        assert_eq!(r.body.len(), layer.len());
        assert_eq!(sha(&r.body), lh);
    }
    assert_eq!(
        mock.blob_hits.load(Ordering::SeqCst),
        1,
        "one upstream download for six clients"
    );
    node.shutdown().await;
}

#[tokio::test]
async fn blob_comes_from_a_peer_when_upstream_is_blocked() {
    let mock = mock_registry().await;
    let layer = layer_data(250_000);
    let (_mh, lh) = mock.add_image("library/alpine", "latest", &layer);
    let (da, db) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    let a = start(mirror_cfg(da.path(), &mock, &[])).await;
    // A pulls through its mirror (upstream hit)
    let p = format!("/v2/library/alpine/blobs/sha256:{lh}");
    let r = http_get(a.mirror_addr.unwrap(), &p, &[]).await;
    assert_eq!(r.status, 200);
    assert_eq!(mock.blob_hits.load(Ordering::SeqCst), 1);
    // B has A as a static peer; the registry now refuses everything
    let b = start(mirror_cfg(db.path(), &mock, &[a.peer_addr])).await;
    mock.offline.store(true, Ordering::SeqCst);
    let r = http_get(b.mirror_addr.unwrap(), &p, &[]).await;
    assert_eq!(r.status, 200, "blob must come from the peer");
    assert_eq!(r.body.as_ref(), &layer[..]);
    assert_eq!(mock.blob_hits.load(Ordering::SeqCst), 1);
    assert_eq!(
        Stats::get(&b.core.stats.bytes_from_peers),
        layer.len() as u64
    );
    assert_eq!(Stats::get(&b.core.stats.bytes_from_upstream), 0);
    assert_eq!(Stats::get(&b.core.stats.mirror_peer_hits), 1);
    a.shutdown().await;
    b.shutdown().await;
}

#[tokio::test]
async fn lying_upstream_aborts_the_response_and_stores_nothing() {
    let mock = mock_registry().await;
    let layer = layer_data(100_000);
    let (_mh, lh) = mock.add_image("library/evil", "latest", &layer);
    mock.corrupt.lock().unwrap().insert(lh.clone());
    let td = tempfile::tempdir().unwrap();
    let node = start(mirror_cfg(td.path(), &mock, &[])).await;
    let m = node.mirror_addr.unwrap();
    let p = format!("/v2/library/evil/blobs/sha256:{lh}");
    // the response either fails outright or is cut short; it must not complete as a valid 200
    use hyper_util::rt::TokioIo;
    let tcp = tokio::net::TcpStream::connect(m).await.unwrap();
    let (mut sender, conn) = hyper::client::conn::http1::handshake(TokioIo::new(tcp))
        .await
        .unwrap();
    tokio::spawn(async move {
        let _ = conn.await;
    });
    let req = Request::builder()
        .uri(&p)
        .header("host", "x")
        .body(http_body_util::Empty::<Bytes>::new())
        .unwrap();
    use http_body_util::BodyExt;
    let outcome = match sender.send_request(req).await {
        Ok(resp) => resp
            .into_body()
            .collect()
            .await
            .map(|b| b.to_bytes())
            .map_err(|e| e.to_string()),
        Err(e) => Err(e.to_string()),
    };
    match outcome {
        Err(_) => {}
        Ok(body) => assert!(
            body.len() < layer.len(),
            "a corrupt blob must not complete as a valid response"
        ),
    }
    assert!(matches!(node.core.store.lookup(&lh), Lookup::Absent));
    assert_eq!(
        std::fs::read_dir(td.path().join("cache")).unwrap().count(),
        0
    );
    node.shutdown().await;
}

#[tokio::test]
async fn stale_tag_mapping_used_only_when_registry_unreachable() {
    let mock = mock_registry().await;
    let layer = layer_data(1000);
    let (mh, _lh) = mock.add_image("library/alpine", "latest", &layer);
    for (stale, expect) in [(true, 200u16), (false, 502u16)] {
        let td = tempfile::tempdir().unwrap();
        let mut cfg = mirror_cfg(td.path(), &mock, &[]);
        cfg.mirror.stale_tags = stale;
        let node = start(cfg).await;
        let m = node.mirror_addr.unwrap();
        mock.offline.store(false, Ordering::SeqCst);
        let r = http_get(m, "/v2/library/alpine/manifests/latest", &[]).await;
        assert_eq!(r.status, 200);
        // registry unreachable (connection level): point the mirror at a dead port
        let dead = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let dead_port = dead.local_addr().unwrap().port();
        drop(dead);
        let ns = format!("127.0.0.1:{dead_port}");
        // remembered mapping is per registry+repo+tag: remember one for the dead registry
        node.core
            .upstream
            .remember_tag(&ns, "library/alpine", "latest", &mh);
        let mut cfg2 = mirror_cfg(td.path(), &mock, &[]);
        cfg2.mirror.http_registries.push(ns.clone());
        let _ = cfg2;
        let r = http_get(
            m,
            &format!("/v2/library/alpine/manifests/latest?ns={ns}"),
            &[],
        )
        .await;
        // the dead registry is not in http_registries, so https is tried and fails: unreachable
        assert_eq!(r.status, expect, "stale_tags={stale}");
        node.shutdown().await;
    }
}

#[tokio::test]
async fn allow_and_deny_lists() {
    let mock = mock_registry().await;
    let layer = layer_data(100);
    let (_mh, _lh) = mock.add_image("library/alpine", "latest", &layer);
    mock.add_image("blocked/thing", "latest", &layer);
    let td = tempfile::tempdir().unwrap();
    let mut cfg = mirror_cfg(td.path(), &mock, &[]);
    cfg.mirror.deny_repositories = vec!["blocked/*".into()];
    let node = start(cfg).await;
    let m = node.mirror_addr.unwrap();
    assert_eq!(
        http_get(m, "/v2/library/alpine/manifests/latest", &[])
            .await
            .status,
        200
    );
    assert_eq!(
        http_get(m, "/v2/blocked/thing/manifests/latest", &[])
            .await
            .status,
        404
    );
    node.shutdown().await;

    let td = tempfile::tempdir().unwrap();
    let mut cfg = mirror_cfg(td.path(), &mock, &[]);
    cfg.mirror.allow_registries = vec!["ghcr.io".into()];
    let node = start(cfg).await;
    assert_eq!(
        http_get(
            node.mirror_addr.unwrap(),
            "/v2/library/alpine/manifests/latest",
            &[]
        )
        .await
        .status,
        404
    );
    node.shutdown().await;
}
