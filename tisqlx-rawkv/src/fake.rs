//! A fake gRPC server for unit tests: one address that answers PD and TiKV methods through a
//! closure, so failures (a PD leader change, a too-large batch) can be scripted.

use std::sync::{Arc, Mutex};

use tonic::codegen::{Bytes, http};

use crate::proto::{metapb, pdpb};

/// Answers `(method path, request bytes)` with response bytes or a gRPC status.
pub(crate) type Handler = Arc<dyn Fn(&str, &[u8]) -> Result<Vec<u8>, tonic::Status> + Send + Sync>;

/// Serves `handler` on a local port; returns `127.0.0.1:port`.
pub(crate) async fn serve(handler: Handler) -> String {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap().to_string();
    tokio::spawn(async move {
        while let Ok((sock, _)) = listener.accept().await {
            let handler = handler.clone();
            tokio::spawn(async move {
                let Ok(mut conn) = h2::server::handshake(sock).await else { return };
                while let Some(Ok((req, respond))) = conn.accept().await {
                    tokio::spawn(answer(req, respond, handler.clone()));
                }
            });
        }
    });
    addr
}

async fn answer(req: http::Request<h2::RecvStream>, mut respond: h2::server::SendResponse<Bytes>, handler: Handler) {
    let path = req.uri().path().to_owned();
    let mut body = req.into_body();
    let mut buf = Vec::new();
    while let Some(Ok(chunk)) = body.data().await {
        let _ = body.flow_control().release_capacity(chunk.len());
        buf.extend_from_slice(&chunk);
    }
    // One message: a compression flag byte and a 4-byte length, then the protobuf.
    let result = handler(&path, buf.get(5..).unwrap_or_default());
    let head = http::Response::builder().header("content-type", "application/grpc").body(()).unwrap();
    let Ok(mut send) = respond.send_response(head, false) else { return };
    let mut trailers = http::HeaderMap::new();
    match result {
        Ok(msg) => {
            let mut frame = vec![0u8];
            frame.extend((msg.len() as u32).to_be_bytes());
            frame.extend(msg);
            let _ = send.send_data(frame.into(), false);
            trailers.insert("grpc-status", "0".parse().unwrap());
        }
        Err(status) => {
            trailers.insert("grpc-status", (status.code() as i32).to_string().parse().unwrap());
            trailers.insert("grpc-message", status.message().parse().unwrap());
        }
    }
    let _ = send.send_trailers(trailers);
}

/// The calls a fake received, by method path.
#[derive(Debug, Default)]
pub(crate) struct Calls(Mutex<Vec<String>>);

impl Calls {
    pub fn record(&self, path: &str) {
        self.0.lock().unwrap().push(path.to_owned());
    }

    pub fn count(&self, path: &str) -> usize {
        self.0.lock().unwrap().iter().filter(|p| *p == path).count()
    }
}

/// PD's `GetMembers` answer naming `leader` (an address served by [`serve`]) among `members`.
pub(crate) fn members(leader: &str, members: &[&str]) -> Vec<u8> {
    let member =
        |addr: &str| pdpb::Member { name: addr.to_owned(), member_id: 1, client_urls: vec![format!("http://{addr}")] };
    let resp = pdpb::GetMembersResponse {
        header: Some(pdpb::ResponseHeader { cluster_id: 7, error: None }),
        members: members.iter().map(|a| member(a)).collect(),
        leader: Some(member(leader)),
    };
    prost::Message::encode_to_vec(&resp)
}

/// One region covering every key, its leader on store 1.
pub(crate) fn whole_region() -> Vec<u8> {
    let peer = metapb::Peer { id: 11, store_id: 1, role: 0, is_witness: false };
    let resp = pdpb::GetRegionResponse {
        header: Some(pdpb::ResponseHeader { cluster_id: 7, error: None }),
        region: Some(metapb::Region {
            id: 1,
            start_key: Vec::new(),
            end_key: Vec::new(),
            region_epoch: Some(metapb::RegionEpoch { conf_ver: 1, version: 1 }),
            peers: vec![peer.clone()],
        }),
        leader: Some(peer),
    };
    prost::Message::encode_to_vec(&resp)
}

/// Store 1 at `addr`.
pub(crate) fn store(addr: &str) -> Vec<u8> {
    let resp = pdpb::GetStoreResponse {
        header: Some(pdpb::ResponseHeader { cluster_id: 7, error: None }),
        store: Some(metapb::Store { id: 1, address: addr.to_owned(), state: 0 }),
    };
    prost::Message::encode_to_vec(&resp)
}
