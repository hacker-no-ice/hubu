use std::{
    io::{Read, Write},
    net::{Shutdown, TcpStream, ToSocketAddrs},
    time::{Duration, Instant},
};

use serde::{Deserialize, Serialize};
use thiserror::Error;

// Resolve is synchronous admission. Leave room for one transport retry
// within the unified MCP's three-second call timeout.
const ADMISSION_TIMEOUT: Duration = Duration::from_secs(1);
const REQUEST_TIMEOUT: Duration = Duration::from_secs(10);

fn remaining(deadline: Instant) -> std::io::Result<Duration> {
    deadline
        .checked_duration_since(Instant::now())
        .filter(|duration| !duration.is_zero())
        .ok_or_else(|| std::io::ErrorKind::TimedOut.into())
}

fn connect(target: &HttpTarget, deadline: Instant) -> std::io::Result<TcpStream> {
    let mut last_error = std::io::ErrorKind::AddrNotAvailable.into();
    for addr in (target.host.as_str(), target.port).to_socket_addrs()? {
        match TcpStream::connect_timeout(&addr, remaining(deadline)?) {
            Ok(stream) => {
                // Set once before writing. On macOS a second setsockopt
                // after the peer's FIN can reject a complete response.
                stream.set_read_timeout(Some(std::time::Duration::from_millis(100)))?;
                stream.set_write_timeout(Some(remaining(deadline)?))?;
                return Ok(stream);
            }
            Err(error) => last_error = error,
        }
    }
    Err(last_error)
}

fn read_response<R: for<'de> Deserialize<'de>>(
    mut stream: TcpStream,
    deadline: Instant,
) -> Result<R, HttpClientError> {
    stream.flush()?;
    stream.shutdown(Shutdown::Write)?;
    let mut raw = Vec::new();
    let mut chunk = [0; 8192];
    loop {
        remaining(deadline)?;
        let count = match stream.read(&mut chunk) {
            Err(e)
                if matches!(
                    e.kind(),
                    std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
                ) =>
            {
                continue
            }
            result => result?,
        };
        remaining(deadline)?;
        if count == 0 {
            break;
        }
        if raw.len() + count > 1024 * 1024 {
            return Err(HttpClientError::InvalidUrl {
                url: "oversized HTTP response".into(),
            });
        }
        raw.extend_from_slice(&chunk[..count]);
    }
    if raw.is_empty() {
        return Err(std::io::Error::from(std::io::ErrorKind::UnexpectedEof).into());
    }
    let raw = std::str::from_utf8(&raw).map_err(|_| HttpClientError::InvalidUrl {
        url: "malformed HTTP response".into(),
    })?;
    let (status, body) = parse_response(raw)?;
    if !(200..300).contains(&status) {
        return Err(HttpClientError::Status {
            status,
            body: body.into(),
        });
    }
    Ok(serde_json::from_str(body)?)
}

#[derive(Debug, Error)]
pub enum HttpClientError {
    #[error("unsupported URL scheme for {url}")]
    UnsupportedScheme { url: String },
    #[error("invalid URL: {url}")]
    InvalidUrl { url: String },
    #[error("HTTP IO error: {0}")]
    Io(#[from] std::io::Error),
    #[error("JSON error: {0}")]
    Json(#[from] serde_json::Error),
    #[error("server returned HTTP {status}: {body}")]
    Status { status: u16, body: String },
}

impl HttpClientError {
    pub(crate) fn executor_credential_invalid(&self) -> bool {
        matches!(self, Self::Status{status:401,body} if
            serde_json::from_str::<serde_json::Value>(body)
                .is_ok_and(|response| response["error_code"] == "executor_credential_invalid"))
    }
}

pub fn post_json<T, R>(url: &str, body: &T) -> Result<R, HttpClientError>
where
    T: Serialize,
    R: for<'de> Deserialize<'de>,
{
    post_json_authenticated(url, body, None)
}

pub fn post_json_authenticated<T, R>(
    url: &str,
    body: &T,
    executor_token: Option<&[u8]>,
) -> Result<R, HttpClientError>
where
    T: Serialize,
    R: for<'de> Deserialize<'de>,
{
    let target = HttpTarget::parse(url, executor_token.is_some())?;
    let body = serde_json::to_string(body)?;
    let authorization = zeroize::Zeroizing::new(authorization_header(executor_token)?);
    let deadline = Instant::now()
        + if target.path.ends_with("/spend/executor/resolve") {
            ADMISSION_TIMEOUT
        } else {
            REQUEST_TIMEOUT
        };
    let mut stream = connect(&target, deadline)?;
    write!(
        stream,
        "POST {} HTTP/1.1\r\nHost: {}\r\n{}Content-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
        target.path,
        target.host_header(),
        authorization.as_str(),
        body.len(),
        body
    )?;
    read_response(stream, deadline)
}

pub fn get_json<R>(url: &str) -> Result<R, HttpClientError>
where
    R: for<'de> Deserialize<'de>,
{
    get_json_authenticated(url, None)
}

pub fn get_json_authenticated<R>(
    url: &str,
    executor_token: Option<&[u8]>,
) -> Result<R, HttpClientError>
where
    R: for<'de> Deserialize<'de>,
{
    let target = HttpTarget::parse(url, executor_token.is_some())?;
    let authorization = zeroize::Zeroizing::new(authorization_header(executor_token)?);
    let deadline = Instant::now() + REQUEST_TIMEOUT;
    let mut stream = connect(&target, deadline)?;
    write!(
        stream,
        "GET {} HTTP/1.1\r\nHost: {}\r\n{}Connection: close\r\n\r\n",
        target.path,
        target.host_header(),
        authorization.as_str(),
    )?;
    read_response(stream, deadline)
}

fn authorization_header(token: Option<&[u8]>) -> Result<String, HttpClientError> {
    let Some(token) = token else {
        return Ok(String::new());
    };
    let token = std::str::from_utf8(token).map_err(|_| HttpClientError::InvalidUrl {
        url: "invalid executor token".into(),
    })?;
    if token.is_empty()
        || token
            .bytes()
            .any(|byte| byte.is_ascii_whitespace() || byte.is_ascii_control())
    {
        return Err(HttpClientError::InvalidUrl {
            url: "invalid executor token".into(),
        });
    }
    Ok(format!("Authorization: Hubu-Executor {token}\r\n"))
}

fn split_head_and_body(raw: &str) -> (&str, &str) {
    raw.split_once("\r\n\r\n")
        .or_else(|| raw.split_once("\n\n"))
        .unwrap_or((raw, ""))
}

fn parse_response(raw: &str) -> Result<(u16, &str), HttpClientError> {
    let (head, body) = split_head_and_body(raw);
    let status = head
        .lines()
        .next()
        .and_then(|line| line.split_whitespace().nth(1))
        .and_then(|status| status.parse::<u16>().ok())
        .ok_or_else(|| HttpClientError::InvalidUrl {
            url: "malformed HTTP response".to_string(),
        })?;
    Ok((status, body))
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct HttpTarget {
    host: String,
    port: u16,
    path: String,
}

impl HttpTarget {
    fn parse(url: &str, authenticated: bool) -> Result<Self, HttpClientError> {
        let rest = url
            .strip_prefix("http://")
            .ok_or_else(|| HttpClientError::UnsupportedScheme { url: url.into() })?;
        let (authority, path) = match rest.split_once('/') {
            Some((authority, path)) => (authority, format!("/{path}")),
            None => (rest, "/".to_string()),
        };
        // Convert to an unbracketed numeric host for the socket API, including
        // the unauthenticated health and version probes on IPv6.
        if let Some(address) = stack_bootstrap::executor_socket(&format!("http://{authority}")) {
            return Ok(Self {
                host: address.ip().to_string(),
                port: address.port(),
                path,
            });
        }
        if authenticated || authority.is_empty() || authority.contains('@') {
            return Err(HttpClientError::InvalidUrl { url: url.into() });
        }
        let (host, port) = match authority.rsplit_once(':') {
            Some((host, port)) => {
                let port = port
                    .parse::<u16>()
                    .map_err(|_| HttpClientError::InvalidUrl { url: url.into() })?;
                (host.to_string(), port)
            }
            None => (authority.to_string(), 80),
        };
        if host.is_empty() {
            return Err(HttpClientError::InvalidUrl { url: url.into() });
        }
        Ok(Self { host, port, path })
    }

    fn host_header(&self) -> String {
        let host = if self.host.contains(':') {
            format!("[{}]", self.host)
        } else {
            self.host.clone()
        };
        if self.port == 80 {
            host
        } else {
            format!("{host}:{}", self.port)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{
        io::{Read, Write},
        net::TcpListener,
        sync::{Arc, Mutex},
        thread,
    };

    #[test]
    fn parses_http_url_with_port_and_path() {
        let target = HttpTarget::parse("http://127.0.0.1:8787/spend/executor/validate", true)
            .expect("url should parse");
        assert_eq!(target.host, "127.0.0.1");
        assert_eq!(target.port, 8787);
        assert_eq!(target.path, "/spend/executor/validate");
    }

    #[test]
    fn executor_transport_rejects_ambiguous_destinations_before_connecting() {
        let endpoint = "http://localhost:8787/spend/executor/claim";
        assert!(HttpTarget::parse(endpoint, true).is_err());
        assert!(HttpTarget::parse(endpoint, false).is_ok());
        for authenticated in [true, false] {
            let target = HttpTarget::parse("http://[::1]:8787/health", authenticated).unwrap();
            assert_eq!(target.host, "::1");
            assert_eq!(target.host_header(), "[::1]:8787");
        }
    }

    #[test]
    fn rejects_userinfo_urls() {
        let error = HttpTarget::parse("http://localhost@vendor.example/spend", false)
            .expect_err("reject url");
        assert!(error.to_string().contains("invalid URL"));
    }

    #[test]
    fn stalled_response_cannot_extend_the_read_deadline() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let client = TcpStream::connect(listener.local_addr().unwrap()).unwrap();
        let (mut peer, _) = listener.accept().unwrap();
        client
            .set_read_timeout(Some(Duration::from_millis(10)))
            .unwrap();
        peer.write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 10\r\n\r\n{")
            .unwrap();
        let result =
            read_response::<serde_json::Value>(client, Instant::now() + Duration::from_millis(50));
        assert!(
            matches!(result, Err(HttpClientError::Io(e)) if e.kind()==std::io::ErrorKind::TimedOut)
        );
    }

    #[test]
    fn authenticated_requests_send_one_executor_header() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        let request = Arc::new(Mutex::new(String::new()));
        let captured = Arc::clone(&request);
        thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            stream
                .read_to_string(&mut captured.lock().unwrap())
                .unwrap();
            stream
                .write_all(
                    b"HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: 11\r\n\r\n{\"ok\":true}",
                )
                .unwrap();
        });
        let value: serde_json::Value = post_json_authenticated(
            &format!("http://{address}/test"),
            &serde_json::json!({}),
            Some(b"secret-token"),
        )
        .unwrap();

        assert_eq!(value, serde_json::json!({"ok": true}));
        assert_eq!(
            request
                .lock()
                .unwrap()
                .matches("Authorization: Hubu-Executor secret-token")
                .count(),
            1
        );
    }
}
