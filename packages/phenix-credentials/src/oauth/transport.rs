//! Bounded libcurl transport for the oauth2 crate's synchronous HTTP contract.
//! No OAuth wire encoding or token-response parsing is implemented here.
use crate::SecretError;
use curl::easy::{Easy2, Handler, List, WriteError};
use oauth2::{
    HttpRequest, HttpResponse, SyncHttpClient,
    http::{Method, StatusCode, header::CONTENT_TYPE},
};
use std::time::Duration;
use zeroize::Zeroizing;

/// An explicit HTTPS token exchange client. Redirects, ambient proxies and
/// unbounded response bodies are not permitted. The host chooses its timeout.
#[derive(Clone, Copy)]
pub struct TokenHttp {
    timeout: Duration,
    max_bytes: usize,
}

impl TokenHttp {
    pub fn new(timeout: Duration, max_bytes: usize) -> Result<Self, SecretError> {
        if timeout.is_zero() || max_bytes == 0 {
            return Err(SecretError::InvalidOAuthConfiguration);
        }
        Ok(Self { timeout, max_bytes })
    }

    fn exchange(
        &self,
        request: HttpRequest,
        allow_loopback_fixture: bool,
    ) -> Result<HttpResponse, SecretError> {
        let fail = SecretError::OAuthExchangeFailed;
        let (parts, body) = request.into_parts();
        let body = Zeroizing::new(body);
        let uri = &parts.uri;
        let allowed = uri.scheme_str() == Some("https")
            || (allow_loopback_fixture
                && uri.scheme_str() == Some("http")
                && uri.host() == Some("127.0.0.1"));
        if !allowed || uri.host().is_none() || parts.method != Method::POST {
            return Err(SecretError::InvalidOAuthConfiguration);
        }
        if body.len() > self.max_bytes {
            return Err(SecretError::TooLarge);
        }
        let mut headers = List::new();
        for (name, value) in &parts.headers {
            let value = value.to_str().map_err(|_| fail)?;
            if value.contains(['\r', '\n', '\0']) {
                return Err(fail);
            }
            let header = Zeroizing::new(format!("{name}: {value}"));
            headers.append(&header).map_err(|_| fail)?;
        }
        headers.append("Expect:").map_err(|_| fail)?;
        let mut handle = Easy2::new(Body {
            bytes: Zeroizing::new(Vec::new()),
            remaining: self.max_bytes,
            content_type: None,
            overflow: false,
        });
        handle.url(&uri.to_string()).map_err(|_| fail)?;
        handle.post(true).map_err(|_| fail)?;
        handle.post_fields_copy(&body).map_err(|_| fail)?;
        handle.http_headers(headers).map_err(|_| fail)?;
        handle.follow_location(false).map_err(|_| fail)?;
        handle.proxy("").map_err(|_| fail)?;
        handle.signal(false).map_err(|_| fail)?;
        handle.ssl_verify_peer(true).map_err(|_| fail)?;
        handle.ssl_verify_host(true).map_err(|_| fail)?;
        handle.connect_timeout(self.timeout).map_err(|_| fail)?;
        handle.timeout(self.timeout).map_err(|_| fail)?;
        let transfer = handle.perform();
        if handle.get_ref().overflow {
            return Err(SecretError::TooLarge);
        }
        transfer.map_err(|_| fail)?;
        let code = handle.response_code().map_err(|_| fail)?;
        let status = StatusCode::from_u16(u16::try_from(code).map_err(|_| fail)?)
            .map_err(|_| fail)?;
        if status.is_redirection() {
            return Err(fail);
        }
        let response = handle.get_mut();
        let mut builder = oauth2::http::Response::builder().status(status);
        if let Some(content_type) = response.content_type.take() {
            builder = builder.header(CONTENT_TYPE, content_type);
        }
        // The library's HttpResponse owns an ordinary Vec; it cannot promise
        // zeroization of every intermediate OAuth representation.
        builder.body(response.bytes.to_vec()).map_err(|_| fail)
    }
}

impl SyncHttpClient for TokenHttp {
    type Error = SecretError;

    fn call(&self, request: HttpRequest) -> Result<HttpResponse, Self::Error> {
        self.exchange(request, false)
    }
}

struct Body {
    bytes: Zeroizing<Vec<u8>>,
    remaining: usize,
    content_type: Option<String>,
    overflow: bool,
}

impl Handler for Body {
    fn write(&mut self, data: &[u8]) -> Result<usize, WriteError> {
        let Some(remaining) = self.remaining.checked_sub(data.len()) else {
            self.overflow = true;
            return Ok(0);
        };
        self.remaining = remaining;
        self.bytes.extend_from_slice(data);
        Ok(data.len())
    }

    fn header(&mut self, data: &[u8]) -> bool {
        let Ok(line) = std::str::from_utf8(data) else {
            return true;
        };
        if line.starts_with("HTTP/") {
            self.content_type = None;
        } else if let Some((name, value)) = line.split_once(':')
            && name.eq_ignore_ascii_case("content-type")
        {
            self.content_type = Some(value.trim().to_owned());
        }
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{
        io::{BufRead, BufReader, Read, Write},
        net::TcpListener,
        thread,
    };

    fn request(uri: &str) -> HttpRequest {
        oauth2::http::Request::builder()
            .method(Method::POST)
            .uri(uri)
            .header(CONTENT_TYPE, "application/x-www-form-urlencoded")
            .body(b"grant_type=refresh_token".to_vec())
            .unwrap()
    }

    #[test]
    fn rejects_cleartext_before_network_io() {
        let client = TokenHttp::new(Duration::from_secs(1), 1024).unwrap();
        assert_eq!(
            client.call(request("http://127.0.0.1:1/token")).err(),
            Some(SecretError::InvalidOAuthConfiguration)
        );
    }

    #[test]
    fn bounded_transport_preserves_status_and_refuses_redirects() {
        for (status, limit, expected) in [
            ("200 OK", 1024, None),
            ("400 Bad Request", 1024, None),
            ("302 Found", 1024, Some(SecretError::OAuthExchangeFailed)),
            ("200 OK", 24, Some(SecretError::TooLarge)),
        ] {
            let listener = TcpListener::bind("127.0.0.1:0").unwrap();
            let address = listener.local_addr().unwrap();
            let server = thread::spawn(move || {
                let (mut socket, _) = listener.accept().unwrap();
                socket
                    .set_read_timeout(Some(Duration::from_secs(5)))
                    .unwrap();
                let mut reader = BufReader::new(&mut socket);
                let mut length = None;
                loop {
                    let mut line = String::new();
                    assert!(reader.read_line(&mut line).unwrap() > 0);
                    if line == "\r\n" {
                        break;
                    }
                    if let Some((name, value)) = line.split_once(':')
                        && name.eq_ignore_ascii_case("content-length")
                    {
                        length = Some(value.trim().parse::<usize>().unwrap());
                    }
                }
                let mut body = vec![0; length.unwrap()];
                reader.read_exact(&mut body).unwrap();
                assert_eq!(body, b"grant_type=refresh_token");
                let reply = r#"{"access_token":"fixture","token_type":"Bearer"}"#;
                write!(
                    socket,
                    "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nLocation: http://127.0.0.1:1/\r\nConnection: close\r\n\r\n{reply}",
                    reply.len()
                )
                .unwrap();
            });
            let client = TokenHttp::new(Duration::from_secs(5), limit).unwrap();
            let result = client.exchange(request(&format!("http://{address}/token")), true);
            server.join().unwrap();
            if let Some(expected) = expected {
                assert_eq!(result.err(), Some(expected));
            } else {
                let response = result.unwrap();
                assert_eq!(
                    response.status().as_u16(),
                    status[..3].parse::<u16>().unwrap()
                );
                assert_eq!(response.headers()[CONTENT_TYPE], "application/json");
            }
        }
    }
}
