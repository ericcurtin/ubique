//! Loopback-only listener: status page, metrics and the local control API.
//!
//! Reading is open to local clients; anything that changes state needs the bearer token
//! stored in the state directory (readable only by the service account or administrator).

use crate::http::*;
use crate::node::Core;
use crate::stats::Stats;
use crate::store::{PublishAttrs, StoreError};
use http_body_util::BodyExt;
use hyper::body::Incoming;
use hyper::{Method, Request, Response, StatusCode};
use serde_json::json;
use std::net::SocketAddr;
use std::sync::atomic::Ordering;
use std::sync::Arc;

const PAGE: &str = include_str!("status.html");

fn host_ok(req: &Request<Incoming>) -> bool {
    let Some(h) = req.headers().get("host").and_then(|v| v.to_str().ok()) else {
        return false;
    };
    let name = if let Some(rest) = h.strip_prefix('[') {
        rest.split(']').next().unwrap_or("")
    } else {
        h.split(':').next().unwrap_or("")
    };
    matches!(name, "localhost" | "127.0.0.1" | "::1")
}

fn token_ok(core: &Core, req: &Request<Incoming>) -> bool {
    let Some(v) = req
        .headers()
        .get("authorization")
        .and_then(|v| v.to_str().ok())
    else {
        return false;
    };
    let Some(t) = v.strip_prefix("Bearer ") else {
        return false;
    };
    constant_time_eq(t.trim().as_bytes(), core.token.as_bytes())
}

fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    a.iter().zip(b).fold(0u8, |acc, (x, y)| acc | (x ^ y)) == 0
}

pub fn status_json(core: &Core) -> serde_json::Value {
    let items = core.store.list();
    let bytes: u64 = items.iter().map(|i| i.size).sum();
    let st = &core.stats;
    json!({
        "version": env!("CARGO_PKG_VERSION"),
        "instance": core.instance,
        "paused": core.paused.load(Ordering::SeqCst),
        "peer_port": core.peer_port(),
        "uptime_secs": core.started.elapsed().as_secs(),
        "items": {
            "count": items.len(),
            "bytes": bytes,
            "cache_bytes": core.store.cache_bytes(),
            "list": items,
        },
        "counters": {
            "bytes_served": Stats::get(&st.bytes_served),
            "bytes_from_peers": Stats::get(&st.bytes_from_peers),
            "bytes_from_upstream": Stats::get(&st.bytes_from_upstream),
            "uploads": Stats::get(&st.uploads),
            "peer_fetches": Stats::get(&st.peer_fetches),
            "peer_failures": Stats::get(&st.peer_failures),
            "hash_mismatches": Stats::get(&st.hash_mismatches),
            "mirror_requests": Stats::get(&st.mirror_requests),
            "mirror_local_hits": Stats::get(&st.mirror_local_hits),
            "mirror_peer_hits": Stats::get(&st.mirror_peer_hits),
            "mirror_upstream_fetches": Stats::get(&st.mirror_upstream_fetches),
            "mirror_declined": Stats::get(&st.mirror_declined),
        },
        "peers": st.peers(),
        "transfers": st.recent(),
        "health": core.health(),
    })
}

pub fn metrics_text(core: &Core) -> String {
    let st = &core.stats;
    let items = core.store.list();
    let mut o = String::new();
    let mut m = |name: &str, help: &str, kind: &str, v: String| {
        o.push_str(&format!(
            "# HELP {name} {help}\n# TYPE {name} {kind}\n{name} {v}\n"
        ));
    };
    m(
        "ubique_items",
        "Items currently held.",
        "gauge",
        items.len().to_string(),
    );
    m(
        "ubique_cache_bytes",
        "Bytes in the pull-through cache.",
        "gauge",
        core.store.cache_bytes().to_string(),
    );
    m(
        "ubique_paused",
        "1 while sharing is paused.",
        "gauge",
        (core.paused.load(Ordering::SeqCst) as u8).to_string(),
    );
    m(
        "ubique_bytes_served_total",
        "Bytes served to peers.",
        "counter",
        Stats::get(&st.bytes_served).to_string(),
    );
    m(
        "ubique_bytes_from_peers_total",
        "Bytes fetched from peers instead of the internet.",
        "counter",
        Stats::get(&st.bytes_from_peers).to_string(),
    );
    m(
        "ubique_bytes_from_upstream_total",
        "Bytes fetched from upstream registries.",
        "counter",
        Stats::get(&st.bytes_from_upstream).to_string(),
    );
    m(
        "ubique_uploads_total",
        "Completed or aborted uploads to peers.",
        "counter",
        Stats::get(&st.uploads).to_string(),
    );
    m(
        "ubique_uploads_active",
        "Uploads in progress.",
        "gauge",
        Stats::get(&st.uploads_active).to_string(),
    );
    m(
        "ubique_peer_fetches_total",
        "Successful fetches from peers.",
        "counter",
        Stats::get(&st.peer_fetches).to_string(),
    );
    m(
        "ubique_peer_failures_total",
        "Failed peer transfers.",
        "counter",
        Stats::get(&st.peer_failures).to_string(),
    );
    m(
        "ubique_hash_mismatches_total",
        "Peer transfers rejected because the content hash did not match.",
        "counter",
        Stats::get(&st.hash_mismatches).to_string(),
    );
    m(
        "ubique_mirror_requests_total",
        "Registry mirror requests.",
        "counter",
        Stats::get(&st.mirror_requests).to_string(),
    );
    m(
        "ubique_mirror_local_hits_total",
        "Mirror requests answered from the local store.",
        "counter",
        Stats::get(&st.mirror_local_hits).to_string(),
    );
    m(
        "ubique_mirror_peer_hits_total",
        "Mirror requests answered from a peer.",
        "counter",
        Stats::get(&st.mirror_peer_hits).to_string(),
    );
    m(
        "ubique_mirror_upstream_fetches_total",
        "Mirror requests fetched from the upstream registry.",
        "counter",
        Stats::get(&st.mirror_upstream_fetches).to_string(),
    );
    m(
        "ubique_mirror_declined_total",
        "Mirror requests declined so the client uses the registry itself.",
        "counter",
        Stats::get(&st.mirror_declined).to_string(),
    );
    o
}

pub async fn handle(core: Arc<Core>, remote: SocketAddr, req: Request<Incoming>) -> Response<Body> {
    if !is_loopback(remote.ip()) {
        return text(StatusCode::FORBIDDEN, "local clients only");
    }
    if !host_ok(&req) {
        return text(StatusCode::FORBIDDEN, "unexpected Host header");
    }
    let method = req.method().clone();
    let path = req.uri().path().to_string();
    let query = req.uri().query().unwrap_or("").to_string();
    match (&method, path.as_str()) {
        (&Method::GET, "/") | (&Method::GET, "/index.html") => {
            html(StatusCode::OK, PAGE.to_string())
        }
        (&Method::GET, "/metrics") => builder(StatusCode::OK)
            .header("content-type", "text/plain; version=0.0.4")
            .body(full(metrics_text(&core)))
            .unwrap(),
        (&Method::GET, "/api/v1/status") => json_response(StatusCode::OK, &status_json(&core)),
        (&Method::GET, "/api/v1/items") => json_response(StatusCode::OK, &json!(core.store.list())),
        (&Method::GET, "/api/v1/peers") => {
            json_response(StatusCode::OK, &json!(core.stats.peers()))
        }
        (&Method::GET, "/api/v1/health") => json_response(StatusCode::OK, &json!(core.health())),
        (&Method::GET, "/api/v1/transfers") => {
            json_response(StatusCode::OK, &json!(core.stats.recent()))
        }
        (&Method::PUT, "/api/v1/items") => {
            if !token_ok(&core, &req) {
                return text(
                    StatusCode::UNAUTHORIZED,
                    "a valid control token is required",
                );
            }
            publish(core, &query, req).await
        }
        (&Method::DELETE, p) if p.starts_with("/api/v1/items/") => {
            if !token_ok(&core, &req) {
                return text(
                    StatusCode::UNAUTHORIZED,
                    "a valid control token is required",
                );
            }
            let hash = p.trim_start_matches("/api/v1/items/").to_ascii_lowercase();
            match core.store.unpublish(&hash) {
                Ok(()) => {
                    core.changed();
                    json_response(StatusCode::OK, &json!({"removed": hash}))
                }
                Err(_) => text(StatusCode::NOT_FOUND, "no such item"),
            }
        }
        (&Method::POST, "/api/v1/pause") | (&Method::POST, "/api/v1/resume") => {
            if !token_ok(&core, &req) {
                return text(
                    StatusCode::UNAUTHORIZED,
                    "a valid control token is required",
                );
            }
            let pause = path.ends_with("pause");
            core.set_paused(pause, "user").await;
            json_response(StatusCode::OK, &json!({"paused": pause}))
        }
        _ => text(StatusCode::NOT_FOUND, "not found"),
    }
}

fn param(q: &str, key: &str) -> Option<String> {
    q.split('&').find_map(|p| {
        let (k, v) = p.split_once('=')?;
        if k == key {
            Some(
                percent_encoding::percent_decode_str(v)
                    .decode_utf8_lossy()
                    .to_string(),
            )
        } else {
            None
        }
    })
}

async fn publish(core: Arc<Core>, query: &str, req: Request<Incoming>) -> Response<Body> {
    let attrs = PublishAttrs {
        filename: param(query, "filename"),
        cmdline: param(query, "cmdline"),
        max_age: param(query, "max_age").and_then(|v| v.parse().ok()),
        share_limit: param(query, "share_limit").and_then(|v| v.parse().ok()),
        flags: param(query, "flags")
            .and_then(|v| v.parse().ok())
            .unwrap_or(0),
    };
    let mut ing = match crate::store::Ingest::begin_local(core.store.clone(), attrs).await {
        Ok(i) => i,
        Err(e) => return text(StatusCode::INTERNAL_SERVER_ERROR, &e.to_string()),
    };
    let mut body = req.into_body();
    while let Some(frame) = body.frame().await {
        match frame {
            Ok(f) => {
                if let Ok(d) = f.into_data() {
                    if let Err(e) = ing.write(&d).await {
                        return match e {
                            StoreError::TooLarge { limit } => text(
                                StatusCode::PAYLOAD_TOO_LARGE,
                                &format!("item exceeds the limit of {limit} bytes"),
                            ),
                            e => text(StatusCode::INTERNAL_SERVER_ERROR, &e.to_string()),
                        };
                    }
                }
            }
            Err(e) => return text(StatusCode::BAD_REQUEST, &e.to_string()),
        }
    }
    match ing.finish().await {
        Ok(meta) => {
            core.discovery.clear_nobody(&meta.hash);
            core.changed();
            json_response(StatusCode::OK, &json!(meta))
        }
        Err(StoreError::AlreadyExists) => text(StatusCode::CONFLICT, "item already exists"),
        Err(e) => text(StatusCode::INTERNAL_SERVER_ERROR, &e.to_string()),
    }
}
