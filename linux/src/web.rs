//! Optional access from a browser on this computer: a small HTTP server that
//! only listens on the loopback interface and needs a private link.

use parking_lot::Mutex;
use std::collections::HashMap;
use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};

use crate::api::{Request, Response};
use crate::service::App;

/// Browsers and systemd resolve every name under .localhost to this computer.
const HOST: &str = "nearo.localhost";
const PORT: u16 = 8765;

#[derive(Default)]
pub struct Web {
    server: Mutex<Option<Server>>,
    problem: Mutex<Option<String>>,
}

struct Server {
    port: u16,
    token: String,
    task: tokio::task::JoinHandle<()>,
}

impl Web {
    /// The address with a name, and the plain one.
    pub fn address(&self) -> Option<(String, String)> {
        self.server.lock().as_ref().map(|s| (format!("http://{HOST}:{}/", s.port), format!("http://127.0.0.1:{}/", s.port)))
    }

    /// The private link. The part after # never leaves the browser.
    pub fn link(&self) -> Option<String> {
        self.server.lock().as_ref().map(|s| format!("http://{HOST}:{}/#{}", s.port, s.token))
    }

    pub fn problem(&self) -> String {
        self.problem.lock().clone().unwrap_or_default()
    }
}

impl App {
    /// Boxed because a request can itself turn web access on or off.
    pub fn set_web_access(self: &Arc<Self>, on: bool) -> Pin<Box<dyn Future<Output = ()> + Send + '_>> {
        Box::pin(self.change_web_access(on))
    }

    async fn change_web_access(self: &Arc<Self>, on: bool) {
        if let Some(server) = self.web.server.lock().take() {
            server.task.abort();
        }
        *self.web.problem.lock() = None;
        if on {
            let listener = match TcpListener::bind(("127.0.0.1", PORT)).await {
                Ok(listener) => Ok(listener),
                Err(_) => TcpListener::bind(("127.0.0.1", 0)).await,
            };
            match listener.and_then(|l| l.local_addr().map(|a| (l, a.port()))) {
                Ok((listener, port)) => {
                    let token = crate::util::token(32);
                    let task = tokio::spawn(serve(self.clone(), listener, port, token.clone()));
                    *self.web.server.lock() = Some(Server { port, token, task });
                }
                Err(error) => *self.web.problem.lock() = Some(format!("Couldn’t start web access: {error}")),
            }
        }
        self.prefs.set("webAccess", on);
        self.touch();
    }
}

async fn serve(app: Arc<App>, listener: TcpListener, port: u16, token: String) {
    let slots = Arc::new(tokio::sync::Semaphore::new(64));
    // Ends every open request when access is turned off.
    let mut clients = tokio::task::JoinSet::new();
    loop {
        let Ok((mut socket, _)) = listener.accept().await else {
            tokio::time::sleep(Duration::from_millis(200)).await;
            continue;
        };
        while clients.try_join_next().is_some() {}
        let Ok(slot) = slots.clone().try_acquire_owned() else { continue };
        let (app, token) = (app.clone(), token.clone());
        clients.spawn(async move {
            let request = tokio::time::timeout(Duration::from_secs(10), read(&mut socket)).await;
            let response = match request {
                Ok(Ok(Some(request))) => answer(&app, &request, port, &token).await,
                Ok(Err(())) => Response::error(400, "Invalid request."),
                _ => return,
            };
            let _ = tokio::time::timeout(Duration::from_secs(30), write(&mut socket, &response)).await;
            drop(slot);
        });
    }
}

async fn answer(app: &Arc<App>, request: &Request, port: u16, token: &str) -> Response {
    let name = format!("{HOST}:{port}");
    let host = request.headers.get("host").map(|h| h.to_lowercase()).unwrap_or_default();
    if request.method == "GET" && request.path == "/" && host == format!("127.0.0.1:{port}") {
        return Response { status: 302, location: Some(format!("http://{name}/")), ..Response::new("text/plain", "") };
    }
    // Checking the name keeps other websites from reaching in through DNS.
    if host != name {
        return Response::error(403, "Host denied.");
    }
    let origin = format!("http://{name}");
    if request.headers.get("origin").is_some_and(|o| *o != origin) {
        return Response::error(403, "Origin denied.");
    }
    if request.method == "GET" {
        if let Some(resource) = crate::api::resource(&request.path, false) {
            return resource;
        }
    }
    let given = request.headers.get("authorization").and_then(|a| a.strip_prefix("Bearer ")).unwrap_or_default();
    if given.len() != token.len() || !openssl::memcmp::eq(given.as_bytes(), token.as_bytes()) {
        return Response::error(401, "Open the private link in Nearo Settings.");
    }
    let is_json = request.headers.get("content-type").is_some_and(|t| t.split(';').next() == Some("application/json"));
    if request.method == "POST" && !(is_json && request.headers.contains_key("origin")) {
        return Response::error(403, "Use the Nearo web interface.");
    }
    crate::api::handle(app, request, false).await
}

/// Reads one request. Nothing means the browser hung up.
async fn read(socket: &mut TcpStream) -> Result<Option<Request>, ()> {
    let mut buffer = Vec::new();
    let head_end = loop {
        if let Some(position) = buffer.windows(4).position(|w| w == b"\r\n\r\n") {
            break position;
        }
        if buffer.len() > 16 * 1024 {
            return Err(());
        }
        if socket.read_buf(&mut buffer).await.map_err(|_| ())? == 0 {
            return Ok(None);
        }
    };
    let head = std::str::from_utf8(&buffer[..head_end]).map_err(|_| ())?;
    let mut lines = head.split("\r\n");
    let mut start = lines.next().unwrap_or_default().split(' ');
    let (method, target) = (start.next().ok_or(())?.to_string(), start.next().ok_or(())?.to_string());
    if !matches!(method.as_str(), "GET" | "POST") || !target.starts_with('/') || target.starts_with("//") {
        return Err(());
    }
    let mut headers = HashMap::new();
    for line in lines {
        let (key, value) = line.split_once(':').ok_or(())?;
        if headers.insert(key.to_lowercase(), value.trim().to_string()).is_some() {
            return Err(());
        }
    }
    if headers.contains_key("transfer-encoding") {
        return Err(());
    }
    let length: usize = headers.get("content-length").map_or(Ok(0), |l| l.parse()).map_err(|_| ())?;
    if length > 128 * 1024 {
        return Err(());
    }
    let mut body = buffer.split_off(head_end + 4);
    while body.len() < length {
        if socket.read_buf(&mut body).await.map_err(|_| ())? == 0 {
            return Ok(None);
        }
    }
    body.truncate(length);
    let (path, query) = split_target(&target);
    Ok(Some(Request { method, path, query, headers, body }))
}

pub fn split_target(target: &str) -> (String, HashMap<String, String>) {
    let (path, query) = target.split_once('?').unwrap_or((target, ""));
    let pairs = query.split('&').filter(|p| !p.is_empty()).map(|pair| {
        let (key, value) = pair.split_once('=').unwrap_or((pair, ""));
        (decode(key), decode(value))
    });
    (path.to_string(), pairs.collect())
}

/// Form encoding: a space is written as +.
fn decode(text: &str) -> String {
    let bytes = text.as_bytes();
    let (mut out, mut index) = (Vec::with_capacity(bytes.len()), 0);
    while index < bytes.len() {
        let code = (bytes[index] == b'%').then(|| text.get(index + 1..index + 3)).flatten();
        match (bytes[index], code.and_then(|c| u8::from_str_radix(c, 16).ok())) {
            (_, Some(byte)) => {
                out.push(byte);
                index += 3;
            }
            (byte, None) => {
                out.push(if byte == b'+' { b' ' } else { byte });
                index += 1;
            }
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

async fn write(socket: &mut TcpStream, response: &Response) -> std::io::Result<()> {
    let reason = match response.status {
        200 => "OK",
        302 => "Found",
        400 => "Bad Request",
        401 => "Unauthorized",
        403 => "Forbidden",
        _ => "Not Found",
    };
    let mut head = format!(
        "HTTP/1.1 {} {reason}\r\nContent-Type: {}\r\nContent-Length: {}\r\nConnection: close\r\nCache-Control: no-store\r\nReferrer-Policy: no-referrer\r\nX-Content-Type-Options: nosniff\r\nContent-Security-Policy: {}\r\n",
        response.status, response.mime, response.body.len(), crate::api::POLICY
    );
    if let Some(location) = &response.location {
        head.push_str(&format!("Location: {location}\r\n"));
    }
    head.push_str("\r\n");
    socket.write_all(head.as_bytes()).await?;
    socket.write_all(&response.body).await?;
    socket.shutdown().await
}

#[cfg(test)]
mod tests {
    #[test]
    fn queries_are_form_encoded() {
        let (path, query) = super::split_target("/api/state?thread=-5&search=a+b%2Bc&x");
        assert_eq!(path, "/api/state");
        assert_eq!(query["search"], "a b+c");
        assert_eq!(query["thread"], "-5");
    }
}
