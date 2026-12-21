//! Authenticated JSON calls to the NoMac control plane.
//!
//! The bearer key belongs to one origin. Neither redirects nor caller-supplied
//! URLs may determine where it goes. Transfer links carry their own credentials
//! and must be handled separately.

use anyhow::{Context, Result, anyhow, ensure};
use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
use serde_json::Value;
use std::{fs, io::Read, path::Path, time::Duration};
use ureq::http::{Method, Request, StatusCode};

/// A session or job ID occupies exactly one path segment. Don't allow it to
/// change the resource or add query parameters, even if the API supplied it.
pub(super) fn valid_id(id: &str) -> bool {
    !id.is_empty()
        && id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_'))
}

/// Validate the ID before constructing the common prefix for session calls.
pub(super) fn session(id: &str) -> Result<String> {
    ensure!(valid_id(id), "invalid NoMac session ID");
    Ok(format!("/mac/sessions/{id}"))
}

/// Deliberately has no Debug implementation. The bearer key lives for the
/// command's lifetime so every poll can reuse the same authenticated client.
pub(super) struct Api {
    agent: ureq::Agent,
    pub(super) base: String,
    key: String,
}

impl Api {
    /// Read only the kd credential file. An empty HOME would look for a key
    /// relative to the working directory, which might be an untrusted checkout.
    pub(super) fn new() -> Result<Self> {
        let home = std::env::var_os("HOME")
            .filter(|h| !h.is_empty())
            .context("HOME is unset")?;
        Self::from_file(
            &Path::new(&home).join(".config/kd/nomac.key"),
            "https://nomac.app/api/v1",
        )
    }

    /// Inject both the key path and service origin so tests can exercise the
    /// actual HTTP client without an account or a process-wide override.
    fn from_file(path: &Path, base: &str) -> Result<Self> {
        let file =
            fs::read_to_string(path).with_context(|| format!("reading {}", path.display()))?;
        let key = file.trim();
        ensure!(
            !key.is_empty() && key.bytes().all(|b| b.is_ascii_graphic()),
            "invalid API key in {}",
            path.display()
        );
        let config = ureq::Agent::config_builder()
            .http_status_as_error(false)
            .max_redirects(0)
            // A long poll can legitimately take 50 seconds before any reply.
            .timeout_global(Some(Duration::from_secs(75)));
        #[cfg(test)]
        let config = config.proxy(None);
        Ok(Self {
            agent: config.build().into(),
            base: base.into(),
            key: key.into(),
        })
    }

    pub(super) fn get(&self, path: &str) -> Result<Value> {
        self.request(Method::GET, path, None, None)
    }

    /// No blind retries here. An input event could already have reached the
    /// desktop when the connection drops.
    pub(super) fn post(&self, path: &str, body: &Value) -> Result<Value> {
        self.request(Method::POST, path, Some(body), None)
    }

    pub(super) fn delete(&self, path: &str) -> Result<Value> {
        self.request(Method::DELETE, path, None, None)
    }

    /// Starting a Mac or submitting a job can succeed even if we never see
    /// the reply. Generate one key per operation, before the retry boundary.
    pub(super) fn post_once(&self, path: &str, body: &Value) -> Result<Value> {
        let mut bytes = [0; 16];
        fs::File::open("/dev/urandom")?.read_exact(&mut bytes)?;
        self.request(
            Method::POST,
            path,
            Some(body),
            Some(&URL_SAFE_NO_PAD.encode(bytes)),
        )
    }

    /// Replay at most once on a lost response or transient gateway failure,
    /// and only for reads and operations covered by NoMac's idempotency contract.
    fn request(
        &self,
        method: Method,
        path: &str,
        body: Option<&Value>,
        key: Option<&str>,
    ) -> Result<Value> {
        ensure!(path.starts_with("/mac/"), "invalid NoMac API path");
        let payload = body
            .map(serde_json::to_vec)
            .transpose()?
            .unwrap_or_default();
        let send = || -> Result<_, ureq::Error> {
            let mut req = Request::builder()
                .method(method.clone())
                .uri(format!("{}{path}", self.base))
                .header("Authorization", format!("Bearer {}", self.key));
            if body.is_some() {
                req = req.header("Content-Type", "application/json");
            }
            if let Some(key) = key {
                req = req.header("Idempotency-Key", key);
            }
            let mut response = if body.is_some() {
                self.agent.run(req.body(payload.as_slice())?)?
            } else {
                self.agent.run(req.body(())?)?
            };
            // Allow for base64 job output and screenshots, but cap a broken server.
            let data = response
                .body_mut()
                .with_config()
                .limit(16 * 1024 * 1024)
                .read_to_vec()?;
            Ok((response.status(), data))
        };
        let first = send();
        let retry = matches!(
            &first,
            Err(_)
                | Ok((
                    StatusCode::BAD_GATEWAY
                        | StatusCode::SERVICE_UNAVAILABLE
                        | StatusCode::GATEWAY_TIMEOUT,
                    _
                ))
        );
        let result = if retry && (method == Method::GET || key.is_some()) {
            send()
        } else {
            first
        };

        // Neither ureq errors nor free-form API messages are safe to display.
        // Either can contain request data, including a credential or signed URL.
        let (status, data) = result.map_err(|e| match e {
            ureq::Error::Timeout(_) => anyhow!("NoMac {method} timed out"),
            _ => anyhow!("NoMac {method} transport error"),
        })?;
        if !status.is_success() {
            let error = serde_json::from_slice::<Value>(&data).unwrap_or_default();
            let code = error
                .pointer("/error/code")
                .and_then(Value::as_str)
                .filter(|s| {
                    !s.contains(&self.key)
                        && !s.starts_with("nmk_")
                        && s.len() <= 80
                        && s.bytes().all(|b| b.is_ascii_lowercase() || b == b'_')
                })
                .unwrap_or("unknown_error");
            anyhow::bail!("NoMac {method} HTTP {status} ({code})");
        }
        serde_json::from_slice(&data)
            .map_err(|_| anyhow!("invalid JSON in NoMac {method} response"))
    }
}

#[cfg(test)]
pub(super) mod tests {
    use super::*;
    use serde_json::json;
    use std::io::{BufRead, BufReader, Write};
    use std::net::TcpListener;

    /// Exercise the wire format without contacting NoMac or relying on the
    /// user's proxy and key. Close after every response to test fresh requests.
    fn server(replies: Vec<&'static str>) -> (Api, std::thread::JoinHandle<Vec<String>>) {
        serve(|_| replies.into_iter().map(Vec::from).collect())
    }

    /// Transfer responses can include the loopback URL itself and binary
    /// archive data. Build the script after binding the ephemeral port.
    pub(in super::super) fn serve(
        responses: impl FnOnce(&str) -> Vec<Vec<u8>>,
    ) -> (Api, std::thread::JoinHandle<Vec<String>>) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let key = tempfile::NamedTempFile::new().unwrap();
        fs::write(key.path(), "  test-credential\n").unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let api = Api::from_file(key.path(), &base).unwrap();
        let replies = responses(&base);
        let worker = std::thread::spawn(move || {
            let mut requests = Vec::new();
            for reply in replies {
                let (mut socket, _) = listener.accept().unwrap();
                let mut reader = BufReader::new(&socket);
                let mut headers = String::new();
                while !headers.ends_with("\r\n\r\n") {
                    assert!(reader.read_line(&mut headers).unwrap() > 0);
                }
                let length = headers
                    .to_ascii_lowercase()
                    .lines()
                    .find_map(|line| {
                        line.strip_prefix("content-length: ")
                            .map(|s| s.parse().unwrap())
                    })
                    .unwrap_or(0);
                let mut body = vec![0; length];
                reader.read_exact(&mut body).unwrap();
                requests.push(headers + &String::from_utf8(body).unwrap());
                socket.write_all(b"HTTP/1.1 ").unwrap();
                socket.write_all(&reply).unwrap();
            }
            requests
        });
        (api, worker)
    }

    /// A second POST after a lost reply must identify the original operation.
    /// A new key on retry could provision a second billable Mac.
    #[test]
    fn lost_reply_reuses_key_and_body() {
        let (api, worker) = server(vec![
            "502 Bad Gateway\r\nContent-Length: 0\r\n\r\n",
            "200 OK\r\nContent-Length: 2\r\n\r\n{}",
        ]);
        api.post_once("/mac/sessions", &json!({"test":true}))
            .unwrap();
        let requests = worker.join().unwrap();
        assert_eq!(requests[0], requests[1]);
        let request = requests[0].to_lowercase();
        assert!(request.contains("authorization: bearer test-credential\r\n"));
        assert!(request.contains("idempotency-key: "));
        assert!(request.ends_with(r#"{"test":true}"#));
    }

    /// An ambiguous failure can mean a side effect already happened. Without
    /// an idempotency key the next request must be the caller's explicit poll.
    #[test]
    fn never_replay_unkeyed_mutations() {
        let (api, worker) = server(vec![
            "502 Bad Gateway\r\nContent-Length: 0\r\n\r\n",
            "200 OK\r\nContent-Length: 2\r\n\r\n{}",
        ]);
        api.post("/mac/sessions/example/input", &json!({}))
            .unwrap_err();
        api.get("/mac/sessions/example").unwrap();
        assert!(worker.join().unwrap()[1].starts_with("GET "));
    }

    /// A backend can quote a request in its message. Retain the error code
    /// for diagnosis without exposing any echoed secrets in the error chain.
    #[test]
    fn error_reports_code_only() {
        let (api, worker) = server(vec![
            "409 Conflict\r\nConnection: close\r\n\r\n{\"error\":{\"code\":\"confirm_required\",\"message\":\"test-credential\"}}",
        ]);
        let error = api.delete("/mac/sessions/example").unwrap_err();
        assert_eq!(
            format!("{error:#}"),
            "NoMac DELETE HTTP 409 Conflict (confirm_required)"
        );
        worker.join().unwrap();
    }

    /// An ID cannot switch endpoints or add a destructive confirmation query.
    #[test]
    fn validate_session_segment() {
        assert_eq!(session("mac_1-A").unwrap(), "/mac/sessions/mac_1-A");
        for id in ["", "..", "/", "%2f", "id?confirm=true"] {
            assert!(session(id).is_err());
        }
    }
}
