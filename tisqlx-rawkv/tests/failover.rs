//! RawKV failover against PD + 3 TiKV (3 replicas): `make db-rawkv3 test-rawkv-failover`.
//!
//! The tests read the PD address from `TISQLX_TEST_RAWKV3_PD`; without it they skip (or fail,
//! with `TISQLX_TEST_REQUIRE_RAWKV3=1`). They move region leaders with PD operators and stop a
//! TiKV store (`scripts/tidb.sh rawkv-stop-kv`), so they take turns, and pause PD's balance
//! schedulers while they run so that only they move leaders. To show that the failure path was
//! taken, a logger records the client's retries (its `RawKV retry` debug lines).

use std::io::{Read, Write};
use std::net::TcpStream;
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use serde_json::Value;
use tisqlx_rawkv::{Config, KvPair, MAX_SCAN_LIMIT, RawClient};

/// One test at a time: they change the cluster's leaders and stores.
static TURN: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

fn pd_addr() -> Option<String> {
    match std::env::var("TISQLX_TEST_RAWKV3_PD") {
        Ok(pd) if !pd.is_empty() => Some(pd),
        _ => {
            assert!(std::env::var_os("TISQLX_TEST_REQUIRE_RAWKV3").is_none(), "TISQLX_TEST_RAWKV3_PD is not set");
            eprintln!("skipped: set TISQLX_TEST_RAWKV3_PD to a 3-TiKV playground (`make db-rawkv3`)");
            None
        }
    }
}

// ---- the client's retries, from its debug log ----

#[derive(Default)]
struct Retries(Mutex<Vec<String>>);

impl log::Log for Retries {
    fn enabled(&self, m: &log::Metadata<'_>) -> bool {
        m.target().starts_with("tisqlx_rawkv") && m.level() <= log::Level::Debug
    }

    fn log(&self, record: &log::Record<'_>) {
        let line = record.args().to_string();
        if self.enabled(record.metadata()) && line.starts_with("RawKV retry") {
            self.0.lock().unwrap().push(line);
        }
    }

    fn flush(&self) {}
}

/// The retries logged since the last call.
fn take_retries() -> Vec<String> {
    static RETRIES: OnceLock<&'static Retries> = OnceLock::new();
    let retries = RETRIES.get_or_init(|| {
        let r: &'static Retries = Box::leak(Box::default());
        log::set_logger(r).expect("no other logger in this test binary");
        log::set_max_level(log::LevelFilter::Debug);
        r
    });
    std::mem::take(&mut *retries.0.lock().unwrap())
}

// ---- PD's HTTP API (what pd-ctl uses) ----

/// One request to PD's HTTP API; the JSON answer (a plain message becomes a JSON string).
fn pd_http(pd: &str, method: &str, path: &str, body: &str) -> Value {
    match pd_try(pd, method, path, body) {
        Ok(v) => v,
        Err(e) => panic!("PD {method} {path}: {e}"),
    }
}

/// [`pd_http`], with an answer other than 200 as an error.
fn pd_try(pd: &str, method: &str, path: &str, body: &str) -> Result<Value, String> {
    let mut s = TcpStream::connect(pd).expect("connect to PD's HTTP API");
    s.set_read_timeout(Some(Duration::from_secs(10))).unwrap();
    write!(
        s,
        "{method} {path} HTTP/1.0\r\nHost: {pd}\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{body}",
        body.len()
    )
    .unwrap();
    let mut resp = String::new();
    s.read_to_string(&mut resp).unwrap();
    let (head, body) = resp.split_once("\r\n\r\n").expect("an HTTP answer");
    let value = serde_json::from_str(body).unwrap_or_else(|_| Value::String(body.trim().to_owned()));
    match head.split(' ').nth(1) {
        Some("200") => Ok(value),
        status => Err(format!("{} {value}", status.unwrap_or("?"))),
    }
}

/// Pauses (or with 0, resumes) PD's schedulers that move leaders and peers on their own.
fn pause_balancing(pd: &str, secs: u64) {
    for s in ["balance-leader-scheduler", "balance-region-scheduler", "balance-hot-region-scheduler"] {
        pd_http(pd, "POST", &format!("/pd/api/v1/schedulers/{s}"), &format!(r#"{{"delay": {secs}}}"#));
    }
}

/// Resumes PD's schedulers when dropped.
struct Balancing<'a>(&'a str);

impl Drop for Balancing<'_> {
    fn drop(&mut self) {
        pause_balancing(self.0, 0);
    }
}

#[derive(Debug)]
struct Region {
    id: u64,
    leader_store: u64,
    stores: Vec<u64>,
}

fn region_of(v: &Value) -> Region {
    let id = v["id"].as_u64().expect("a region");
    let leader_store = v["leader"]["store_id"].as_u64().unwrap_or(0);
    let stores = v["peers"].as_array().unwrap().iter().map(|p| p["store_id"].as_u64().unwrap()).collect();
    Region { id, leader_store, stores }
}

/// The region holding `key`, once it has a voter on each of the 3 stores and a leader.
fn region_for(pd: &str, key: &[u8]) -> Region {
    let escaped: String = key
        .iter()
        .map(|&b| if b.is_ascii_alphanumeric() { (b as char).to_string() } else { format!("%{b:02X}") })
        .collect();
    let start = Instant::now();
    loop {
        let r = region_of(&pd_http(pd, "GET", &format!("/pd/api/v1/region/key/{escaped}"), ""));
        if r.stores.len() == 3 && r.leader_store != 0 {
            return r;
        }
        assert!(start.elapsed() < Duration::from_secs(60), "region never had 3 replicas: {r:?}");
        std::thread::sleep(Duration::from_millis(500));
    }
}

/// Moves the leader of `region` to the first of `stores` PD accepts, with a PD operator
/// (`pd-ctl operator add transfer-leader`), and waits until PD reports it there. Returns that
/// store. PD refuses a store restarted moments ago (by the other test) for about 30 s.
fn transfer_leader(pd: &str, region: u64, stores: &[u64]) -> u64 {
    let start = Instant::now();
    let store = 'accepted: loop {
        for &store in stores {
            let op = format!(r#"{{"name": "transfer-leader", "region_id": {region}, "to_store_id": {store}}}"#);
            match pd_try(pd, "POST", "/pd/api/v1/operators", &op) {
                Ok(_) => break 'accepted store,
                Err(e) => eprintln!("PD refuses to move region {region} to store {store}: {e}"),
            }
        }
        assert!(start.elapsed() < Duration::from_secs(60), "PD refuses to move region {region} to {stores:?}");
        std::thread::sleep(Duration::from_millis(500));
    };
    while region_of(&pd_http(pd, "GET", &format!("/pd/api/v1/region/id/{region}"), "")).leader_store != store {
        assert!(start.elapsed() < Duration::from_secs(80), "leader of region {region} never moved to store {store}");
        std::thread::sleep(Duration::from_millis(100));
    }
    store
}

/// The address (`host:port`) of each store, by id.
fn store_addr(pd: &str, store: u64) -> String {
    let stores = pd_http(pd, "GET", "/pd/api/v1/stores", "");
    let s = stores["stores"].as_array().unwrap().iter().find(|s| s["store"]["id"].as_u64() == Some(store));
    s.expect("the store")["store"]["address"].as_str().unwrap().to_owned()
}

// ---- stopping a store ----

/// Runs `scripts/tidb.sh <action> <port>` (`rawkv-stop-kv`, `rawkv-start-kv`) on the cluster
/// whose PD is `pd`.
fn tikv(action: &str, pd: &str, port: u16) -> bool {
    // The playground puts PD on 2379 + offset: give the script that offset.
    let pd_port: u16 = pd.rsplit_once(':').unwrap().1.parse().unwrap();
    let script = concat!(env!("CARGO_MANIFEST_DIR"), "/../scripts/tidb.sh");
    let status = std::process::Command::new(script)
        .args([action, &port.to_string()])
        .env("RAWKV_PORT_OFFSET", (pd_port - 2379).to_string())
        .env("RAWKV_KV", "3")
        .status();
    status.is_ok_and(|s| s.success())
}

/// Starts a stopped TiKV again when dropped, so a failing test leaves the cluster whole.
struct StartOnDrop<'a>(&'a str, Option<u16>);

impl Drop for StartOnDrop<'_> {
    fn drop(&mut self) {
        if let Some(port) = self.1.take()
            && !tikv("rawkv-start-kv", self.0, port)
        {
            eprintln!("could not start the TiKV on port {port} again: `scripts/tidb.sh rawkv-start-kv {port}`");
        }
    }
}

// ---- keys ----

fn prefix(test: &str) -> Vec<u8> {
    let nanos = SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_nanos();
    format!("tisqlx-test/{test}/{nanos}/").into_bytes()
}

fn key(prefix: &[u8], suffix: impl AsRef<[u8]>) -> Vec<u8> {
    [prefix, suffix.as_ref()].concat()
}

fn prefix_end(prefix: &[u8]) -> Vec<u8> {
    let mut end = prefix.to_vec();
    *end.last_mut().unwrap() += 1;
    end
}

/// Writes, reads, scans and deletes under `p`: every kind of request, all of which must succeed.
async fn exercise(kv: &RawClient, p: &[u8], round: &str) {
    let pairs: Vec<KvPair> = (0..20).map(|i| KvPair::new(key(p, format!("{round}-{i:02}")), round)).collect();
    kv.batch_put(pairs.clone()).await.unwrap();
    kv.put(key(p, format!("{round}-single")), round).await.unwrap();
    assert_eq!(kv.get(key(p, format!("{round}-single"))).await.unwrap(), Some(round.as_bytes().to_vec()));
    let got = kv.batch_get(pairs.iter().map(|p| p.key.clone())).await.unwrap();
    assert_eq!(got, pairs);
    let start = key(p, format!("{round}-"));
    let end = key(p, format!("{round}."));
    assert_eq!(kv.scan(start.clone(), end.clone(), MAX_SCAN_LIMIT).await.unwrap().len(), 21);
    kv.delete(key(p, format!("{round}-single"))).await.unwrap();
    kv.delete_range(start.clone(), end.clone()).await.unwrap();
    assert!(kv.scan(start, end, 10).await.unwrap().is_empty());
}

#[tokio::test]
#[ignore = "needs PD + 3 TiKV: run with `make test-rawkv-failover`"]
async fn follows_leader_transfers() {
    let Some(pd) = pd_addr() else { return };
    let _turn = TURN.lock().await;
    pause_balancing(&pd, 300);
    let _balancing = Balancing(&pd);
    let kv = RawClient::connect([pd.clone()]).await.unwrap();
    let p = prefix("leader");
    let k = key(&p, "k");
    kv.put(k.clone(), "v").await.unwrap();
    let region = region_for(&pd, &k);
    let mut leader = region.leader_store;

    for round in 0..3 {
        // The client knows the current leader...
        assert_eq!(kv.get(k.clone()).await.unwrap(), Some(b"v".to_vec()));
        take_retries();
        // ...which moves to another store: the next one if PD accepts it, so each gets it in turn.
        let i = region.stores.iter().position(|&s| s == leader).unwrap();
        let n = region.stores.len();
        let others: Vec<u64> = (1..n).map(|d| region.stores[(i + d) % n]).collect();
        let to = transfer_leader(&pd, region.id, &others);
        assert_eq!(kv.get(k.clone()).await.unwrap(), Some(b"v".to_vec()), "read after the transfer");
        let retries = take_retries();
        eprintln!("round {round}: leader of region {} {leader} -> {to}; retries: {retries:?}", region.id);
        // The old leader answered NotLeader naming the new one, retried at once.
        let tag = format!("RawKV retry now: region {}: ", region.id);
        assert!(
            retries.iter().any(|r| r.starts_with(&tag) && r.contains("not leader")),
            "the read followed a NotLeader: {retries:?}"
        );
        // The cache now has the new leader: no more retries.
        exercise(&kv, &p, &format!("r{round}")).await;
        assert_eq!(take_retries(), Vec::<String>::new(), "the cache routes to the new leader");
        leader = to;
    }
    kv.delete_range(p.clone(), prefix_end(&p)).await.unwrap();
}

#[tokio::test]
#[ignore = "needs PD + 3 TiKV: run with `make test-rawkv-failover`"]
async fn survives_a_stopped_store() {
    let Some(pd) = pd_addr() else { return };
    let _turn = TURN.lock().await;
    pause_balancing(&pd, 300);
    let _balancing = Balancing(&pd);
    // The stopped leader's region elects a new one after TiKV's randomized election timeout,
    // 10 to 20 s by default (`raft-election-timeout-ticks` of 1 s, doubled at most): longer
    // than the default deadline of 20 s in the worst case.
    let config = Config { retry_deadline: Duration::from_secs(30), ..Config::default() };
    let kv = RawClient::connect_with([pd.clone()], config).await.unwrap();
    let p = prefix("store");
    let k = key(&p, "k");
    kv.put(k.clone(), "v").await.unwrap();
    let region = region_for(&pd, &k);
    let addr = store_addr(&pd, region.leader_store);
    let port: u16 = addr.rsplit_once(':').unwrap().1.parse().unwrap();
    assert_eq!(kv.get(k.clone()).await.unwrap(), Some(b"v".to_vec()), "the client knows the leader");
    take_retries();

    // The store holding the leader crashes (SIGKILL).
    assert!(tikv("rawkv-stop-kv", &pd, port), "stop the TiKV on {addr}");
    let mut restart = StartOnDrop(&pd, Some(port));
    let stopped = Instant::now();
    assert_eq!(kv.get(k.clone()).await.unwrap(), Some(b"v".to_vec()), "read while the leader's store is down");
    let took = stopped.elapsed();
    let retries = take_retries();
    let new = region_for(&pd, &k);
    eprintln!(
        "store {} ({addr}) stopped: read took {took:?}, {} retries, leader now on store {}; first retries: {:?}",
        region.leader_store,
        retries.len(),
        new.leader_store,
        &retries[..retries.len().min(5)]
    );
    assert_ne!(new.leader_store, region.leader_store, "a new leader was elected");
    assert!(retries.iter().any(|r| r.contains(&addr)), "the read hit the stopped store first: {retries:?}");
    exercise(&kv, &p, "down").await;

    // The store comes back; everything keeps working.
    restart.1 = None;
    assert!(tikv("rawkv-start-kv", &pd, port), "start the TiKV on {addr} again");
    exercise(&kv, &p, "back").await;
    assert_eq!(kv.get(k.clone()).await.unwrap(), Some(b"v".to_vec()));
    kv.delete_range(p.clone(), prefix_end(&p)).await.unwrap();
}
