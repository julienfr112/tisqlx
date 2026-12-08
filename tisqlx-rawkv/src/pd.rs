//! The PD client: finds the leader, then asks it for regions and stores.

use std::sync::{Arc, Mutex};
use std::time::Duration;

use crate::error::{Error, Result};
use crate::grpc::{Channels, is_transport_failure, unary};
use crate::proto::{metapb, pdpb};
use crate::region::RegionInfo;

const GET_MEMBERS: &str = "/pdpb.PD/GetMembers";
const GET_REGION: &str = "/pdpb.PD/GetRegion";
const GET_STORE: &str = "/pdpb.PD/GetStore";

/// Attempts per PD call; between them the leader is looked up again.
const ATTEMPTS: u32 = 4;

#[derive(Clone, Debug)]
struct Leader {
    addr: String,
    cluster_id: u64,
}

#[derive(Debug)]
pub(crate) struct Pd {
    endpoints: Vec<String>,
    /// The client URLs of every PD member, from the last `GetMembers` answer: when the leader
    /// fails, these are asked first, so a leader the user did not list is still found.
    members: Mutex<Vec<String>>,
    channels: Arc<Channels>,
    leader: Mutex<Option<Leader>>,
    /// The last leader that failed: asked last, since it may hang until `connect_timeout`.
    failed: Mutex<Option<String>>,
}

/// True for a PD failure a later attempt may not hit: no leader reachable, or a transport
/// error (PD's "not leader" is `Unavailable`). A header error or another gRPC code is PD's
/// answer to the request, so retrying gets the same one.
pub(crate) fn is_unreachable(e: &Error) -> bool {
    match e {
        Error::NoPdLeader { .. } => true,
        Error::Grpc { status, .. } => is_transport_failure(status),
        _ => false,
    }
}

/// PD's answer to anything: a header that may carry an error.
trait HasHeader {
    fn header(&self) -> Option<&pdpb::ResponseHeader>;
}

macro_rules! has_header {
    ($($t:ty),*) => {$(
        impl HasHeader for $t {
            fn header(&self) -> Option<&pdpb::ResponseHeader> {
                self.header.as_ref()
            }
        }
    )*};
}
has_header!(pdpb::GetMembersResponse, pdpb::GetRegionResponse, pdpb::GetStoreResponse);

fn header_error(resp: &impl HasHeader) -> Option<Error> {
    let err = resp.header()?.error.as_ref()?;
    (err.r#type != 0).then(|| Error::Pd { kind: err.r#type, message: err.message.clone() })
}

impl Pd {
    /// Connects to the first endpoint that names a leader.
    pub async fn connect(endpoints: Vec<String>, channels: Arc<Channels>) -> Result<Self> {
        if endpoints.is_empty() {
            return Err(Error::InvalidArgument("no PD endpoint".into()));
        }
        let pd = Self {
            endpoints,
            members: Mutex::new(Vec::new()),
            channels,
            leader: Mutex::new(None),
            failed: Mutex::new(None),
        };
        pd.leader().await?;
        Ok(pd)
    }

    /// The addresses to ask for the leader: the known members, then the configured endpoints,
    /// and the leader that just failed last of all.
    fn candidates(&self) -> Vec<String> {
        let mut out = self.members.lock().unwrap_or_else(|e| e.into_inner()).clone();
        // Members are URLs, endpoints usually `host:port`: compare without the scheme.
        let bare = |a: &str| a.trim_start_matches("http://").to_owned();
        for ep in &self.endpoints {
            if !out.iter().any(|m| bare(m) == bare(ep)) {
                out.push(ep.clone());
            }
        }
        if let Some(failed) = self.failed.lock().unwrap_or_else(|e| e.into_inner()).as_deref() {
            // Stable: the others keep their order.
            out.sort_by_key(|a| bare(a) == bare(failed));
        }
        out
    }

    async fn leader(&self) -> Result<Leader> {
        if let Some(l) = self.leader.lock().unwrap_or_else(|e| e.into_inner()).clone() {
            return Ok(l);
        }
        let candidates = self.candidates();
        let mut last = String::from("no endpoint tried");
        for ep in &candidates {
            match self.members(ep).await {
                Ok(resp) => {
                    let cluster_id = resp.header.as_ref().map_or(0, |h| h.cluster_id);
                    let urls: Vec<String> = resp.members.iter().flat_map(|m| m.client_urls.iter().cloned()).collect();
                    if !urls.is_empty() {
                        *self.members.lock().unwrap_or_else(|e| e.into_inner()) = urls;
                    }
                    match resp.leader.and_then(|m| m.client_urls.into_iter().next()) {
                        Some(addr) => {
                            let leader = Leader { addr, cluster_id };
                            log::debug!("PD leader {} (cluster {cluster_id})", leader.addr);
                            *self.leader.lock().unwrap_or_else(|e| e.into_inner()) = Some(leader.clone());
                            return Ok(leader);
                        }
                        None => last = format!("{ep} names no leader"),
                    }
                }
                Err(e) => last = e.to_string(),
            }
        }
        Err(Error::NoPdLeader { endpoints: candidates, last })
    }

    async fn members(&self, ep: &str) -> Result<pdpb::GetMembersResponse> {
        let ch = self.channels.get(ep)?;
        let resp: pdpb::GetMembersResponse =
            unary(ch, ep, GET_MEMBERS, pdpb::GetMembersRequest { header: Some(Default::default()) }).await?;
        match header_error(&resp) {
            Some(e) => Err(e),
            None => Ok(resp),
        }
    }

    fn forget_leader(&self, addr: &str) {
        let mut leader = self.leader.lock().unwrap_or_else(|e| e.into_inner());
        if leader.as_ref().is_some_and(|l| l.addr == addr) {
            *leader = None;
        }
        *self.failed.lock().unwrap_or_else(|e| e.into_inner()) = Some(addr.to_owned());
        self.channels.forget(addr);
    }

    /// Sends a request to the leader, looking the leader up again after a transport failure
    /// (PD followers refuse requests as `Unavailable`, and the leader may have moved). The
    /// caller retries [`is_unreachable`] errors further, within its own deadline.
    async fn call<Req, Resp>(&self, path: &'static str, build: impl Fn(pdpb::RequestHeader) -> Req) -> Result<Resp>
    where
        Req: prost::Message + Send + Sync + 'static,
        Resp: prost::Message + Default + Send + Sync + HasHeader + 'static,
    {
        let mut last = None;
        for attempt in 0..ATTEMPTS {
            if attempt > 0 {
                tokio::time::sleep(Duration::from_millis(50 << attempt)).await;
            }
            let leader = match self.leader().await {
                Ok(l) => l,
                Err(e) => {
                    last = Some(e);
                    continue;
                }
            };
            let header = pdpb::RequestHeader { cluster_id: leader.cluster_id, sender_id: 0 };
            let ch = self.channels.get(&leader.addr)?;
            match unary::<Req, Resp>(ch, &leader.addr, path, build(header)).await {
                Ok(resp) => {
                    return match header_error(&resp) {
                        Some(e) => Err(e),
                        None => Ok(resp),
                    };
                }
                Err(e) if !is_unreachable(&e) => return Err(e),
                Err(e) => {
                    log::debug!("PD {path} at {} failed: {e}", leader.addr);
                    self.forget_leader(&leader.addr);
                    last = Some(e);
                }
            }
        }
        Err(last.unwrap_or_else(|| Error::NoPdLeader { endpoints: self.endpoints.clone(), last: String::new() }))
    }

    /// The region holding `key`, with its leader if PD knows it.
    pub async fn get_region(&self, key: &[u8]) -> Result<RegionInfo> {
        let resp: pdpb::GetRegionResponse = self
            .call(GET_REGION, |header| pdpb::GetRegionRequest { header: Some(header), region_key: key.to_vec() })
            .await?;
        let meta = resp.region.ok_or_else(|| Error::NotFoundInPd(format!("region for key {key:?}")))?;
        Ok(RegionInfo { meta, leader: resp.leader.filter(|p| p.id != 0) })
    }

    pub async fn get_store(&self, store_id: u64) -> Result<metapb::Store> {
        let resp: pdpb::GetStoreResponse =
            self.call(GET_STORE, |header| pdpb::GetStoreRequest { header: Some(header), store_id }).await?;
        resp.store.ok_or_else(|| Error::NotFoundInPd(format!("store {store_id}")))
    }
}

#[cfg(test)]
#[allow(clippy::result_large_err)] // fake servers answer with a `tonic::Status`, as real ones do
mod tests {
    use std::sync::atomic::{AtomicBool, Ordering};

    use super::*;
    use crate::fake::{self, Calls};

    #[test]
    fn the_failed_leader_is_asked_last() {
        let pd = Pd {
            endpoints: vec!["a:1".into(), "d:4".into()],
            members: Mutex::new(vec!["http://a:1".into(), "http://b:2".into(), "http://c:3".into()]),
            channels: channels(),
            leader: Mutex::new(None),
            failed: Mutex::new(None),
        };
        assert_eq!(pd.candidates(), ["http://a:1", "http://b:2", "http://c:3", "d:4"]);
        pd.forget_leader("http://a:1");
        assert_eq!(pd.candidates(), ["http://b:2", "http://c:3", "d:4", "http://a:1"]);
    }

    fn channels() -> Arc<Channels> {
        Arc::new(Channels::new(Duration::from_secs(1), Duration::from_secs(2)))
    }

    #[tokio::test]
    async fn an_answer_is_not_retried_as_a_leader_failure() {
        let calls = Arc::new(Calls::default());
        let (c, addr) = (calls.clone(), Arc::new(Mutex::new(String::new())));
        let a = addr.clone();
        let pd = fake::serve(Arc::new(move |path: &str, _: &[u8]| {
            c.record(path);
            match path {
                GET_MEMBERS => Ok(fake::members(&a.lock().unwrap(), &[])),
                _ => Err(tonic::Status::failed_precondition("mismatch cluster id")),
            }
        }))
        .await;
        *addr.lock().unwrap() = pd.clone();
        let pd = Pd::connect(vec![pd], channels()).await.unwrap();
        let err = pd.get_region(b"k").await.unwrap_err();
        assert!(
            matches!(&err, Error::Grpc { status, .. } if status.code() == tonic::Code::FailedPrecondition),
            "{err}"
        );
        assert!(!is_unreachable(&err));
        assert_eq!(calls.count(GET_REGION), 1, "sent once");
        assert_eq!(calls.count(GET_MEMBERS), 1, "the leader was not dropped");
    }

    #[tokio::test]
    async fn a_new_leader_is_found_among_members_not_configured() {
        let down = Arc::new(AtomicBool::new(false));
        let unavailable = || Err(tonic::Status::unavailable("connection refused"));
        // The only member the user configures (`first`) and the old leader go down; `third`,
        // known only from `GetMembers`, takes over.
        let third_addr = Arc::new(Mutex::new(String::new()));
        let t = third_addr.clone();
        let third = fake::serve(Arc::new(move |path: &str, _: &[u8]| match path {
            GET_MEMBERS => Ok(fake::members(&t.lock().unwrap(), &[])),
            _ => Ok(fake::whole_region()),
        }))
        .await;
        *third_addr.lock().unwrap() = third.clone();
        let d = down.clone();
        let old_leader =
            fake::serve(Arc::new(
                move |_: &str, _: &[u8]| {
                    if d.load(Ordering::SeqCst) { unavailable() } else { Ok(fake::whole_region()) }
                },
            ))
            .await;
        let (d, l, t) = (down.clone(), old_leader.clone(), third.clone());
        let first_addr = Arc::new(Mutex::new(String::new()));
        let f = first_addr.clone();
        let first = fake::serve(Arc::new(move |_: &str, _: &[u8]| {
            if d.load(Ordering::SeqCst) { unavailable() } else { Ok(fake::members(&l, &[&f.lock().unwrap(), &l, &t])) }
        }))
        .await;
        *first_addr.lock().unwrap() = first.clone();

        let pd = Pd::connect(vec![first], channels()).await.unwrap();
        assert_eq!(pd.get_region(b"k").await.unwrap().id(), 1);
        down.store(true, Ordering::SeqCst);
        assert_eq!(pd.get_region(b"k").await.unwrap().id(), 1, "answered by the new leader");
        assert_eq!(pd.leader().await.unwrap().addr, format!("http://{third}"));
    }
}
