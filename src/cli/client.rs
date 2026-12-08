use std::path::{Path, PathBuf};

use anyhow::{bail, Context, Result};
use bytes::Bytes;
use http_body_util::{BodyExt, Full};
use hyper::http::header::{CONTENT_TYPE, HOST};
use hyper::http::{Method, Request, Uri};
use hyper_util::rt::TokioIo;
use serde::de::DeserializeOwned;
use serde_json::Value;
use tokio::net::UnixStream;

use crate::config::Config;

pub struct AdminClient {
    socket: PathBuf,
}

impl AdminClient {
    pub fn new(socket: PathBuf) -> Self {
        Self { socket }
    }

    pub fn socket(&self) -> &Path {
        &self.socket
    }

    async fn request<T: DeserializeOwned>(
        &self,
        method: Method,
        path: &str,
        body: Option<Value>,
    ) -> Result<T> {
        let stream = UnixStream::connect(&self.socket).await.with_context(|| {
            format!(
                "cannot connect to gateway management socket {}; start the gateway with \
                 `upx start`, or point the CLI at the gateway config with `--config`",
                self.socket.display()
            )
        })?;
        let (mut sender, connection) = hyper::client::conn::http1::handshake(TokioIo::new(stream))
            .await
            .context("failed to perform management HTTP handshake")?;
        tokio::spawn(async move {
            let _ = connection.await;
        });

        let uri: Uri = path
            .parse()
            .with_context(|| format!("invalid management request path: {path}"))?;
        let payload = body
            .as_ref()
            .map(serde_json::to_vec)
            .transpose()?
            .unwrap_or_default();
        let mut builder = Request::builder()
            .method(method)
            .uri(uri)
            .header(HOST, "localhost");
        if body.is_some() {
            builder = builder.header(CONTENT_TYPE, "application/json");
        }
        let request = builder
            .body(Full::new(Bytes::from(payload)))
            .context("failed to build management request")?;

        let response = tokio::time::timeout(
            std::time::Duration::from_secs(15),
            sender.send_request(request),
        )
        .await
        .context("management request timed out")?
        .context("management request failed")?;

        let status = response.status();
        let bytes = response
            .into_body()
            .collect()
            .await
            .context("failed to read management response")?
            .to_bytes();
        if !status.is_success() {
            let message = serde_json::from_slice::<Value>(&bytes)
                .ok()
                .and_then(|value| {
                    value
                        .get("error")
                        .and_then(Value::as_str)
                        .map(str::to_string)
                })
                .unwrap_or_else(|| String::from_utf8_lossy(&bytes).trim().to_string());
            bail!("gateway returned {}: {}", status.as_u16(), message);
        }
        let value = serde_json::from_slice::<T>(&bytes).with_context(|| {
            format!(
                "gateway returned an invalid JSON response (HTTP {})",
                status.as_u16()
            )
        })?;
        Ok(value)
    }

    pub async fn get<T: DeserializeOwned>(&self, path: &str) -> Result<T> {
        self.request(Method::GET, path, None).await
    }

    pub async fn post<T: DeserializeOwned>(&self, path: &str, body: Value) -> Result<T> {
        self.request(Method::POST, path, Some(body)).await
    }

    pub async fn post_empty<T: DeserializeOwned>(&self, path: &str) -> Result<T> {
        self.request(Method::POST, path, Some(Value::Object(Default::default())))
            .await
    }

    pub async fn delete<T: DeserializeOwned>(&self, path: &str, body: Value) -> Result<T> {
        self.request(Method::DELETE, path, Some(body)).await
    }
}

pub fn resolve_socket(config_path: &Path, socket: Option<&Path>) -> Result<PathBuf> {
    if let Some(socket) = socket {
        return Ok(socket.to_path_buf());
    }
    let config = Config::load(config_path)?;
    Ok(config.socket_path(config_path))
}

/// Fetch `/status` over the management socket with a blocking client.
///
/// Used by process lifecycle commands, which run outside the async runtime.
#[cfg(unix)]
pub fn fetch_status(socket: &Path) -> Result<crate::management::StatusResponse> {
    use std::io::{Read, Write};
    use std::os::unix::net::UnixStream;
    use std::time::Duration;

    let mut stream = UnixStream::connect(socket)
        .with_context(|| format!("cannot connect to {}", socket.display()))?;
    stream.set_read_timeout(Some(Duration::from_secs(2)))?;
    stream.set_write_timeout(Some(Duration::from_secs(2)))?;
    stream
        .write_all(b"GET /status HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n")
        .context("failed to send management request")?;
    let mut response = String::new();
    stream
        .read_to_string(&mut response)
        .context("failed to read management response")?;
    let (headers, body) = response
        .split_once("\r\n\r\n")
        .context("malformed management response")?;
    let status_line = headers.lines().next().unwrap_or_default();
    if !status_line.contains(" 200 ") {
        bail!("management API returned {status_line}");
    }
    serde_json::from_str(body.trim()).context("invalid management status JSON")
}

#[cfg(not(unix))]
pub fn fetch_status(_socket: &Path) -> Result<crate::management::StatusResponse> {
    bail!("gateway management requires Unix domain sockets")
}

pub fn encode_query(value: &str) -> String {
    let mut out = String::with_capacity(value.len());
    for byte in value.as_bytes() {
        match *byte {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'.' | b'_' | b'~' => {
                out.push(*byte as char);
            }
            other => {
                out.push('%');
                out.push_str(&format!("{other:02X}"));
            }
        }
    }
    out
}
