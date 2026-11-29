//! Bounded, single-login loopback callback adapter. HTTP parsing is delegated
//! to httparse, OAuth URL/state validation to PendingLogin and oauth2.
use super::{OAuthClient, OAuthSession, PendingLogin};
use crate::SecretError;
use oauth2::{RedirectUrl, SyncHttpClient};
use std::{
    io::{Read, Write},
    net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr, TcpListener, TcpStream},
    thread,
    time::{Duration, Instant},
};
use zeroize::Zeroizing;

const MAX_REQUEST: usize = 16 * 1024;
const POLL: Duration = Duration::from_millis(20);

/// Binds before exposing the authorization URL. The configured numeric
/// loopback port may be zero to request an OS-assigned port. Dropping a
/// pending login closes the listener; no background listener is spawned.
pub struct LoopbackLogin {
    listener: TcpListener,
    authorization: String,
    redirect: RedirectUrl,
    pending: PendingLogin,
}

impl LoopbackLogin {
    pub fn bind(client: &OAuthClient) -> Result<Self, SecretError> {
        let invalid = SecretError::InvalidOAuthConfiguration;
        let mut redirect = client.client.redirect_uri().ok_or(invalid)?.url().clone();
        let ip = match redirect.host_str() {
            Some("127.0.0.1") => IpAddr::V4(Ipv4Addr::LOCALHOST),
            Some("[::1]") => IpAddr::V6(Ipv6Addr::LOCALHOST),
            _ => return Err(invalid),
        };
        if redirect.scheme() != "http" {
            return Err(invalid);
        }
        let port = redirect.port().ok_or(invalid)?;
        let listener =
            TcpListener::bind(SocketAddr::new(ip, port)).map_err(|_| SecretError::Unavailable)?;
        listener
            .set_nonblocking(true)
            .map_err(|_| SecretError::Unavailable)?;
        let address = listener
            .local_addr()
            .map_err(|_| SecretError::Unavailable)?;
        redirect
            .set_port(Some(address.port()))
            .map_err(|_| invalid)?;
        let redirect = RedirectUrl::new(redirect.to_string()).map_err(|_| invalid)?;
        let client = OAuthClient {
            client: client.client.clone().set_redirect_uri(redirect.clone()),
            scopes: client.scopes.clone(),
            binding: client.binding.clone(),
        };
        let (authorization, pending) = client.begin();
        Ok(Self {
            listener,
            authorization,
            redirect,
            pending,
        })
    }

    /// The host may open this URL in its platform browser or render a link.
    /// Do not log the URL.
    pub fn authorization_url(&self) -> &str {
        &self.authorization
    }

    /// Run on a host worker rather than the UI or graph scheduler. A rejected
    /// connection does not consume the pending login. Cancellation is checked
    /// during socket polling; the token exchange is separately bounded by
    /// the supplied HTTP client.
    pub fn finish<C: SyncHttpClient + Send + Sync>(
        self,
        http: C,
        timeout: Duration,
        cancelled: impl Fn() -> bool,
    ) -> Result<OAuthSession<C>, SecretError> {
        let deadline = self.pending.started + Duration::from_secs(600);
        let deadline = deadline.min(
            Instant::now()
                .checked_add(timeout.min(Duration::from_secs(600)))
                .ok_or(SecretError::Unavailable)?,
        );
        while Instant::now() < deadline && !cancelled() {
            match self.listener.accept() {
                Ok((mut socket, peer)) => {
                    if !peer.ip().is_loopback() {
                        continue;
                    }
                    let connection_deadline = deadline.min(Instant::now() + Duration::from_secs(2));
                    let callback =
                        read_callback(&mut socket, &self.redirect, connection_deadline, &cancelled);
                    if let Ok(callback) = callback
                        && self.pending.validate_callback(&callback).is_ok()
                        && !cancelled()
                    {
                        respond(&mut socket, true);
                        return self.pending.finish(callback, http);
                    }
                    respond(&mut socket, false);
                }
                Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                    thread::sleep(POLL);
                }
                Err(_) => return Err(SecretError::Unavailable),
            }
        }
        Err(SecretError::Unavailable)
    }
}

fn read_callback(
    socket: &mut TcpStream,
    redirect: &RedirectUrl,
    deadline: Instant,
    cancelled: &impl Fn() -> bool,
) -> Result<Zeroizing<String>, SecretError> {
    let invalid = SecretError::InvalidOAuthCallback;
    socket.set_nonblocking(true).map_err(|_| invalid)?;
    let mut bytes = Zeroizing::new(vec![0; MAX_REQUEST]);
    let mut used = 0;
    while Instant::now() < deadline && !cancelled() && used < bytes.len() {
        match socket.read(&mut bytes[used..]) {
            Ok(0) => return Err(invalid),
            Ok(count) => used += count,
            Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                thread::sleep(POLL);
                continue;
            }
            Err(error) if error.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(_) => return Err(invalid),
        }
        let mut headers = [httparse::EMPTY_HEADER; 32];
        let mut request = httparse::Request::new(&mut headers);
        let httparse::Status::Complete(end) = request.parse(&bytes[..used]).map_err(|_| invalid)?
        else {
            continue;
        };
        let url = redirect.url();
        let authority = format!(
            "{}:{}",
            url.host_str().ok_or(invalid)?,
            url.port().ok_or(invalid)?
        );
        let mut hosts = request
            .headers
            .iter()
            .filter(|header| header.name.eq_ignore_ascii_case("host"));
        if request.method != Some("GET")
            || request.version != Some(1)
            || hosts.next().map(|header| header.value) != Some(authority.as_bytes())
            || hosts.next().is_some()
            || end != used
            || request.headers.iter().any(|header| {
                header.name.eq_ignore_ascii_case("transfer-encoding")
                    || (header.name.eq_ignore_ascii_case("content-length") && header.value != b"0")
            })
        {
            return Err(invalid);
        }
        let target = request.path.ok_or(invalid)?;
        if !target.starts_with('/') || target.starts_with("//") || target.contains(['\\', '#']) {
            return Err(invalid);
        }
        return Ok(Zeroizing::new(format!("http://{authority}{target}")));
    }
    Err(invalid)
}

fn respond(socket: &mut TcpStream, received: bool) {
    // Fixed text only: never reflect the callback URL, code or state.
    let status = if received {
        "200 OK"
    } else {
        "400 Bad Request"
    };
    let body = if received {
        "Authorization callback received. Return to the application."
    } else {
        "Invalid authorization callback."
    };
    let _ = socket.set_nonblocking(false);
    let _ = socket.set_write_timeout(Some(Duration::from_millis(200)));
    let _ = write!(
        socket,
        "HTTP/1.1 {status}\r\nContent-Type: text/plain; charset=utf-8\r\nCache-Control: no-store\r\nReferrer-Policy: no-referrer\r\nConnection: close\r\nContent-Length: {}\r\n\r\n{body}",
        body.len()
    );
}

#[cfg(test)]
mod tests {
    use super::*;
    use oauth2::{AuthUrl, HttpRequest, HttpResponse};

    fn client() -> OAuthClient {
        OAuthClient::new(
            "native-client".into(),
            "https://login.example/authorize".into(),
            "https://login.example/token".into(),
            "http://127.0.0.1:0/callback".into(),
            vec![],
        )
        .unwrap()
    }

    #[test]
    fn loopback_accepts_valid_callback_after_rejecting_wrong_host() {
        let login = LoopbackLogin::bind(&client()).unwrap();
        let url = AuthUrl::new(login.authorization_url().to_owned()).unwrap();
        let state = url
            .url()
            .query_pairs()
            .find(|(key, _)| key == "state")
            .unwrap()
            .1
            .into_owned();
        let addr = login.listener.local_addr().unwrap();
        let browser = thread::spawn(move || {
            for (host, expected) in [("wrong.example".into(), "400"), (addr.to_string(), "200")] {
                let mut socket = TcpStream::connect(addr).unwrap();
                socket
                    .set_read_timeout(Some(Duration::from_secs(5)))
                    .unwrap();
                write!(
                    socket,
                    "GET /callback?code=fixture&state={state} HTTP/1.1\r\nHost: {host}\r\n\r\n"
                )
                .unwrap();
                let mut reply = String::new();
                socket.read_to_string(&mut reply).unwrap();
                assert!(reply.starts_with(&format!("HTTP/1.1 {expected}")));
            }
        });
        let http = |request: HttpRequest| {
            let body = std::str::from_utf8(request.body()).unwrap();
            assert!(body.contains("code=fixture"));
            Ok::<_, std::io::Error>(
                oauth2::http::Response::builder()
                    .status(200)
                    .header("content-type", "application/json")
                    .body(br#"{"access_token":"fixture","token_type":"Bearer"}"#.to_vec())
                    .unwrap(),
            )
        };
        let session = login
            .finish(http, Duration::from_secs(5), || false)
            .unwrap();
        browser.join().unwrap();
        use crate::SecretSource;
        assert_eq!(session.load().unwrap().as_str(), "fixture");
    }

    #[test]
    fn cancellation_never_calls_token_endpoint() {
        let login = LoopbackLogin::bind(&client()).unwrap();
        let http = |_: HttpRequest| -> Result<HttpResponse, std::io::Error> {
            panic!("cancelled login must not exchange a code")
        };
        assert_eq!(
            login.finish(http, Duration::from_secs(5), || true).err(),
            Some(SecretError::Unavailable)
        );
    }
}
