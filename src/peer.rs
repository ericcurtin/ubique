//! Server side of the peer protocol on the HTTPS port.

use crate::http::*;
use crate::node::Core;
use crate::peer_client::{probe, PEER_HEADER};
use crate::stats::Stats;
use crate::store::{Located, Lookup};
use bytes::Bytes;
use futures_util::stream;
use hyper::body::{Frame, Incoming};
use hyper::{Method, Request, Response, StatusCode};
use rand::seq::SliceRandom;
use std::net::SocketAddr;
use std::sync::atomic::Ordering;
use std::sync::Arc;
use tokio::io::{AsyncReadExt, AsyncSeekExt};

const CHUNK: usize = 64 * 1024;

pub fn guess_content_type(name: &str) -> &'static str {
    let lower = name.to_ascii_lowercase();
    let ext = lower.rsplit('.').next().unwrap_or("");
    match ext {
        "xml" => "application/xml",
        "gz" => "application/gzip",
        "xz" => "application/x-xz",
        "zst" => "application/zstd",
        "zip" => "application/zip",
        "cab" => "application/vnd.ms-cab-compressed",
        "json" => "application/json",
        "txt" | "log" => "text/plain",
        "html" => "text/html",
        "tar" => "application/x-tar",
        "jcat" => "application/octet-stream",
        _ => "application/octet-stream",
    }
}

fn escape_filename(name: &str) -> String {
    use percent_encoding::{utf8_percent_encode, AsciiSet, NON_ALPHANUMERIC};
    const KEEP: &AsciiSet = &NON_ALPHANUMERIC
        .remove(b'-')
        .remove(b'.')
        .remove(b'_')
        .remove(b'~');
    utf8_percent_encode(name, KEEP).to_string()
}

struct Query {
    sha256: Option<String>,
    localhost: Option<bool>,
}

/// Parse the query string the way the upstream daemon does (found by experiment): unknown
/// keys and pairs without `=` are ignored, a repeated `sha256` is an error, and a
/// `localhost` value other than true/false is an error.
fn parse_query(q: &str) -> Result<Query, (StatusCode, &'static str)> {
    let mut out = Query {
        sha256: None,
        localhost: None,
    };
    for pair in q.split('&') {
        let Some((k, v)) = pair.split_once('=') else {
            continue;
        };
        match k {
            "sha256" => {
                if out.sha256.is_some() {
                    return Err((StatusCode::BAD_REQUEST, "sha256 given more than once"));
                }
                out.sha256 = Some(v.to_string());
            }
            "localhost" => match v {
                "true" => out.localhost = Some(true),
                "false" => out.localhost = Some(false),
                _ => return Err((StatusCode::BAD_REQUEST, "localhost must be true or false")),
            },
            _ => {}
        }
    }
    Ok(out)
}

pub async fn handle(core: Arc<Core>, remote: SocketAddr, req: Request<Incoming>) -> Response<Body> {
    handle_request(core, remote, req.method(), req.uri(), req.headers()).await
}

/// The protocol logic, separated from the transport so tests can pose as any client address.
pub async fn handle_request(
    core: Arc<Core>,
    remote: SocketAddr,
    method: &Method,
    uri: &hyper::Uri,
    headers: &hyper::HeaderMap,
) -> Response<Body> {
    let ip = remote.ip();
    let method = method.clone();
    let is_head = method == Method::HEAD;
    if method != Method::GET && !is_head {
        return text(StatusCode::FORBIDDEN, "only GET is supported");
    }
    if !core.cfg.limits.serve_public && !is_private_client(ip) {
        return text(
            StatusCode::FORBIDDEN,
            "clients outside the local network are not served",
        );
    }
    let loopback = is_loopback(ip);
    let path = uri.path().to_string();
    match path.as_str() {
        "/" | "/favicon.ico" | "/style.css" => {
            if !loopback {
                return text(StatusCode::FORBIDDEN, "local clients only");
            }
            return static_page(&core, &path);
        }
        _ => {}
    }
    let Some(qs) = uri.query() else {
        return text(StatusCode::BAD_REQUEST, "sha256= argument required");
    };
    let q = match parse_query(qs) {
        Ok(q) => q,
        Err((s, m)) => return text(s, m),
    };
    let Some(sha) = q.sha256 else {
        return text(StatusCode::BAD_REQUEST, "sha256= argument required");
    };
    if !crate::util::is_sha256_hex(&sha) {
        return text(StatusCode::NOT_ACCEPTABLE, "sha256 hash is malformed");
    }
    // The upstream daemon compares the hash as given: upper case never matches.
    let hash = sha;
    let from_peer = headers.contains_key(PEER_HEADER);
    let range_hdr = headers
        .get("range")
        .and_then(|v| v.to_str().ok())
        .map(|s| s.to_string());
    let resumed = range_hdr
        .as_deref()
        .map(|r| !r.starts_with("bytes=0-"))
        .unwrap_or(false);

    if !loopback {
        if core.paused.load(Ordering::SeqCst) {
            return builder(StatusCode::SERVICE_UNAVAILABLE)
                .header("retry-after", "60")
                .body(full("sharing is paused\n"))
                .unwrap();
        }
        if !is_head && !resumed && !core.cooldown_ok(ip, &hash) {
            return text(StatusCode::FORBIDDEN, "please wait before asking again");
        }
    }

    let local = if q.localhost == Some(false) {
        Lookup::Absent
    } else {
        core.store.lookup_verified(&hash).await
    };
    match local {
        Lookup::Disabled => text(StatusCode::LOCKED, "item is disabled"),
        Lookup::Found(loc) => serve_item(&core, remote, loc, range_hdr, is_head, resumed).await,
        Lookup::Absent => {
            if !loopback {
                return text(StatusCode::FORBIDDEN, "not available here");
            }
            if from_peer {
                return text(StatusCode::NOT_FOUND, "not found");
            }
            redirect_to_peer(&core, &path, &hash).await
        }
    }
}

async fn redirect_to_peer(core: &Arc<Core>, path: &str, hash: &str) -> Response<Body> {
    let mut peers = core.discovery.find(hash).await;
    peers.shuffle(&mut rand::rng());
    for p in peers {
        let ok = match p.via {
            crate::discovery::Via::Mdns => true,
            crate::discovery::Via::Static => probe(p.addr, hash, &core.fetcher.limits).await,
        };
        if !ok {
            core.discovery.mark_miss(p.addr, hash);
            continue;
        }
        let host = match p.addr {
            SocketAddr::V4(a) => a.to_string(),
            SocketAddr::V6(a) => format!("[{}]:{}", a.ip(), a.port()),
        };
        let base = path.trim_start_matches('/');
        let base = if base.is_empty() { hash } else { base };
        return builder(StatusCode::FOUND)
            .header("location", format!("https://{host}/{base}?sha256={hash}"))
            .body(empty())
            .unwrap();
    }
    core.discovery.mark_nobody(hash);
    text(StatusCode::NOT_FOUND, "no peer has this item")
}

struct UploadGuard {
    core: Arc<Core>,
    hash: String,
    peer: String,
    sent: u64,
    reached_end: bool,
    _permit: tokio::sync::OwnedSemaphorePermit,
}

impl Drop for UploadGuard {
    fn drop(&mut self) {
        let st = &self.core.stats;
        st.uploads_active.fetch_sub(1, Ordering::Relaxed);
        Stats::add(&st.uploads, 1);
        st.transfer(
            "upload",
            &self.hash,
            &self.peer,
            self.sent,
            self.reached_end,
            "",
        );
        if self.reached_end {
            self.core.store.record_served(&self.hash);
            self.core.changed();
        }
    }
}

async fn serve_item(
    core: &Arc<Core>,
    remote: SocketAddr,
    loc: Located,
    range_hdr: Option<String>,
    is_head: bool,
    _resumed: bool,
) -> Response<Body> {
    let size = loc.size;
    let range = match parse_range(range_hdr.as_deref(), size) {
        Ok(r) => r,
        Err(()) => {
            return builder(StatusCode::RANGE_NOT_SATISFIABLE)
                .header("content-range", format!("bytes */{size}"))
                .body(empty())
                .unwrap();
        }
    };
    let (start, end, status) = match range {
        Some((s, e)) => (s, e, StatusCode::PARTIAL_CONTENT),
        None => (0, size.saturating_sub(1), StatusCode::OK),
    };
    let len = if size == 0 { 0 } else { end - start + 1 };
    let mut b = builder(status)
        .header("content-type", guess_content_type(&loc.filename))
        .header(
            "content-disposition",
            format!(
                "attachment; filename=\"{}\"",
                escape_filename(&loc.filename)
            ),
        )
        .header("accept-ranges", "bytes")
        .header(
            "content-length",
            if is_head { size } else { len }.to_string(),
        );
    if status == StatusCode::PARTIAL_CONTENT {
        b = b.header("content-range", format!("bytes {start}-{end}/{size}"));
    }
    if is_head {
        return b
            .body(empty())
            .unwrap_or_else(|_| text(StatusCode::INTERNAL_SERVER_ERROR, "error"));
    }
    let permit = match core.upload_sem.clone().try_acquire_owned() {
        Ok(p) => p,
        Err(_) => {
            return builder(StatusCode::SERVICE_UNAVAILABLE)
                .header("retry-after", "1")
                .body(full("too many uploads\n"))
                .unwrap();
        }
    };
    let mut file = match tokio::fs::File::open(&loc.path).await {
        Ok(f) => f,
        Err(_) => return text(StatusCode::NOT_FOUND, "not found"),
    };
    if start > 0 && file.seek(std::io::SeekFrom::Start(start)).await.is_err() {
        return text(StatusCode::INTERNAL_SERVER_ERROR, "seek failed");
    }
    core.store.touch(&loc.hash);
    core.stats.uploads_active.fetch_add(1, Ordering::Relaxed);
    if !is_loopback(remote.ip()) {
        core.stats
            .peer_seen(&remote.ip().to_string(), "client", 0, 0, false);
    }
    let guard = UploadGuard {
        core: core.clone(),
        hash: loc.hash.clone(),
        peer: remote.ip().to_string(),
        sent: 0,
        reached_end: false,
        _permit: permit,
    };
    // Only a response that reaches the last byte of the item counts as a share.
    let to_end = end + 1 >= size;
    let limiter = core.limiter.clone();
    let st = (file, len, guard, limiter, to_end);
    let s = stream::unfold(
        st,
        |(mut file, mut remaining, mut guard, limiter, to_end)| async move {
            if remaining == 0 {
                return None;
            }
            let n = (remaining as usize).min(CHUNK);
            let mut buf = vec![0u8; n];
            match file.read_exact(&mut buf).await {
                Ok(_) => {}
                Err(e) => return Some((Err(e), (file, 0, guard, limiter, to_end))),
            }
            if let Some(l) = &limiter {
                l.acquire(n).await;
            }
            remaining -= n as u64;
            guard.sent += n as u64;
            Stats::add(&guard.core.stats.bytes_served, n as u64);
            if remaining == 0 {
                guard.reached_end = to_end;
            }
            let frame = Frame::data(Bytes::from(buf));
            Some((Ok(frame), (file, remaining, guard, limiter, to_end)))
        },
    );
    let body = if len == 0 { empty() } else { stream_body(s) };
    b.body(body)
        .unwrap_or_else(|_| text(StatusCode::INTERNAL_SERVER_ERROR, "error"))
}

fn static_page(core: &Arc<Core>, path: &str) -> Response<Body> {
    match path {
        "/favicon.ico" => builder(StatusCode::OK)
            .header("content-type", "image/svg+xml")
            .body(full(FAVICON))
            .unwrap(),
        "/style.css" => builder(StatusCode::OK)
            .header("content-type", "text/css")
            .body(full(STYLE))
            .unwrap(),
        _ => {
            let mut rows = String::new();
            for i in core.store.list() {
                rows.push_str(&format!(
                    "<tr><td><code>{}</code></td><td>{}</td><td>{}</td><td>{}/{}</td></tr>\n",
                    i.hash,
                    html_escape(&i.filename),
                    i.size,
                    i.share_count,
                    i.share_limit
                ));
            }
            html(
                StatusCode::OK,
                format!(
                    "<!doctype html><html><head><meta charset=\"utf-8\"><title>ubique</title>\
                     <link rel=\"stylesheet\" href=\"/style.css\"></head><body><h1>ubique</h1>\
                     <p>Items shared by this machine.</p><table><tr><th>sha256</th><th>file</th>\
                     <th>bytes</th><th>shared</th></tr>\n{rows}</table></body></html>"
                ),
            )
        }
    }
}

pub fn html_escape(s: &str) -> String {
    s.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
}

const FAVICON: &str = "<svg xmlns=\"http://www.w3.org/2000/svg\" viewBox=\"0 0 16 16\"><circle cx=\"8\" cy=\"8\" r=\"7\" fill=\"#2b6cb0\"/><circle cx=\"8\" cy=\"8\" r=\"3\" fill=\"#fff\"/></svg>";
const STYLE: &str = "body{font-family:sans-serif;margin:2rem;color:#222}table{border-collapse:collapse}td,th{border:1px solid #ccc;padding:.3rem .6rem;text-align:left}code{font-size:.85em}";
