//! Tests' HTTP servers: a local port, a whole request read (headers, then
//! the body by its length), and the reply a test's handler gives. One per
//! connection (`connection: close`), as reqwest then opens a new one. The
//! fakes of Tesla (`fleet.rs`), Home Assistant (`ha.rs`), GitHub
//! (`update.rs`) and key hosts (`appkey.rs`) are handlers on it.

use std::future::Future;
use std::sync::Arc;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};

/// A request as the server read it.
#[derive(Clone, Debug)]
pub(crate) struct Request {
    pub(crate) method: String,
    pub(crate) path: String,
    /// Names in lower case.
    headers: Vec<(String, String)>,
    pub(crate) body: String,
}

impl Request {
    /// The header `name` (any case), if sent.
    pub(crate) fn header(&self, name: &str) -> Option<&str> {
        let name = name.to_ascii_lowercase();
        self.headers
            .iter()
            .find(|(key, _)| *key == name)
            .map(|(_, value)| value.as_str())
    }

    /// The `authorization` header, or `""`.
    pub(crate) fn authorization(&self) -> String {
        self.header("authorization").unwrap_or_default().to_string()
    }

    /// The body's form fields.
    pub(crate) fn form(&self) -> Vec<(String, String)> {
        url::form_urlencoded::parse(self.body.as_bytes())
            .into_owned()
            .collect()
    }
}

/// What the server does with a request.
pub(crate) enum Reply {
    Answer {
        status: &'static str,
        headers: Vec<(&'static str, String)>,
        body: Vec<u8>,
    },
    /// The connection closes without an answer.
    Drop,
    /// No answer, ever.
    Hang,
}

impl Reply {
    /// `status` (`"200 OK"`) with `body`.
    pub(crate) fn text(status: &'static str, body: impl Into<Vec<u8>>) -> Self {
        Self::Answer {
            status,
            headers: Vec::new(),
            body: body.into(),
        }
    }

    /// `status` with `value` as JSON.
    pub(crate) fn json(status: &'static str, value: &serde_json::Value) -> Self {
        Self::text(status, value.to_string()).with("content-type", "application/json")
    }

    /// With the header `name: value` too.
    pub(crate) fn with(mut self, name: &'static str, value: impl Into<String>) -> Self {
        if let Self::Answer { headers, .. } = &mut self {
            headers.push((name, value.into()));
        }
        self
    }
}

/// Serves each connection with `connection`, on a local port: its address
/// (`http://127.0.0.1:<port>`). For what a plain request and reply cannot
/// do (Home Assistant's WebSocket); otherwise `serve`.
pub(crate) async fn listen<Connection, Done>(connection: Connection) -> String
where
    Connection: Fn(TcpStream) -> Done + Send + Sync + 'static,
    Done: Future<Output = ()> + Send + 'static,
{
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(async move {
        loop {
            let (stream, _) = listener.accept().await.unwrap();
            tokio::spawn(connection(stream));
        }
    });
    base
}

/// As `listen`, for one connection: then nothing listens there.
pub(crate) async fn listen_once<Done>(
    connection: impl FnOnce(TcpStream) -> Done + Send + 'static,
) -> String
where
    Done: Future<Output = ()> + Send + 'static,
{
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(async move {
        let (stream, _) = listener.accept().await.unwrap();
        drop(listener);
        connection(stream).await;
    });
    base
}

/// Serves every request with `handle`, on a local port: its address.
pub(crate) async fn serve<Handle>(handle: Handle) -> String
where
    Handle: Fn(&Request) -> Reply + Send + Sync + 'static,
{
    let handle = Arc::new(handle);
    listen(move |mut stream| {
        let handle = Arc::clone(&handle);
        async move {
            if let Some(request) = read_request(&mut stream).await {
                answer(&mut stream, handle(&request)).await;
            }
        }
    })
    .await
}

/// An address nothing listens on.
pub(crate) async fn dead_address() -> String {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    format!("http://{}", listener.local_addr().unwrap())
}

/// Reads one request from `stream`: `None` if it closed first.
pub(crate) async fn read_request(stream: &mut TcpStream) -> Option<Request> {
    let mut data = Vec::new();
    let mut buffer = [0; 4096];
    loop {
        if let Some(end) = data.windows(4).position(|w| w == b"\r\n\r\n") {
            let head = String::from_utf8_lossy(&data[..end]).into_owned();
            let mut lines = head.lines();
            let mut first = lines.next()?.split_whitespace();
            let method = first.next()?.to_string();
            let path = first.next()?.to_string();
            let headers: Vec<(String, String)> = lines
                .filter_map(|line| line.split_once(':'))
                .map(|(name, value)| (name.trim().to_ascii_lowercase(), value.trim().to_string()))
                .collect();
            let length = headers
                .iter()
                .find(|(name, _)| name == "content-length")
                .map_or(0, |(_, value)| value.parse::<usize>().unwrap());
            if data.len() >= end + 4 + length {
                let body = String::from_utf8_lossy(&data[end + 4..end + 4 + length]).into_owned();
                return Some(Request {
                    method,
                    path,
                    headers,
                    body,
                });
            }
        }
        let read = stream.read(&mut buffer).await.ok()?;
        if read == 0 {
            return None;
        }
        data.extend_from_slice(&buffer[..read]);
    }
}

/// Answers on `stream` as `reply` says.
pub(crate) async fn answer(stream: &mut TcpStream, reply: Reply) {
    match reply {
        Reply::Answer {
            status,
            headers,
            body,
        } => {
            use std::fmt::Write;
            let mut head = format!("HTTP/1.1 {status}\r\n");
            for (name, value) in headers {
                let _ = write!(head, "{name}: {value}\r\n");
            }
            let _ = write!(
                head,
                "content-length: {}\r\nconnection: close\r\n\r\n",
                body.len()
            );
            // The client may have gone (a test's request dropped).
            let _ = stream.write_all(head.as_bytes()).await;
            let _ = stream.write_all(&body).await;
        }
        Reply::Drop => {}
        Reply::Hang => std::future::pending().await,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::rt;

    /// A body in pieces is read whole, by its length; headers are found
    /// in any case.
    #[cfg_attr(miri, ignore = "needs the network stack")]
    #[test]
    fn a_request_is_read_whole_and_answered() {
        let (text, seen) = rt::test_block_on(async {
            let seen = Arc::new(std::sync::Mutex::new(None));
            let kept = Arc::clone(&seen);
            let base = serve(move |request| {
                *kept.lock().unwrap() = Some(request.clone());
                Reply::text("201 Created", "made").with("x-eel", "1")
            })
            .await;
            let body = "a=1&b=two&".repeat(1000);
            let response = crate::http::client()
                .unwrap()
                .post(format!("{base}/thing"))
                .bearer_auth("t")
                .body(body)
                .send()
                .await
                .unwrap();
            assert_eq!(response.status().as_u16(), 201);
            assert_eq!(response.headers()["x-eel"], "1");
            let text = response.text().await.unwrap();
            let seen = seen.lock().unwrap().clone().unwrap();
            (text, seen)
        });
        assert_eq!(text, "made");
        assert_eq!(seen.method, "POST");
        assert_eq!(seen.path, "/thing");
        assert_eq!(seen.authorization(), "Bearer t");
        assert_eq!(seen.header("AUTHORIZATION"), Some("Bearer t"));
        assert_eq!(seen.body.len(), 10_000);
        assert_eq!(seen.form()[1], ("b".into(), "two".into()));
    }
}
