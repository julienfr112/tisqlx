//! Unary gRPC calls over cached channels, with the hand-written messages of [`crate::proto`].

use std::collections::HashMap;
use std::sync::Mutex;
use std::time::Duration;

use tonic::codec::ProstCodec;
use tonic::codegen::http::uri::PathAndQuery;
use tonic::transport::{Channel, Endpoint};

use crate::error::{Error, Result};

/// One HTTP/2 channel per address, shared by every request to it.
#[derive(Debug)]
pub(crate) struct Channels {
    map: Mutex<HashMap<String, Channel>>,
    connect_timeout: Duration,
    timeout: Duration,
}

impl Channels {
    pub fn new(connect_timeout: Duration, timeout: Duration) -> Self {
        Self { map: Mutex::new(HashMap::new()), connect_timeout, timeout }
    }

    /// `addr` is `host:port` (TiKV store addresses) or a URL (PD client URLs).
    pub fn get(&self, addr: &str) -> Result<Channel> {
        let mut map = self.map.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(ch) = map.get(addr) {
            return Ok(ch.clone());
        }
        let uri = if addr.contains("://") { addr.to_owned() } else { format!("http://{addr}") };
        if uri.starts_with("https://") {
            return Err(Error::InvalidAddress { addr: addr.to_owned(), message: "TLS is not supported yet".into() });
        }
        let endpoint = Endpoint::from_shared(uri)
            .map_err(|e| Error::InvalidAddress { addr: addr.to_owned(), message: e.to_string() })?
            .connect_timeout(self.connect_timeout)
            .timeout(self.timeout)
            .tcp_nodelay(true)
            .http2_keep_alive_interval(Duration::from_secs(10))
            .keep_alive_timeout(Duration::from_secs(3));
        // Lazy: the first request connects, and a broken connection reconnects by itself.
        let ch = endpoint.connect_lazy();
        map.insert(addr.to_owned(), ch.clone());
        Ok(ch)
    }

    /// Drops the channel to `addr`, so the next request opens a new one.
    pub fn forget(&self, addr: &str) {
        self.map.lock().unwrap_or_else(|e| e.into_inner()).remove(addr);
    }
}

/// Sends one request to `path` (`/package.Service/Method`).
pub(crate) async fn unary<Req, Resp>(ch: Channel, addr: &str, path: &'static str, req: Req) -> Result<Resp>
where
    Req: prost::Message + Send + Sync + 'static,
    Resp: prost::Message + Default + Send + Sync + 'static,
{
    let grpc_err = |status| Error::Grpc { addr: addr.to_owned(), status: Box::new(status) };
    let mut grpc = tonic::client::Grpc::new(ch)
        // Scans and batch gets can exceed tonic's 4 MiB default; TiKV bounds them itself.
        .max_decoding_message_size(usize::MAX)
        .max_encoding_message_size(usize::MAX);
    grpc.ready().await.map_err(|e| grpc_err(tonic::Status::unavailable(e.to_string())))?;
    grpc.unary(tonic::Request::new(req), PathAndQuery::from_static(path), ProstCodec::<Req, Resp>::default())
        .await
        .map(tonic::Response::into_inner)
        .map_err(grpc_err)
}

/// The request never reached a working server: refused connection, timeout (tonic's request
/// timeout ends the call as `Cancelled`), broken stream, or a PD follower's "not leader".
/// Other codes are the server's answer to the request itself, and a retry gets the same one.
pub(crate) fn is_transport_failure(status: &tonic::Status) -> bool {
    match status.code() {
        tonic::Code::Unavailable | tonic::Code::DeadlineExceeded | tonic::Code::Cancelled => true,
        // tonic reports a connection error it cannot classify (a reset, a GOAWAY) as `Unknown`
        // with that error as source; an `Unknown` the server sent has none.
        tonic::Code::Unknown => std::error::Error::source(status).is_some(),
        _ => false,
    }
}

/// A message over a gRPC size limit: TiKV's (grpc-core) `ResourceExhausted` "larger than
/// max", or tonic's own `OutOfRange` "message length too large". `ResourceExhausted` alone can
/// also be a memory quota, hence the message.
pub(crate) fn is_too_large(status: &tonic::Status) -> bool {
    let msg = status.message().to_ascii_lowercase();
    match status.code() {
        tonic::Code::ResourceExhausted => msg.contains("larger than max"),
        tonic::Code::OutOfRange => msg.contains("message length too large"),
        _ => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tonic::{Code, Status};

    #[test]
    fn transport_failures() {
        assert!(is_transport_failure(&Status::unavailable("not leader")));
        assert!(is_transport_failure(&Status::cancelled("Timeout expired")));
        assert!(is_transport_failure(&Status::deadline_exceeded("")));
        let reset = Status::from_error(Box::new(std::io::Error::from(std::io::ErrorKind::ConnectionReset)));
        assert_eq!(reset.code(), Code::Unknown);
        assert!(is_transport_failure(&reset), "a connection error tonic cannot classify");
        // The server's answers: retrying gets the same one.
        assert!(!is_transport_failure(&Status::unknown("panic in handler")));
        assert!(!is_transport_failure(&Status::failed_precondition("mismatch cluster id")));
        assert!(!is_transport_failure(&Status::invalid_argument("bad key")));
        assert!(!is_transport_failure(&Status::resource_exhausted("Sent message larger than max (1 vs. 0)")));
    }

    #[test]
    fn too_large() {
        assert!(is_too_large(&Status::resource_exhausted("Sent message larger than max (12583000 vs. 10485760)")));
        assert!(is_too_large(&Status::resource_exhausted("Received message larger than max (5 vs. 4)")));
        assert!(is_too_large(&Status::out_of_range("Error, decoded message length too large: found 9 bytes")));
        assert!(!is_too_large(&Status::resource_exhausted("Error, decoded message length too large")));
        assert!(!is_too_large(&Status::resource_exhausted("memory quota exceeded")));
        assert!(!is_too_large(&Status::unavailable("Sent message larger than max")));
    }
}
