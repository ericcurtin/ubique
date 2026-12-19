//! HTTP plumbing shared by the peer, mirror and control listeners.

use bytes::Bytes;
use http_body_util::combinators::UnsyncBoxBody;
use http_body_util::{BodyExt, Empty, Full, StreamBody};
use hyper::body::{Frame, Incoming};
use hyper::server::conn::http1;
use hyper::service::service_fn;
use hyper::{Request, Response, StatusCode};
use hyper_util::rt::{TokioIo, TokioTimer};
use std::future::Future;
use std::io;
use std::net::{IpAddr, SocketAddr};
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::net::TcpListener;
use tokio::sync::watch;
use tokio_rustls::TlsAcceptor;

pub type Body = UnsyncBoxBody<Bytes, io::Error>;

pub fn server_header() -> String {
    format!("ubique/{}", env!("CARGO_PKG_VERSION"))
}

pub fn full(b: impl Into<Bytes>) -> Body {
    Full::new(b.into())
        .map_err(|never| match never {})
        .boxed_unsync()
}

pub fn empty() -> Body {
    Empty::<Bytes>::new()
        .map_err(|never| match never {})
        .boxed_unsync()
}

pub fn stream_body<S>(s: S) -> Body
where
    S: futures_util::Stream<Item = Result<Frame<Bytes>, io::Error>> + Send + 'static,
{
    StreamBody::new(s).boxed_unsync()
}

pub fn builder(status: StatusCode) -> hyper::http::response::Builder {
    Response::builder()
        .status(status)
        .header("server", server_header())
}

pub fn text(status: StatusCode, msg: &str) -> Response<Body> {
    builder(status)
        .header("content-type", "text/plain; charset=utf-8")
        .body(full(format!("{msg}\n")))
        .unwrap()
}

pub fn json_response(status: StatusCode, v: &serde_json::Value) -> Response<Body> {
    builder(status)
        .header("content-type", "application/json")
        .body(full(serde_json::to_vec(v).unwrap_or_default()))
        .unwrap()
}

pub fn html(status: StatusCode, body: String) -> Response<Body> {
    builder(status)
        .header("content-type", "text/html; charset=utf-8")
        .header("cache-control", "no-store")
        .body(full(body))
        .unwrap()
}

/// Private, link-local or loopback address (the default population of allowed clients).
pub fn is_private_client(ip: IpAddr) -> bool {
    match ip.to_canonical() {
        IpAddr::V4(a) => a.is_loopback() || a.is_private() || a.is_link_local(),
        IpAddr::V6(a) => {
            let s = a.segments()[0];
            a.is_loopback() || (s & 0xfe00) == 0xfc00 || (s & 0xffc0) == 0xfe80
        }
    }
}

pub fn is_loopback(ip: IpAddr) -> bool {
    ip.to_canonical().is_loopback()
}

/// Accept connections and run `handler` for each request until `shutdown` flips.
pub async fn serve<H, Fut>(
    listener: TcpListener,
    tls: Option<TlsAcceptor>,
    mut shutdown: watch::Receiver<bool>,
    header_timeout: Duration,
    max_buf: usize,
    handler: H,
) where
    H: Fn(SocketAddr, Request<Incoming>) -> Fut + Clone + Send + Sync + 'static,
    Fut: Future<Output = Response<Body>> + Send + 'static,
{
    loop {
        let (tcp, remote) = tokio::select! {
            r = listener.accept() => match r {
                Ok(x) => x,
                Err(_) => { tokio::time::sleep(Duration::from_millis(50)).await; continue; }
            },
            _ = shutdown.changed() => return,
        };
        let _ = tcp.set_nodelay(true);
        let handler = handler.clone();
        let tls = tls.clone();
        let mut sd = shutdown.clone();
        tokio::spawn(async move {
            let svc = service_fn(move |req| {
                let h = handler.clone();
                async move { Ok::<_, std::convert::Infallible>(h(remote, req).await) }
            });
            let mut b = http1::Builder::new();
            b.timer(TokioTimer::new())
                .header_read_timeout(header_timeout)
                .max_buf_size(max_buf.max(8192))
                .keep_alive(true);
            match tls {
                Some(acc) => {
                    let hs = tokio::time::timeout(header_timeout, acc.accept(tcp)).await;
                    let Ok(Ok(stream)) = hs else { return };
                    let conn = b.serve_connection(TokioIo::new(stream), svc);
                    tokio::pin!(conn);
                    tokio::select! {
                        _ = conn.as_mut() => {}
                        _ = sd.changed() => {}
                    }
                }
                None => {
                    let conn = b.serve_connection(TokioIo::new(tcp), svc);
                    tokio::pin!(conn);
                    tokio::select! {
                        _ = conn.as_mut() => {}
                        _ = sd.changed() => {}
                    }
                }
            }
        });
    }
}

/// A token bucket shared by all uploads.
pub struct RateLimiter {
    rate: u64,
    next: tokio::sync::Mutex<Instant>,
}

impl RateLimiter {
    pub fn new(bytes_per_sec: u64) -> Option<Arc<RateLimiter>> {
        if bytes_per_sec == 0 {
            None
        } else {
            Some(Arc::new(RateLimiter {
                rate: bytes_per_sec,
                next: tokio::sync::Mutex::new(Instant::now()),
            }))
        }
    }

    pub async fn acquire(&self, n: usize) {
        let wait = {
            let mut g = self.next.lock().await;
            let now = Instant::now();
            if *g < now {
                *g = now;
            }
            *g += Duration::from_secs_f64(n as f64 / self.rate as f64);
            g.saturating_duration_since(now + Duration::from_millis(100))
        };
        if !wait.is_zero() {
            tokio::time::sleep(wait).await;
        }
    }
}

/// Parse a single `bytes=a-b` range against a length. Err(()) means unsatisfiable;
/// Ok(None) means no usable range header (serve everything).
#[allow(clippy::result_unit_err)]
pub fn parse_range(header: Option<&str>, len: u64) -> Result<Option<(u64, u64)>, ()> {
    let Some(h) = header else { return Ok(None) };
    let Some(spec) = h.trim().strip_prefix("bytes=") else {
        return Ok(None);
    };
    if spec.contains(',') {
        return Ok(None);
    }
    let Some((a, b)) = spec.split_once('-') else {
        return Ok(None);
    };
    let (start, end) = if a.is_empty() {
        let n: u64 = b.parse().map_err(|_| ())?;
        if n == 0 {
            return Err(());
        }
        (len.saturating_sub(n), len.saturating_sub(1))
    } else {
        let s: u64 = match a.parse() {
            Ok(s) => s,
            Err(_) => return Ok(None),
        };
        let e: u64 = if b.is_empty() {
            len.saturating_sub(1)
        } else {
            match b.parse() {
                Ok(e) => e,
                Err(_) => return Ok(None),
            }
        };
        (s, e.min(len.saturating_sub(1)))
    };
    if len == 0 || start >= len || start > end {
        return Err(());
    }
    Ok(Some((start, end)))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ranges() {
        assert_eq!(parse_range(None, 10), Ok(None));
        assert_eq!(parse_range(Some("bytes=2-5"), 10), Ok(Some((2, 5))));
        assert_eq!(parse_range(Some("bytes=2-"), 10), Ok(Some((2, 9))));
        assert_eq!(parse_range(Some("bytes=-3"), 10), Ok(Some((7, 9))));
        assert_eq!(parse_range(Some("bytes=2-500"), 10), Ok(Some((2, 9))));
        assert_eq!(parse_range(Some("bytes=10-"), 10), Err(()));
        assert_eq!(parse_range(Some("bytes=0-1,4-5"), 10), Ok(None));
        assert_eq!(parse_range(Some("items=1-2"), 10), Ok(None));
    }

    #[test]
    fn private_ranges() {
        assert!(is_private_client("10.1.2.3".parse().unwrap()));
        assert!(is_private_client("192.168.1.5".parse().unwrap()));
        assert!(is_private_client("172.17.0.2".parse().unwrap()));
        assert!(is_private_client("169.254.1.1".parse().unwrap()));
        assert!(is_private_client("::1".parse().unwrap()));
        assert!(is_private_client("fd00::1".parse().unwrap()));
        assert!(is_private_client("fe80::1".parse().unwrap()));
        assert!(is_private_client("::ffff:192.168.1.1".parse().unwrap()));
        assert!(!is_private_client("8.8.8.8".parse().unwrap()));
        assert!(!is_private_client("2001:db8::1".parse().unwrap()));
    }
}
