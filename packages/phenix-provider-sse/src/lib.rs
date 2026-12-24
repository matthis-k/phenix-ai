//! Trusted provider HTTP transport, independent of agent and provider wire
//! formats. TLS verification, no redirects/proxies, optional transfer time
//! and byte limits, and cooperative cancellation. Callbacks may impose tighter
//! bounds, but must return; this cannot preempt arbitrary callback code.
use curl::easy::{Easy2, Handler, List, WriteError};
use std::{fmt, time::Duration};

pub struct Request<'a> {
    pub endpoint: &'a str,
    pub body: &'a [u8],
    /// Trusted adapter headers, including any authorization. Never log them.
    pub headers: &'a [&'a str],
    pub timeout: Option<Duration>,
    pub response_bytes: Option<usize>,
}

#[derive(Debug)]
pub enum Error<E> {
    Configuration,
    Transfer,
    /// The deadline elapsed after response bytes arrived.
    PartialTimeout,
    /// Known connectivity failure or timeout before a valid response body.
    Unavailable,
    Status(u32),
    /// The media type received, if any. Untrusted provider text.
    ContentType(Option<String>),
    Cancelled,
    Limit,
    Consumer(E),
}

impl<E: fmt::Display> fmt::Display for Error<E> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Configuration => write!(f, "HTTP transport configuration failed"),
            Self::Transfer => write!(f, "HTTP transfer failed"),
            Self::PartialTimeout => write!(f, "HTTP deadline elapsed after response body began"),
            Self::Unavailable => write!(f, "HTTP endpoint unavailable before response body"),
            Self::Status(status) => write!(f, "HTTP status {status}"),
            Self::ContentType(_) => write!(f, "response has an unexpected content type"),
            Self::Cancelled => write!(f, "HTTP transfer cancelled"),
            Self::Limit => write!(f, "HTTP response exceeds byte limit"),
            Self::Consumer(error) => write!(f, "{error}"),
        }
    }
}

impl<E: fmt::Debug + fmt::Display> std::error::Error for Error<E> {}

impl<E> Error<E> {
    /// An inconclusive live observation, not proof that local code is correct.
    /// Never classify malformed responses, TLS errors, or cancelled work here.
    pub fn upstream_unavailable(&self) -> bool {
        matches!(
            self,
            Self::Unavailable | Self::PartialTimeout | Self::Status(429 | 500..=599)
        )
    }
}

struct Transfer<C, W, E> {
    cancelled: C,
    receive: W,
    remaining: Option<usize>,
    failure: Option<Error<E>>,
    status: u32,
    expected_type: &'static str,
    media_type: Option<String>,
    received_body: bool,
    refusal: Vec<u8>,
}

const EVENT_STREAM: &str = "text/event-stream";
/// Enough for a structured error; longer bodies are cut.
const REFUSAL_BYTES: usize = 16 * 1024;

impl<C, W, E> Transfer<C, W, E> {
    /// ChatGPT plan inference streams events without naming a type. Consumers
    /// validate every frame, so only a contradicting type is an error.
    fn matching_type(&self) -> bool {
        match self.media_type.as_deref() {
            Some(received) => received == self.expected_type,
            None => self.expected_type == EVENT_STREAM,
        }
    }
}

impl<C, W, E> Handler for Transfer<C, W, E>
where
    C: Fn() -> bool,
    W: FnMut(&[u8]) -> Result<(), E>,
{
    fn header(&mut self, bytes: &[u8]) -> bool {
        let line = String::from_utf8_lossy(bytes);
        if line.starts_with("HTTP/") {
            self.status = line
                .split_whitespace()
                .nth(1)
                .and_then(|status| status.parse().ok())
                .unwrap_or(0);
            self.media_type = None;
        } else if let Some((name, value)) = line.split_once(':')
            && name.eq_ignore_ascii_case("content-type")
        {
            self.media_type = value
                .split(';')
                .next()
                .map(|value| value.trim().to_ascii_lowercase());
        }
        true
    }

    fn write(&mut self, bytes: &[u8]) -> Result<usize, WriteError> {
        if (self.cancelled)() {
            self.failure = Some(Error::Cancelled);
            return Ok(0);
        }
        if !(200..300).contains(&self.status) {
            let room = REFUSAL_BYTES - self.refusal.len();
            let kept = bytes.len().min(room);
            self.refusal.extend_from_slice(&bytes[..kept]);
            return Ok(kept);
        }
        if !self.matching_type() {
            self.failure = Some(Error::ContentType(self.media_type.take()));
            return Ok(0);
        }
        if let Some(left) = &mut self.remaining {
            let Some(remaining) = left.checked_sub(bytes.len()) else {
                self.failure = Some(Error::Limit);
                return Ok(0);
            };
            *left = remaining;
        }
        self.received_body |= !bytes.is_empty();
        match (self.receive)(bytes) {
            Ok(()) => Ok(bytes.len()),
            Err(error) => {
                self.failure = Some(Error::Consumer(error));
                Ok(0)
            }
        }
    }

    fn progress(&mut self, _: f64, _: f64, _: f64, _: f64) -> bool {
        !(self.cancelled)()
    }
}

/// Perform one streaming POST. Endpoint and headers must be selected by
/// trusted host/provider code, not model or client input. The HTTP scheme
/// is accepted only for explicit loopback test transports by caller policy.
/// This layer does not interpret SSE frames or retry a failed request.
/// With [`Error::Status`], `refusal` holds the start of the response body. It is
/// untrusted provider text: read known fields, never show or log it.
pub fn post<E>(
    request: Request<'_>,
    refusal: &mut Vec<u8>,
    cancelled: impl Fn() -> bool,
    receive: impl FnMut(&[u8]) -> Result<(), E>,
) -> Result<(), Error<E>> {
    exchange(request, Some(refusal), EVENT_STREAM, cancelled, receive)
}

/// Fetch a JSON document from a trusted provider endpoint. Reuses the same
/// transport policy as streaming requests; never follows redirects or retries.
pub fn get_json(
    request: Request<'_>,
    cancelled: impl Fn() -> bool,
) -> Result<Vec<u8>, Error<std::convert::Infallible>> {
    if !request.body.is_empty() {
        return Err(Error::Configuration);
    }
    let mut body = Vec::new();
    exchange(request, None, "application/json", cancelled, |bytes| {
        body.extend_from_slice(bytes);
        Ok(())
    })?;
    Ok(body)
}

fn exchange<E>(
    request: Request<'_>,
    post: Option<&mut Vec<u8>>,
    expected_type: &'static str,
    cancelled: impl Fn() -> bool,
    receive: impl FnMut(&[u8]) -> Result<(), E>,
) -> Result<(), Error<E>> {
    if request.timeout.is_some_and(|timeout| timeout.is_zero()) || request.response_bytes == Some(0)
    {
        return Err(Error::Configuration);
    }
    if cancelled() {
        return Err(Error::Cancelled);
    }
    let mut handle = Easy2::new(Transfer {
        cancelled,
        receive,
        remaining: request.response_bytes,
        failure: None,
        status: 0,
        expected_type,
        media_type: None,
        received_body: false,
        refusal: Vec::new(),
    });
    let configured = (|| -> Result<(), curl::Error> {
        handle.url(request.endpoint)?;
        if post.is_some() {
            handle.post(true)?;
            handle.post_fields_copy(request.body)?;
        } else {
            handle.get(true)?;
        }
        handle.follow_location(false)?;
        handle.proxy("")?;
        handle.signal(false)?;
        handle.ssl_verify_peer(true)?;
        handle.ssl_verify_host(true)?;
        if let Some(timeout) = request.timeout {
            handle.connect_timeout(timeout)?;
            handle.timeout(timeout)?;
        }
        handle.progress(true)?;
        let mut headers = List::new();
        if post.is_some() {
            headers.append("Content-Type: application/json")?;
        }
        headers.append(&format!("Accept: {expected_type}"))?;
        headers.append("Expect:")?;
        for header in request.headers {
            headers.append(header)?;
        }
        handle.http_headers(headers)?;
        Ok(())
    })();
    configured.map_err(|_| Error::Configuration)?;
    let result = handle.perform();
    if let Some(error) = handle.get_mut().failure.take() {
        return Err(error);
    }
    if (handle.get_ref().cancelled)() {
        return Err(Error::Cancelled);
    }
    let status = handle.get_ref().status;
    if status >= 300 {
        if let Some(refusal) = post {
            *refusal = std::mem::take(&mut handle.get_mut().refusal);
        }
        return Err(Error::Status(status));
    }
    result.map_err(|error| {
        classify_transfer_error(
            &error,
            status,
            handle.get_ref().matching_type(),
            handle.get_ref().received_body,
        )
    })?;
    if !(200..300).contains(&status) || !handle.get_ref().matching_type() {
        return Err(Error::ContentType(handle.get_mut().media_type.take()));
    }
    Ok(())
}

fn classify_transfer_error<E>(
    error: &curl::Error,
    status: u32,
    matching_type: bool,
    received_body: bool,
) -> Error<E> {
    if error.is_operation_timedout() {
        if status == 0 || ((200..300).contains(&status) && matching_type && !received_body) {
            Error::Unavailable
        } else if received_body {
            Error::PartialTimeout
        } else {
            Error::Transfer
        }
    } else if status == 0 && (error.is_couldnt_resolve_host() || error.is_couldnt_connect()) {
        Error::Unavailable
    } else {
        Error::Transfer
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn upstream_classification_is_narrow() {
        for status in [429, 500, 502, 503, 504] {
            assert!(Error::<std::convert::Infallible>::Status(status).upstream_unavailable());
        }
        for status in [301, 400, 401, 403, 404, 422] {
            assert!(!Error::<std::convert::Infallible>::Status(status).upstream_unavailable());
        }
        assert!(Error::<std::convert::Infallible>::Unavailable.upstream_unavailable());
        assert!(Error::<std::convert::Infallible>::PartialTimeout.upstream_unavailable());
        for error in [
            Error::<std::convert::Infallible>::Transfer,
            Error::Configuration,
            Error::ContentType(None),
            Error::Limit,
            Error::Cancelled,
        ] {
            assert!(!error.upstream_unavailable());
        }
    }

    #[test]
    fn response_deadline_does_not_hide_partial_or_invalid_streams() {
        // libcurl CURLE_OPERATION_TIMEDOUT.
        let timeout = curl::Error::new(28);
        let classify = |status, matching_type, received_body| {
            classify_transfer_error::<()>(&timeout, status, matching_type, received_body)
        };
        assert!(matches!(classify(0, false, false), Error::Unavailable));
        assert!(matches!(classify(200, true, false), Error::Unavailable));
        assert!(matches!(classify(200, true, true), Error::PartialTimeout));
        assert!(matches!(classify(200, false, false), Error::Transfer));
        // libcurl CURLE_PARTIAL_FILE: premature EOF is not a deadline.
        assert!(matches!(
            classify_transfer_error::<()>(&curl::Error::new(18), 200, true, true),
            Error::Transfer
        ));
    }

    #[test]
    fn an_unnamed_stream_is_read_and_a_contradicting_type_is_named() {
        use std::{
            io::{Read, Write},
            net::TcpListener,
        };
        let request = |header: &'static str| {
            let listener = TcpListener::bind("127.0.0.1:0").unwrap();
            let endpoint = format!("http://{}", listener.local_addr().unwrap());
            let server = std::thread::spawn(move || {
                let (mut socket, _) = listener.accept().unwrap();
                let mut request = Vec::new();
                let mut chunk = [0; 1024];
                while !request.ends_with(b"{}") {
                    let read = socket.read(&mut chunk).unwrap();
                    assert!(read > 0);
                    request.extend_from_slice(&chunk[..read]);
                }
                write!(
                    socket,
                    "HTTP/1.1 200 OK\r\n{header}Content-Length: 4\r\n\r\ndata"
                )
                .unwrap();
            });
            let mut received = Vec::new();
            let result = post(
                Request {
                    endpoint: &endpoint,
                    body: b"{}",
                    headers: &[],
                    timeout: Some(Duration::from_secs(5)),
                    response_bytes: Some(128),
                },
                &mut Vec::new(),
                || false,
                |bytes| -> Result<(), std::convert::Infallible> {
                    received.extend_from_slice(bytes);
                    Ok(())
                },
            );
            server.join().unwrap();
            (result, received)
        };
        for header in ["", "Content-Type: Text/Event-Stream; charset=utf-8\r\n"] {
            let (result, received) = request(header);
            assert!(result.is_ok(), "{result:?}");
            assert_eq!(received, b"data");
        }
        let (result, received) = request("Content-Type: text/html; charset=utf-8\r\n");
        assert!(matches!(result, Err(Error::ContentType(Some(kind))) if kind == "text/html"));
        assert!(received.is_empty());
    }

    #[test]
    fn cancellation_before_transport_never_invokes_consumer() {
        let result = post(
            Request {
                endpoint: "https://example.invalid",
                body: b"{}",
                headers: &[],
                timeout: Some(Duration::from_secs(1)),
                response_bytes: Some(128),
            },
            &mut Vec::new(),
            || true,
            |_| -> Result<(), ()> { panic!("cancelled transport invoked consumer") },
        );
        assert!(matches!(result, Err(Error::Cancelled)));
    }
}
