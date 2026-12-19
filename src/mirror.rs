//! OCI registry pull-through mirror (the pull half of the distribution API), plain HTTP.
//!
//! Lookup order for a blob or a manifest addressed by digest: local store, LAN peers,
//! upstream registry. Everything fetched is verified against its digest before it is
//! addressable, and only what a registry hands out anonymously is cached or shared.

use crate::http::*;
use crate::node::Core;
use crate::registry::{canonical_registry, Kind, TagInfo, UpSpec, UpstreamError};
use crate::stats::Stats;
use crate::store::{Ingest, Located, Lookup, Progress, Target};
use crate::util::{glob_match, parse_digest};
use bytes::Bytes;
use futures_util::stream;
use hyper::body::{Frame, Incoming};
use hyper::{Method, Request, Response, StatusCode};
use std::collections::HashMap;
use std::io;
use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::atomic::Ordering;
use std::sync::{Arc, Mutex};
use tokio::io::{AsyncReadExt, AsyncSeekExt};
use tokio::sync::watch;

const CHUNK: usize = 64 * 1024;
const MAX_MANIFEST: u64 = 4 * 1024 * 1024;

pub struct Flight {
    pub rx: watch::Receiver<Progress>,
    pub part: PathBuf,
}

/// In-flight downloads, keyed by hash, so concurrent requests share one transfer.
#[derive(Default)]
pub struct Flights {
    map: Mutex<HashMap<String, Arc<Flight>>>,
}

impl Flights {
    pub fn start_or_join(&self, core: &Arc<Core>, hash: &str, spec: Option<UpSpec>) -> Arc<Flight> {
        let mut g = self.map.lock().unwrap();
        if let Some(f) = g.get(hash) {
            return f.clone();
        }
        let (tx, rx) = watch::channel(Progress::Running {
            written: 0,
            total: None,
            generation: 0,
        });
        let part = core.state_dir.join("tmp").join(format!("{hash}.part"));
        let flight = Arc::new(Flight { rx, part });
        g.insert(hash.to_string(), flight.clone());
        let core = core.clone();
        let hash = hash.to_string();
        tokio::spawn(async move {
            run_flight(&core, &hash, spec, tx).await;
            core.flights.map.lock().unwrap().remove(&hash);
        });
        flight
    }

    pub fn active(&self) -> usize {
        self.map.lock().unwrap().len()
    }
}

async fn run_flight(
    core: &Arc<Core>,
    hash: &str,
    spec: Option<UpSpec>,
    tx: watch::Sender<Progress>,
) {
    if matches!(core.store.lookup(hash), Lookup::Found(_)) {
        let _ = tx.send(Progress::Done);
        return;
    }
    let make = || {
        let s = core.store.clone();
        let h = hash.to_string();
        async move { Ingest::begin(s, &h, Target::Cache).await }
    };
    match core
        .fetcher
        .fetch(hash, hash, make, Some(tx.clone()), &|_| {
            Stats::add(&core.stats.mirror_peer_hits, 1)
        })
        .await
    {
        Ok(_) => {
            core.changed();
            return;
        }
        Err(e) => crate::debug!("no peer for {hash}: {e}"),
    }
    let Some(spec) = spec else {
        let _ = tx.send(Progress::Failed("not-found".into()));
        return;
    };
    let mut ing = match Ingest::begin(core.store.clone(), hash, Target::Cache).await {
        Ok(i) => i,
        Err(e) => {
            let _ = tx.send(Progress::Failed(format!("store: {e}")));
            return;
        }
    };
    ing.set_progress(tx.clone());
    let stall = std::time::Duration::from_millis(core.cfg.limits.peer_stall_timeout_ms.max(1000));
    let r = core
        .upstream
        .fetch_into(
            &spec.registry,
            &spec.repo,
            spec.kind,
            hash,
            spec.accept.as_deref(),
            &mut ing,
            stall,
        )
        .await;
    match r {
        Ok(got) => match ing
            .finish_then(|_| {
                Stats::add(&core.stats.bytes_from_upstream, got);
                Stats::add(&core.stats.mirror_upstream_fetches, 1);
                core.stats
                    .transfer("upstream-fetch", hash, &spec.registry, got, true, "");
            })
            .await
        {
            Ok(_) => core.changed(),
            Err(e) => {
                crate::debug!("upstream fetch of {hash} failed at commit: {e}");
                core.stats.transfer(
                    "upstream-fetch",
                    hash,
                    &spec.registry,
                    got,
                    false,
                    "hash mismatch",
                );
                let _ = tx.send(Progress::Failed(format!("upstream: {e}")));
            }
        },
        Err(UpstreamError::NotPublic) => {
            Stats::add(&core.stats.mirror_declined, 1);
            let _ = tx.send(Progress::Failed("not-public".into()));
        }
        Err(UpstreamError::NotFound) => {
            let _ = tx.send(Progress::Failed("not-found".into()));
        }
        Err(e) => {
            crate::debug!("upstream fetch of {hash} failed: {e}");
            ing.keep_partial();
            let _ = tx.send(Progress::Failed(format!("upstream: {e}")));
        }
    }
}

fn registry_error(status: StatusCode, code: &str, msg: &str) -> Response<Body> {
    let body = serde_json::json!({"errors": [{"code": code, "message": msg}]});
    builder(status)
        .header("content-type", "application/json")
        .header("docker-distribution-api-version", "registry/2.0")
        .body(full(serde_json::to_vec(&body).unwrap_or_default()))
        .unwrap()
}

struct Parsed {
    registry: String,
    repo: String,
    kind: Kind,
    reference: String,
}

fn looks_like_host(s: &str) -> bool {
    s.contains('.') || s.contains(':') || s == "localhost"
}

fn parse_request(default_registry: &str, path: &str, query: &str) -> Option<Parsed> {
    let rest = path.strip_prefix("/v2/")?;
    let (name, kind, reference) = if let Some(i) = rest.rfind("/manifests/") {
        (&rest[..i], Kind::Manifest, &rest[i + "/manifests/".len()..])
    } else {
        let i = rest.rfind("/blobs/")?;
        (&rest[..i], Kind::Blob, &rest[i + "/blobs/".len()..])
    };
    if name.is_empty() || reference.is_empty() || reference.contains('/') {
        return None;
    }
    let ns = query
        .split('&')
        .find_map(|p| p.strip_prefix("ns="))
        .map(String::from);
    let (registry, mut repo) = if let Some(ns) = ns.filter(|n| !n.is_empty()) {
        (canonical_registry(&ns), name.to_string())
    } else if let Some((first, rest)) = name.split_once('/') {
        if looks_like_host(first) {
            (canonical_registry(first), rest.to_string())
        } else {
            (canonical_registry(default_registry), name.to_string())
        }
    } else {
        (canonical_registry(default_registry), name.to_string())
    };
    if registry == "docker.io" && !repo.contains('/') {
        repo = format!("library/{repo}");
    }
    Some(Parsed {
        registry,
        repo,
        kind,
        reference: reference.to_string(),
    })
}

fn policy_allows(core: &Core, registry: &str, repo: &str) -> bool {
    let m = &core.cfg.mirror;
    let full = format!("{registry}/{repo}");
    let matches = |list: &[String], f: &dyn Fn(&str) -> bool| list.iter().any(|p| f(p));
    if matches(&m.deny_registries, &|p| {
        glob_match(&canonical_registry(p), registry)
    }) {
        return false;
    }
    if !m.allow_registries.is_empty()
        && !matches(&m.allow_registries, &|p| {
            glob_match(&canonical_registry(p), registry)
        })
    {
        return false;
    }
    let repo_hit = |p: &str| glob_match(p, repo) || glob_match(p, &full);
    if matches(&m.deny_repositories, &repo_hit) {
        return false;
    }
    if !m.allow_repositories.is_empty() && !matches(&m.allow_repositories, &repo_hit) {
        return false;
    }
    true
}

pub fn sniff_manifest_type(bytes: &[u8]) -> String {
    let v: serde_json::Value = match serde_json::from_slice(bytes) {
        Ok(v) => v,
        Err(_) => return "application/octet-stream".into(),
    };
    if let Some(m) = v.get("mediaType").and_then(|m| m.as_str()) {
        return m.to_string();
    }
    if v.get("schemaVersion").and_then(|s| s.as_u64()) == Some(1) {
        return "application/vnd.docker.distribution.manifest.v1+prettyjws".into();
    }
    if v.get("manifests").is_some() {
        "application/vnd.oci.image.index.v1+json".into()
    } else {
        "application/vnd.oci.image.manifest.v1+json".into()
    }
}

pub async fn handle(core: Arc<Core>, remote: SocketAddr, req: Request<Incoming>) -> Response<Body> {
    if !core.cfg.limits.serve_public && !is_private_client(remote.ip()) {
        return text(
            StatusCode::FORBIDDEN,
            "clients outside the local network are not served",
        );
    }
    let method = req.method().clone();
    let is_head = method == Method::HEAD;
    if method != Method::GET && !is_head {
        return registry_error(
            StatusCode::METHOD_NOT_ALLOWED,
            "UNSUPPORTED",
            "this mirror serves pulls only",
        );
    }
    let path = req.uri().path().to_string();
    let query = req.uri().query().unwrap_or("").to_string();
    if path == "/v2/" || path == "/v2" {
        return builder(StatusCode::OK)
            .header("content-type", "application/json")
            .header("docker-distribution-api-version", "registry/2.0")
            .body(full("{}"))
            .unwrap();
    }
    Stats::add(&core.stats.mirror_requests, 1);
    let Some(p) = parse_request(&core.cfg.mirror.default_registry, &path, &query) else {
        return registry_error(
            StatusCode::NOT_FOUND,
            "NAME_UNKNOWN",
            "not served by this mirror",
        );
    };
    if !policy_allows(&core, &p.registry, &p.repo) {
        Stats::add(&core.stats.mirror_declined, 1);
        return registry_error(
            StatusCode::NOT_FOUND,
            "DENIED",
            "this repository is not mirrored",
        );
    }
    let range = req
        .headers()
        .get("range")
        .and_then(|v| v.to_str().ok())
        .map(String::from);
    let accept = req
        .headers()
        .get_all("accept")
        .iter()
        .filter_map(|v| v.to_str().ok())
        .collect::<Vec<_>>()
        .join(", ");
    let accept = if accept.is_empty() {
        None
    } else {
        Some(accept)
    };
    match p.kind {
        Kind::Blob => {
            let Some(hash) =
                parse_digest(&p.reference).filter(|_| p.reference.starts_with("sha256:"))
            else {
                return registry_error(
                    StatusCode::NOT_FOUND,
                    "DIGEST_INVALID",
                    "only sha256 digests are served",
                );
            };
            blob(&core, &p, &hash, range, is_head).await
        }
        Kind::Manifest => manifest(&core, &p, accept, is_head).await,
    }
}

async fn blob(
    core: &Arc<Core>,
    p: &Parsed,
    hash: &str,
    range: Option<String>,
    is_head: bool,
) -> Response<Body> {
    if let Lookup::Found(loc) = core.store.lookup_verified(hash).await {
        Stats::add(&core.stats.mirror_local_hits, 1);
        core.stats
            .transfer("local-hit", hash, "", loc.size, true, "");
        return serve_local(
            core,
            &loc,
            range.as_deref(),
            is_head,
            "application/octet-stream",
            hash,
        )
        .await;
    }
    if is_head {
        return match core
            .upstream
            .call(
                "HEAD",
                &p.registry,
                &p.repo,
                Kind::Blob,
                &format!("sha256:{hash}"),
                None,
                None,
            )
            .await
        {
            Ok(r) => {
                let len = r
                    .headers()
                    .get("content-length")
                    .and_then(|v| v.to_str().ok())
                    .unwrap_or("0")
                    .to_string();
                builder(StatusCode::OK)
                    .header("content-length", len)
                    .header("content-type", "application/octet-stream")
                    .header("accept-ranges", "bytes")
                    .header("docker-content-digest", format!("sha256:{hash}"))
                    .body(empty())
                    .unwrap()
            }
            Err(e) => upstream_error_response(core, e),
        };
    }
    let spec = UpSpec {
        registry: p.registry.clone(),
        repo: p.repo.clone(),
        kind: Kind::Blob,
        accept: None,
    };
    let flight = core.flights.start_or_join(core, hash, Some(spec));
    let mut rx = flight.rx.clone();
    if range.is_some() {
        // a range needs the whole object first
        return match wait_done(&mut rx).await {
            Ok(()) => match core.store.lookup(hash) {
                Lookup::Found(loc) => {
                    serve_local(
                        core,
                        &loc,
                        range.as_deref(),
                        false,
                        "application/octet-stream",
                        hash,
                    )
                    .await
                }
                _ => registry_error(StatusCode::BAD_GATEWAY, "UNKNOWN", "object vanished"),
            },
            Err(m) => flight_error(core, &m),
        };
    }
    let (total, generation) = loop {
        let st = rx.borrow_and_update().clone();
        match st {
            Progress::Running {
                total: Some(t),
                generation,
                ..
            } => break (t, generation),
            Progress::Done => {
                return match core.store.lookup(hash) {
                    Lookup::Found(loc) => {
                        serve_local(core, &loc, None, false, "application/octet-stream", hash).await
                    }
                    _ => registry_error(StatusCode::BAD_GATEWAY, "UNKNOWN", "object vanished"),
                };
            }
            Progress::Failed(m) => return flight_error(core, &m),
            _ => {}
        }
        if rx.changed().await.is_err() {
            return registry_error(StatusCode::BAD_GATEWAY, "UNKNOWN", "transfer ended");
        }
    };
    let tail = Tail {
        core: core.clone(),
        hash: hash.to_string(),
        part: flight.part.clone(),
        rx,
        pos: 0,
        total,
        generation,
        file: None,
    };
    let s = stream::unfold(tail, |mut t| async move {
        match t.next().await {
            Ok(Some(b)) => Some((Ok(Frame::data(b)), t)),
            Ok(None) => None,
            Err(e) => Some((Err(e), Tail { pos: u64::MAX, ..t })),
        }
    });
    builder(StatusCode::OK)
        .header("content-type", "application/octet-stream")
        .header("content-length", total.to_string())
        .header("docker-content-digest", format!("sha256:{hash}"))
        .header("accept-ranges", "bytes")
        .body(stream_body(s))
        .unwrap()
}

/// Reads a file that another task is still writing.
struct Tail {
    core: Arc<Core>,
    hash: String,
    part: PathBuf,
    rx: watch::Receiver<Progress>,
    pos: u64,
    total: u64,
    generation: u64,
    file: Option<tokio::fs::File>,
}

impl Tail {
    async fn next(&mut self) -> io::Result<Option<Bytes>> {
        loop {
            let st = self.rx.borrow_and_update().clone();
            if self.pos >= self.total {
                // everything has been sent; only the verdict on the content is outstanding
                match st {
                    Progress::Done => return Ok(None),
                    Progress::Failed(m) => {
                        return Err(io::Error::other(format!("transfer failed: {m}")))
                    }
                    Progress::Running { generation, .. } if generation != self.generation => {
                        return Err(io::Error::other("content did not match its digest"));
                    }
                    Progress::Running { .. } => {
                        if self.rx.changed().await.is_err() {
                            return Err(io::Error::other("transfer ended"));
                        }
                        continue;
                    }
                }
            }
            let avail = match st {
                Progress::Failed(m) => {
                    return Err(io::Error::other(format!("transfer failed: {m}")))
                }
                Progress::Running {
                    written,
                    generation,
                    ..
                } => {
                    if generation != self.generation {
                        return Err(io::Error::other("transfer restarted after bad data"));
                    }
                    // The last byte is held back until the content has been verified, so a
                    // client can never see a complete response made of unverified bytes.
                    written
                        .min(self.total.saturating_sub(1))
                        .saturating_sub(self.pos)
                }
                Progress::Done => self.total - self.pos,
            };
            if avail == 0 {
                if self.rx.changed().await.is_err() {
                    return Err(io::Error::other("transfer ended"));
                }
                continue;
            }
            if self.file.is_none() {
                let f = match tokio::fs::File::open(&self.part).await {
                    Ok(f) => f,
                    Err(_) => match self.core.store.lookup(&self.hash) {
                        Lookup::Found(loc) => tokio::fs::File::open(&loc.path).await?,
                        _ => return Err(io::Error::other("partial data vanished")),
                    },
                };
                let mut f = f;
                f.seek(io::SeekFrom::Start(self.pos)).await?;
                self.file = Some(f);
            }
            let n = (avail as usize).min(CHUNK);
            let mut buf = vec![0u8; n];
            let f = self.file.as_mut().unwrap();
            let got = f.read(&mut buf).await?;
            if got == 0 {
                // data not visible yet: wait for the writer
                tokio::time::sleep(std::time::Duration::from_millis(5)).await;
                continue;
            }
            buf.truncate(got);
            self.pos += got as u64;
            return Ok(Some(Bytes::from(buf)));
        }
    }
}

async fn wait_done(rx: &mut watch::Receiver<Progress>) -> Result<(), String> {
    loop {
        let st = rx.borrow_and_update().clone();
        match st {
            Progress::Done => return Ok(()),
            Progress::Failed(m) => return Err(m),
            _ => {}
        }
        if rx.changed().await.is_err() {
            return Err("transfer ended".into());
        }
    }
}

fn flight_error(core: &Core, m: &str) -> Response<Body> {
    let _ = core;
    match m {
        "not-public" => registry_error(
            StatusCode::NOT_FOUND,
            "DENIED",
            "not available anonymously; use the registry directly",
        ),
        "not-found" => registry_error(
            StatusCode::NOT_FOUND,
            "BLOB_UNKNOWN",
            "unknown to this mirror",
        ),
        other => registry_error(StatusCode::BAD_GATEWAY, "UNKNOWN", other),
    }
}

fn upstream_error_response(core: &Core, e: UpstreamError) -> Response<Body> {
    match e {
        UpstreamError::NotPublic => {
            Stats::add(&core.stats.mirror_declined, 1);
            registry_error(
                StatusCode::NOT_FOUND,
                "DENIED",
                "not available anonymously; use the registry directly",
            )
        }
        UpstreamError::NotFound => {
            registry_error(StatusCode::NOT_FOUND, "NAME_UNKNOWN", "unknown upstream")
        }
        e => registry_error(StatusCode::BAD_GATEWAY, "UNKNOWN", &e.to_string()),
    }
}

async fn serve_local(
    core: &Arc<Core>,
    loc: &Located,
    range: Option<&str>,
    is_head: bool,
    content_type: &str,
    hash: &str,
) -> Response<Body> {
    core.store.touch(hash);
    let size = loc.size;
    let r = match parse_range(range, size) {
        Ok(r) => r,
        Err(()) => {
            return builder(StatusCode::RANGE_NOT_SATISFIABLE)
                .header("content-range", format!("bytes */{size}"))
                .body(empty())
                .unwrap()
        }
    };
    let (start, end, status) = match r {
        Some((s, e)) => (s, e, StatusCode::PARTIAL_CONTENT),
        None => (0, size.saturating_sub(1), StatusCode::OK),
    };
    let len = if size == 0 { 0 } else { end - start + 1 };
    let mut b = builder(status)
        .header("content-type", content_type)
        .header(
            "content-length",
            if is_head { size } else { len }.to_string(),
        )
        .header("accept-ranges", "bytes")
        .header("docker-content-digest", format!("sha256:{hash}"));
    if status == StatusCode::PARTIAL_CONTENT {
        b = b.header("content-range", format!("bytes {start}-{end}/{size}"));
    }
    if is_head {
        return b.body(empty()).unwrap();
    }
    let mut file = match tokio::fs::File::open(&loc.path).await {
        Ok(f) => f,
        Err(_) => return registry_error(StatusCode::NOT_FOUND, "BLOB_UNKNOWN", "gone"),
    };
    if start > 0 && file.seek(io::SeekFrom::Start(start)).await.is_err() {
        return registry_error(StatusCode::INTERNAL_SERVER_ERROR, "UNKNOWN", "seek failed");
    }
    let s = stream::unfold((file, len), |(mut f, mut rem)| async move {
        if rem == 0 {
            return None;
        }
        let n = (rem as usize).min(CHUNK);
        let mut buf = vec![0u8; n];
        match f.read_exact(&mut buf).await {
            Ok(_) => {
                rem -= n as u64;
                Some((Ok(Frame::data(Bytes::from(buf))), (f, rem)))
            }
            Err(e) => Some((Err(e), (f, 0))),
        }
    });
    b.body(if len == 0 { empty() } else { stream_body(s) })
        .unwrap()
}

async fn manifest(
    core: &Arc<Core>,
    p: &Parsed,
    accept: Option<String>,
    is_head: bool,
) -> Response<Body> {
    let digest = if p.reference.starts_with("sha256:") {
        match parse_digest(&p.reference) {
            Some(d) => d,
            None => return registry_error(StatusCode::NOT_FOUND, "DIGEST_INVALID", "bad digest"),
        }
    } else if p.reference.contains(':') {
        return registry_error(
            StatusCode::NOT_FOUND,
            "DIGEST_INVALID",
            "only sha256 digests are served",
        );
    } else {
        // tag: ask the registry which digest it points at (a small request)
        match core
            .upstream
            .resolve_tag(&p.registry, &p.repo, &p.reference, accept.as_deref())
            .await
        {
            Ok(TagInfo {
                digest,
                content_type,
                content_length,
            }) => {
                core.upstream
                    .remember_tag(&p.registry, &p.repo, &p.reference, &digest);
                if is_head {
                    let mut b = builder(StatusCode::OK)
                        .header("docker-content-digest", format!("sha256:{digest}"))
                        .header(
                            "content-type",
                            content_type.unwrap_or_else(|| "application/octet-stream".into()),
                        );
                    if let Some(l) = content_length {
                        b = b.header("content-length", l.to_string());
                    }
                    return b.body(empty()).unwrap();
                }
                digest
            }
            Err(UpstreamError::Unreachable(e)) | Err(UpstreamError::Failed(e)) => {
                let recent = if core.cfg.mirror.stale_tags {
                    core.upstream.recall_tag(
                        &p.registry,
                        &p.repo,
                        &p.reference,
                        core.cfg.mirror.stale_tag_max_age_secs,
                    )
                } else {
                    None
                };
                match recent {
                    Some(d) => {
                        crate::info!(
                            "registry {} unreachable ({e}); using remembered tag",
                            p.registry
                        );
                        d
                    }
                    None => return registry_error(StatusCode::BAD_GATEWAY, "UNKNOWN", &e),
                }
            }
            Err(e) => return upstream_error_response(core, e),
        }
    };
    let loc = match core.store.lookup_verified(&digest).await {
        Lookup::Found(loc) => {
            Stats::add(&core.stats.mirror_local_hits, 1);
            core.stats
                .transfer("local-hit", &digest, "", loc.size, true, "manifest");
            loc
        }
        _ => {
            let spec = UpSpec {
                registry: p.registry.clone(),
                repo: p.repo.clone(),
                kind: Kind::Manifest,
                accept,
            };
            let flight = core.flights.start_or_join(core, &digest, Some(spec));
            let mut rx = flight.rx.clone();
            if let Err(m) = wait_done(&mut rx).await {
                return flight_error(core, &m);
            }
            match core.store.lookup(&digest) {
                Lookup::Found(loc) => loc,
                _ => return registry_error(StatusCode::BAD_GATEWAY, "UNKNOWN", "object vanished"),
            }
        }
    };
    if loc.size > MAX_MANIFEST {
        return registry_error(StatusCode::NOT_FOUND, "MANIFEST_UNKNOWN", "not a manifest");
    }
    let bytes = match tokio::fs::read(&loc.path).await {
        Ok(b) => b,
        Err(_) => return registry_error(StatusCode::NOT_FOUND, "MANIFEST_UNKNOWN", "gone"),
    };
    let ct = sniff_manifest_type(&bytes);
    let mut b = builder(StatusCode::OK)
        .header("content-type", ct)
        .header("docker-content-digest", format!("sha256:{digest}"))
        .header("content-length", bytes.len().to_string());
    b = b.header("etag", format!("\"sha256:{digest}\""));
    if is_head {
        return b.body(empty()).unwrap();
    }
    let _ = core.paused.load(Ordering::SeqCst);
    b.body(full(bytes)).unwrap()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn p(path: &str, q: &str) -> (String, String) {
        let r = parse_request("docker.io", path, q).unwrap();
        (r.registry, r.repo)
    }

    #[test]
    fn registry_selection() {
        // no hint: Docker Hub, with the library/ prefix for single-component names
        assert_eq!(
            p("/v2/library/alpine/manifests/latest", ""),
            ("docker.io".into(), "library/alpine".into())
        );
        assert_eq!(
            p("/v2/alpine/manifests/latest", ""),
            ("docker.io".into(), "library/alpine".into())
        );
        assert_eq!(
            p("/v2/ai/gemma4/blobs/sha256:aa", ""),
            ("docker.io".into(), "ai/gemma4".into())
        );
        // containerd style
        assert_eq!(
            p("/v2/org/img/manifests/v1", "ns=ghcr.io"),
            ("ghcr.io".into(), "org/img".into())
        );
        assert_eq!(
            p("/v2/library/alpine/manifests/latest", "ns=docker.io"),
            ("docker.io".into(), "library/alpine".into())
        );
        // leading path component that is a registry host
        assert_eq!(
            p("/v2/ghcr.io/org/img/manifests/v1", ""),
            ("ghcr.io".into(), "org/img".into())
        );
        assert_eq!(
            p("/v2/docker.io/library/alpine/blobs/sha256:aa", ""),
            ("docker.io".into(), "library/alpine".into())
        );
        assert_eq!(
            p("/v2/registry.corp:5000/team/app/manifests/1", ""),
            ("registry.corp:5000".into(), "team/app".into())
        );
        // Docker Hub aliases fold
        assert_eq!(
            p("/v2/ai/m/manifests/1", "ns=registry-1.docker.io").0,
            "docker.io"
        );
        assert!(parse_request("docker.io", "/v2/", "").is_none());
        assert!(parse_request("docker.io", "/v2/x/tags/list", "").is_none());
    }
}
