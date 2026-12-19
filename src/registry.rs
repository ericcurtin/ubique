//! Upstream registry client: anonymous bearer-token flow, redirects, tag resolution.
//!
//! Only content the registry hands out anonymously is ever fetched here. A registry that
//! asks for credentials is reported as [`UpstreamError::NotPublic`] and nothing is cached.
//! No Authorization header from a client ever reaches this module; the only credential used
//! is the anonymous token this module obtains itself, kept in memory.

use crate::config::Config;
use crate::store::{Ingest, StoreError};
use bytes::Bytes;
use http_body_util::{BodyExt, Empty};
use hyper::body::Incoming;
use hyper::{Request, Response, StatusCode};
use hyper_rustls::{HttpsConnector, HttpsConnectorBuilder};
use hyper_util::client::legacy::connect::HttpConnector;
use hyper_util::client::legacy::Client;
use hyper_util::rt::TokioExecutor;
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::{Duration, Instant};

pub const MANIFEST_ACCEPT: &str = "application/vnd.oci.image.index.v1+json, application/vnd.oci.image.manifest.v1+json, application/vnd.docker.distribution.manifest.list.v2+json, application/vnd.docker.distribution.manifest.v2+json";

#[derive(Debug)]
pub enum UpstreamError {
    /// The registry wants credentials (or refuses an anonymous token) for this repository.
    NotPublic,
    NotFound,
    /// Could not reach the registry (network error, timeout).
    Unreachable(String),
    /// The registry answered with an error status that is not an auth or not-found case.
    Status(u16),
    Failed(String),
}

impl std::fmt::Display for UpstreamError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            UpstreamError::NotPublic => write!(f, "registry requires credentials"),
            UpstreamError::NotFound => write!(f, "not found upstream"),
            UpstreamError::Unreachable(e) => write!(f, "registry unreachable: {e}"),
            UpstreamError::Status(s) => write!(f, "registry answered {s}"),
            UpstreamError::Failed(e) => write!(f, "{e}"),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    Blob,
    Manifest,
}

#[derive(Debug, Clone)]
pub struct TagInfo {
    pub digest: String,
    pub content_type: Option<String>,
    pub content_length: Option<u64>,
}

/// What to fetch upstream for a blob or manifest.
#[derive(Debug, Clone)]
pub struct UpSpec {
    pub registry: String,
    pub repo: String,
    pub kind: Kind,
    pub accept: Option<String>,
}

#[derive(Serialize, Deserialize, Clone)]
struct TagEntry {
    digest: String,
    time: i64,
}

type HttpClient = Client<HttpsConnector<HttpConnector>, Empty<Bytes>>;

pub struct Upstream {
    client: HttpClient,
    tokens: Mutex<HashMap<(String, String), (String, Instant)>>,
    tags: Mutex<HashMap<String, TagEntry>>,
    tag_file: PathBuf,
    http_registries: HashSet<String>,
}

/// Canonical registry name: lower case, Docker Hub aliases folded.
pub fn canonical_registry(r: &str) -> String {
    let r = r.to_ascii_lowercase();
    match r.as_str() {
        "index.docker.io" | "registry-1.docker.io" | "registry.hub.docker.com" => {
            "docker.io".into()
        }
        _ => r,
    }
}

fn api_host(registry: &str) -> String {
    if registry == "docker.io" {
        "registry-1.docker.io".into()
    } else {
        registry.to_string()
    }
}

fn parse_challenge(h: &str) -> Option<(String, HashMap<String, String>)> {
    let (scheme, rest) = h.trim().split_once(' ')?;
    let mut params = HashMap::new();
    let mut s = rest.trim();
    while !s.is_empty() {
        let (k, r) = s.split_once('=')?;
        let k = k.trim().trim_start_matches(',').trim().to_ascii_lowercase();
        let r = r.trim_start();
        let (v, rem) = if let Some(q) = r.strip_prefix('"') {
            let end = q.find('"')?;
            (q[..end].to_string(), &q[end + 1..])
        } else {
            let end = r.find(',').unwrap_or(r.len());
            (r[..end].trim().to_string(), &r[end..])
        };
        params.insert(k, v);
        s = rem.trim_start_matches([',', ' ']);
    }
    Some((scheme.to_ascii_lowercase(), params))
}

impl Upstream {
    pub fn new(cfg: &Config, state_dir: &Path) -> Upstream {
        let https = HttpsConnectorBuilder::new()
            .with_tls_config(crate::tls::web_client_config())
            .https_or_http()
            .enable_http1()
            .build();
        let client = Client::builder(TokioExecutor::new())
            .pool_idle_timeout(Duration::from_secs(30))
            .build(https);
        let tag_file = state_dir.join("tags.json");
        let tags = std::fs::read(&tag_file)
            .ok()
            .and_then(|b| serde_json::from_slice(&b).ok())
            .unwrap_or_default();
        Upstream {
            client,
            tokens: Mutex::new(HashMap::new()),
            tags: Mutex::new(tags),
            tag_file,
            http_registries: cfg
                .mirror
                .http_registries
                .iter()
                .map(|r| canonical_registry(r))
                .collect(),
        }
    }

    fn base(&self, registry: &str) -> String {
        let scheme = if self.http_registries.contains(registry) {
            "http"
        } else {
            "https"
        };
        format!("{scheme}://{}", api_host(registry))
    }

    /// The registry's idea of the current time (from the Date header of /v2/), in Unix seconds.
    pub async fn server_date(&self, registry: &str) -> Option<i64> {
        let url = format!("{}/v2/", self.base(&canonical_registry(registry)));
        let resp = tokio::time::timeout(
            Duration::from_secs(5),
            self.send("GET", &url, None, None, None),
        )
        .await
        .ok()?
        .ok()?;
        let d = resp.headers().get("date")?.to_str().ok()?;
        let t = httpdate::parse_http_date(d).ok()?;
        t.duration_since(std::time::UNIX_EPOCH)
            .ok()
            .map(|d| d.as_secs() as i64)
    }

    pub fn remember_tag(&self, registry: &str, repo: &str, tag: &str, digest: &str) {
        let mut g = self.tags.lock().unwrap();
        g.insert(
            format!("{registry}/{repo}:{tag}"),
            TagEntry {
                digest: digest.to_string(),
                time: crate::util::now_secs(),
            },
        );
        if g.len() > 5000 {
            let cutoff = crate::util::now_secs() - 7 * 86400;
            g.retain(|_, v| v.time > cutoff);
        }
        let json = serde_json::to_vec(&*g).unwrap_or_default();
        let _ = crate::store::atomic_write(&self.tag_file, &json);
    }

    /// A remembered digest for a tag no older than `max_age` seconds.
    pub fn recall_tag(
        &self,
        registry: &str,
        repo: &str,
        tag: &str,
        max_age: u64,
    ) -> Option<String> {
        let g = self.tags.lock().unwrap();
        let e = g.get(&format!("{registry}/{repo}:{tag}"))?;
        if (crate::util::now_secs() - e.time) as u64 <= max_age {
            Some(e.digest.clone())
        } else {
            None
        }
    }

    async fn send(
        &self,
        method: &str,
        url: &str,
        bearer: Option<&str>,
        accept: Option<&str>,
        range: Option<&str>,
    ) -> Result<Response<Incoming>, UpstreamError> {
        let mut b = Request::builder()
            .method(method)
            .uri(url)
            .header("user-agent", crate::peer_client::user_agent());
        if let Some(t) = bearer {
            b = b.header("authorization", format!("Bearer {t}"));
        }
        if let Some(a) = accept {
            b = b.header("accept", a);
        }
        if let Some(r) = range {
            b = b.header("range", r);
        }
        let req = b
            .body(Empty::<Bytes>::new())
            .map_err(|e| UpstreamError::Failed(e.to_string()))?;
        match tokio::time::timeout(Duration::from_secs(30), self.client.request(req)).await {
            Err(_) => Err(UpstreamError::Unreachable("timeout".into())),
            Ok(Err(e)) => Err(UpstreamError::Unreachable(e.to_string())),
            Ok(Ok(r)) => Ok(r),
        }
    }

    async fn anonymous_token(
        &self,
        registry: &str,
        repo: &str,
        challenge: &str,
    ) -> Result<String, UpstreamError> {
        let Some((scheme, params)) = parse_challenge(challenge) else {
            return Err(UpstreamError::NotPublic);
        };
        if scheme != "bearer" {
            return Err(UpstreamError::NotPublic);
        }
        let Some(realm) = params.get("realm") else {
            return Err(UpstreamError::NotPublic);
        };
        let scope = params
            .get("scope")
            .cloned()
            .unwrap_or_else(|| format!("repository:{repo}:pull"));
        let mut url = format!("{realm}?scope={}", scope.replace(' ', "%20"));
        if let Some(s) = params.get("service") {
            url.push_str(&format!("&service={s}"));
        }
        let resp = self.send("GET", &url, None, None, None).await?;
        if resp.status() != StatusCode::OK {
            return Err(UpstreamError::NotPublic);
        }
        let body = resp
            .into_body()
            .collect()
            .await
            .map_err(|e| UpstreamError::Failed(e.to_string()))?
            .to_bytes();
        let v: serde_json::Value =
            serde_json::from_slice(&body).map_err(|e| UpstreamError::Failed(e.to_string()))?;
        let token = v
            .get("token")
            .or_else(|| v.get("access_token"))
            .and_then(|t| t.as_str())
            .ok_or(UpstreamError::NotPublic)?
            .to_string();
        let ttl = v
            .get("expires_in")
            .and_then(|e| e.as_u64())
            .unwrap_or(60)
            .clamp(20, 300);
        self.tokens.lock().unwrap().insert(
            (registry.to_string(), repo.to_string()),
            (
                token.clone(),
                Instant::now() + Duration::from_secs(ttl - 10),
            ),
        );
        Ok(token)
    }

    #[allow(clippy::too_many_arguments)]
    /// One registry API call with the anonymous token flow and redirects. The response body
    /// is not read. Returns the response for 200 and 206; maps other cases to errors.
    pub async fn call(
        &self,
        method: &str,
        registry: &str,
        repo: &str,
        kind: Kind,
        reference: &str,
        accept: Option<&str>,
        range: Option<&str>,
    ) -> Result<Response<Incoming>, UpstreamError> {
        let what = match kind {
            Kind::Blob => "blobs",
            Kind::Manifest => "manifests",
        };
        let url = format!("{}/v2/{repo}/{what}/{reference}", self.base(registry));
        let cached = {
            let g = self.tokens.lock().unwrap();
            g.get(&(registry.to_string(), repo.to_string()))
                .filter(|(_, exp)| *exp > Instant::now())
                .map(|(t, _)| t.clone())
        };
        let mut token = cached;
        let mut tried_auth = false;
        let mut resp;
        loop {
            resp = self
                .send(method, &url, token.as_deref(), accept, range)
                .await?;
            if resp.status() == StatusCode::UNAUTHORIZED {
                if tried_auth {
                    return Err(UpstreamError::NotPublic);
                }
                tried_auth = true;
                let challenge = resp
                    .headers()
                    .get("www-authenticate")
                    .and_then(|v| v.to_str().ok())
                    .unwrap_or("")
                    .to_string();
                token = Some(self.anonymous_token(registry, repo, &challenge).await?);
                continue;
            }
            break;
        }
        // follow redirects (blobs usually redirect to a CDN); never send the token elsewhere
        let mut hops = 0;
        let origin_host = url.split('/').nth(2).unwrap_or("").to_string();
        let mut cur_url = url.clone();
        while resp.status().is_redirection() && hops < 5 {
            hops += 1;
            let Some(loc) = resp.headers().get("location").and_then(|v| v.to_str().ok()) else {
                break;
            };
            let next = resolve_url(&cur_url, loc);
            let host = next.split('/').nth(2).unwrap_or("").to_string();
            let tok = if host == origin_host {
                token.as_deref()
            } else {
                None
            };
            resp = self.send(method, &next, tok, accept, range).await?;
            cur_url = next;
        }
        match resp.status() {
            StatusCode::OK | StatusCode::PARTIAL_CONTENT => Ok(resp),
            StatusCode::NOT_FOUND => Err(UpstreamError::NotFound),
            StatusCode::UNAUTHORIZED | StatusCode::FORBIDDEN => Err(UpstreamError::NotPublic),
            s => Err(UpstreamError::Status(s.as_u16())),
        }
    }

    /// Resolve a tag to a digest with a small HEAD request.
    pub async fn resolve_tag(
        &self,
        registry: &str,
        repo: &str,
        tag: &str,
        accept: Option<&str>,
    ) -> Result<TagInfo, UpstreamError> {
        let accept = accept.unwrap_or(MANIFEST_ACCEPT);
        let resp = self
            .call(
                "HEAD",
                registry,
                repo,
                Kind::Manifest,
                tag,
                Some(accept),
                None,
            )
            .await?;
        let h = resp.headers();
        let digest = h
            .get("docker-content-digest")
            .and_then(|v| v.to_str().ok())
            .and_then(crate::util::parse_digest);
        let content_type = h
            .get("content-type")
            .and_then(|v| v.to_str().ok())
            .map(String::from);
        let content_length = h
            .get("content-length")
            .and_then(|v| v.to_str().ok())
            .and_then(|v| v.parse().ok());
        if let Some(d) = digest {
            return Ok(TagInfo {
                digest: d,
                content_type,
                content_length,
            });
        }
        // Some registries omit the digest header on HEAD: fetch the manifest and hash it.
        let resp = self
            .call(
                "GET",
                registry,
                repo,
                Kind::Manifest,
                tag,
                Some(accept),
                None,
            )
            .await?;
        let body = tokio::time::timeout(Duration::from_secs(30), resp.into_body().collect())
            .await
            .map_err(|_| UpstreamError::Unreachable("timeout".into()))?
            .map_err(|e| UpstreamError::Failed(e.to_string()))?
            .to_bytes();
        if body.len() > 4 * 1024 * 1024 {
            return Err(UpstreamError::Failed("manifest too large".into()));
        }
        Ok(TagInfo {
            digest: crate::util::sha256_hex(&body),
            content_type,
            content_length: Some(body.len() as u64),
        })
    }

    /// Download a blob or manifest by digest into `ing`. Does not verify; the caller finishes
    /// the ingest, which does.
    #[allow(clippy::too_many_arguments)]
    pub async fn fetch_into(
        &self,
        registry: &str,
        repo: &str,
        kind: Kind,
        hash: &str,
        accept: Option<&str>,
        ing: &mut Ingest,
        stall: Duration,
    ) -> Result<u64, UpstreamError> {
        let offset = ing.offset();
        let range = if offset > 0 {
            Some(format!("bytes={offset}-"))
        } else {
            None
        };
        let reference = format!("sha256:{hash}");
        let accept = if kind == Kind::Manifest {
            Some(accept.unwrap_or(MANIFEST_ACCEPT))
        } else {
            None
        };
        let resp = self
            .call(
                "GET",
                registry,
                repo,
                kind,
                &reference,
                accept,
                range.as_deref(),
            )
            .await?;
        if resp.status() == StatusCode::OK && offset > 0 {
            ing.restart()
                .await
                .map_err(|e| UpstreamError::Failed(e.to_string()))?;
        }
        let len = resp
            .headers()
            .get("content-length")
            .and_then(|v| v.to_str().ok())
            .and_then(|v| v.parse::<u64>().ok());
        ing.set_total(len.map(|l| l + ing.offset()));
        let mut body = resp.into_body();
        let mut got = 0u64;
        loop {
            let frame = tokio::time::timeout(stall, body.frame())
                .await
                .map_err(|_| UpstreamError::Unreachable("registry stalled".into()))?;
            match frame {
                None => break,
                Some(Err(e)) => return Err(UpstreamError::Unreachable(e.to_string())),
                Some(Ok(f)) => {
                    if let Ok(d) = f.into_data() {
                        got += d.len() as u64;
                        ing.write(&d).await.map_err(|e| match e {
                            StoreError::TooLarge { limit } => {
                                UpstreamError::Failed(format!("too large (limit {limit})"))
                            }
                            e => UpstreamError::Failed(e.to_string()),
                        })?;
                    }
                }
            }
        }
        Ok(got)
    }
}

fn resolve_url(base: &str, loc: &str) -> String {
    if loc.starts_with("http://") || loc.starts_with("https://") {
        return loc.to_string();
    }
    let scheme_end = base.find("://").map(|i| i + 3).unwrap_or(0);
    let host_end = base[scheme_end..]
        .find('/')
        .map(|i| i + scheme_end)
        .unwrap_or(base.len());
    if loc.starts_with('/') {
        format!("{}{}", &base[..host_end], loc)
    } else {
        let dir_end = base.rfind('/').unwrap_or(host_end);
        format!("{}/{}", &base[..dir_end], loc)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn challenge_parsing() {
        let (s, p) = parse_challenge(
            "Bearer realm=\"https://auth.example.com/token\",service=\"registry.example.com\",scope=\"repository:library/alpine:pull\"",
        )
        .unwrap();
        assert_eq!(s, "bearer");
        assert_eq!(p["realm"], "https://auth.example.com/token");
        assert_eq!(p["service"], "registry.example.com");
        assert_eq!(p["scope"], "repository:library/alpine:pull");
        let (s, _) = parse_challenge("Basic realm=\"x\"").unwrap();
        assert_eq!(s, "basic");
    }

    #[test]
    fn registry_names() {
        assert_eq!(canonical_registry("Index.Docker.io"), "docker.io");
        assert_eq!(canonical_registry("GHCR.io"), "ghcr.io");
        assert_eq!(api_host("docker.io"), "registry-1.docker.io");
    }

    #[test]
    fn url_resolution() {
        assert_eq!(resolve_url("http://a/b/c", "/x/y"), "http://a/x/y");
        assert_eq!(resolve_url("http://a/b/c", "d"), "http://a/b/d");
        assert_eq!(resolve_url("http://a/b", "https://z/q"), "https://z/q");
    }
}
