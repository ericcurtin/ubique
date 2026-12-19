//! Client for the local control API (what the CLI uses to talk to the daemon).

use crate::http::Body;
use bytes::Bytes;
use futures_util::stream;
use http_body_util::BodyExt;
use hyper::body::Frame;
use hyper::{Request, StatusCode};
use hyper_util::rt::TokioIo;
use std::net::SocketAddr;
use std::path::Path;
use tokio::io::AsyncReadExt;

pub struct ControlClient {
    pub addr: SocketAddr,
    pub token: Option<String>,
}

pub struct ControlReply {
    pub status: StatusCode,
    pub body: Bytes,
}

impl ControlReply {
    pub fn json(&self) -> Result<serde_json::Value, String> {
        serde_json::from_slice(&self.body).map_err(|e| e.to_string())
    }
    pub fn text(&self) -> String {
        String::from_utf8_lossy(&self.body).trim().to_string()
    }
}

impl ControlClient {
    pub fn from_config(
        cfg: &crate::config::Config,
        state_dir: &Path,
    ) -> Result<ControlClient, String> {
        use std::net::ToSocketAddrs;
        let addr = cfg
            .control
            .listen
            .to_socket_addrs()
            .map_err(|e| format!("control.listen: {e}"))?
            .next()
            .ok_or("control.listen: no address")?;
        let token = std::fs::read_to_string(state_dir.join("control.token"))
            .ok()
            .map(|t| t.trim().to_string());
        Ok(ControlClient { addr, token })
    }

    pub async fn request(
        &self,
        method: &str,
        path: &str,
        body: Option<&Path>,
    ) -> Result<ControlReply, String> {
        let tcp = tokio::time::timeout(
            std::time::Duration::from_secs(3),
            tokio::net::TcpStream::connect(self.addr),
        )
        .await
        .map_err(|_| format!("daemon at {} did not answer", self.addr))?
        .map_err(|e| {
            format!(
                "cannot reach the daemon at {}: {e} (is it running?)",
                self.addr
            )
        })?;
        let (mut sender, conn) = hyper::client::conn::http1::handshake(TokioIo::new(tcp))
            .await
            .map_err(|e| e.to_string())?;
        tokio::spawn(async move {
            let _ = conn.await;
        });
        let mut b = Request::builder()
            .method(method)
            .uri(path)
            .header("host", format!("localhost:{}", self.addr.port()));
        if let Some(t) = &self.token {
            b = b.header("authorization", format!("Bearer {t}"));
        }
        let body: Body = match body {
            Some(p) => {
                let f = tokio::fs::File::open(p)
                    .await
                    .map_err(|e| format!("{}: {e}", p.display()))?;
                let s = stream::unfold(f, |mut f| async move {
                    let mut buf = vec![0u8; 256 * 1024];
                    match f.read(&mut buf).await {
                        Ok(0) => None,
                        Ok(n) => {
                            buf.truncate(n);
                            Some((Ok(Frame::data(Bytes::from(buf))), f))
                        }
                        Err(e) => Some((Err(e), f)),
                    }
                });
                crate::http::stream_body(s)
            }
            None => crate::http::empty(),
        };
        let req = b.body(body).map_err(|e| e.to_string())?;
        let resp = sender.send_request(req).await.map_err(|e| e.to_string())?;
        let status = resp.status();
        let body = resp
            .into_body()
            .collect()
            .await
            .map_err(|e| e.to_string())?
            .to_bytes();
        Ok(ControlReply { status, body })
    }
}
