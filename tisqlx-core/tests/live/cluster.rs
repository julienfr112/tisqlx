//! Behaviour that needs a real cluster (PD + TiKV + TiFlash, two TiDB nodes):
//! `make db-cluster && make test-cluster`. Skipped otherwise.

use std::time::{Duration, Instant};

use tisqlx_core::*;
use tokio::sync::RwLock;

use crate::common::*;

/// Held shared by every cluster test, and exclusively by the one that stops a TiDB node, so
/// the others never run while a node is down.
static NODES_UP: RwLock<()> = RwLock::const_new(());

/// The two TiDB nodes and a shared hold on [`NODES_UP`], or return (test skipped).
macro_rules! require_cluster {
    () => {
        match cluster() {
            Some(c) => (c, NODES_UP.read().await),
            None => return,
        }
    };
}

#[tokio::test]
#[ignore = "needs a TiDB cluster: run with `make test-cluster`"]
async fn reads_from_tiflash() {
    let (c, _up) = require_cluster!();
    let (a, _) = fresh_cluster_db("tiflash", &c).await;
    let mut conn = a.connect().await.unwrap();
    conn.execute_raw(
        "CREATE TABLE t (id INT PRIMARY KEY, v INT); INSERT INTO t VALUES (1, 10), (2, 20); \
         ALTER TABLE t SET TIFLASH REPLICA 1",
    )
    .await
    .unwrap();
    let mut available = false;
    for _ in 0..120 {
        let n: i64 = query_scalar(
            "SELECT COUNT(*) FROM information_schema.tiflash_replica WHERE table_schema = DATABASE() AND available = 1",
        )
        .fetch_one(&mut conn)
        .await
        .unwrap();
        if n == 1 {
            available = true;
            break;
        }
        tokio::time::sleep(Duration::from_millis(500)).await;
    }
    assert!(available, "TiFlash replica became available");
    // TiFlash only: the plan must use it, or the query fails
    conn.set_isolation_read_engines(&[Engine::TiFlash]).await.unwrap();
    let sum: rust_decimal::Decimal = query_scalar("SELECT SUM(v) FROM t").fetch_one(&mut conn).await.unwrap();
    assert_eq!(sum, rust_decimal::Decimal::from(30));
    let plan: Vec<String> = query_scalar("EXPLAIN SELECT SUM(v) FROM t").fetch_all(&mut conn).await.unwrap();
    let plan = plan.join("\n");
    let explain = raw_sql("EXPLAIN SELECT SUM(v) FROM t").fetch_all(&mut conn).await.unwrap();
    let tasks: Vec<String> = explain.iter().map(|r| r.get::<String, _>("task")).collect();
    assert!(tasks.iter().any(|t| t.contains("tiflash")), "plan uses TiFlash: {tasks:?}\n{plan}");
}

#[tokio::test]
#[ignore = "needs a TiDB cluster: run with `make test-cluster`"]
async fn ddl_on_another_node_invalidates_cached_statements() {
    let (c, _up) = require_cluster!();
    let (a, b) = fresh_cluster_db("ddl2", &c).await;
    let mut on_a = a.connect().await.unwrap();
    let mut on_b = b.connect().await.unwrap();
    assert_ne!(on_a.connection_id(), 0);
    on_a.execute_raw("CREATE TABLE t (id INT PRIMARY KEY); INSERT INTO t VALUES (1)").await.unwrap();
    let row = query("SELECT * FROM t WHERE id = ?").bind(1).fetch_one(&mut on_a).await.unwrap();
    assert_eq!(row.len(), 1);
    // node B changes the schema; node A's cached prepared statement is now stale
    on_b.execute_raw("ALTER TABLE t ADD COLUMN x INT NOT NULL DEFAULT 7").await.unwrap();
    let row = query("SELECT * FROM t WHERE id = ?").bind(1).fetch_one(&mut on_a).await.unwrap();
    assert_eq!(row.len(), 2, "the new column is visible through the cached statement");
    assert_eq!(row.get::<i32, _>("x"), 7);
}

#[tokio::test]
#[ignore = "needs a TiDB cluster: run with `make test-cluster`"]
async fn stale_reads_see_the_past() {
    let (c, _up) = require_cluster!();
    let (a, _) = fresh_cluster_db("stale", &c).await;
    let mut conn = a.connect().await.unwrap();
    conn.execute_raw("CREATE TABLE t (id INT PRIMARY KEY, v INT); INSERT INTO t VALUES (1, 1)").await.unwrap();
    tokio::time::sleep(Duration::from_millis(1500)).await;
    let before: time::PrimitiveDateTime = query_scalar("SELECT NOW(6)").fetch_one(&mut conn).await.unwrap();
    tokio::time::sleep(Duration::from_millis(500)).await;
    conn.execute_raw("UPDATE t SET v = 2 WHERE id = 1").await.unwrap();

    let mut tx = conn.begin_with(&TxnOptions::stale_read(StaleRead::At(before))).await.unwrap();
    let v: i32 = query_scalar("SELECT v FROM t WHERE id = 1").fetch_one(&mut *tx).await.unwrap();
    assert_eq!(v, 1, "read as of before the update");
    tx.commit().await.unwrap();

    // Bounded staleness begins and reads; TiDB may pick any timestamp in the window, so either
    // version. The window must not reach back before the table existed (~2s ago).
    let mut tx =
        conn.begin_with(&TxnOptions::stale_read(StaleRead::MaxStaleness(Duration::from_millis(500)))).await.unwrap();
    let _: i32 = query_scalar("SELECT v FROM t WHERE id = 1").fetch_one(&mut *tx).await.unwrap();
    tx.commit().await.unwrap();
    let v: i32 = query_scalar("SELECT v FROM t WHERE id = 1").fetch_one(&mut conn).await.unwrap();
    assert_eq!(v, 2);
}

#[tokio::test]
#[ignore = "needs a TiDB cluster: run with `make test-cluster`"]
async fn pessimistic_lock_wait_timeout_is_retryable() {
    let (c, _up) = require_cluster!();
    let (a, b) = fresh_cluster_db("locks", &c).await;
    let mut holder = a.connect().await.unwrap();
    let mut waiter = b.connect().await.unwrap();
    holder.execute_raw("CREATE TABLE t (id INT PRIMARY KEY, v INT); INSERT INTO t VALUES (1, 0)").await.unwrap();
    let mut tx = holder.begin_with(&TxnOptions::pessimistic()).await.unwrap();
    query("SELECT * FROM t WHERE id = 1 FOR UPDATE").execute(&mut *tx).await.unwrap();

    waiter.execute_raw("SET SESSION innodb_lock_wait_timeout = 1").await.unwrap();
    let mut wtx = waiter.begin_with(&TxnOptions::pessimistic()).await.unwrap();
    let err = query("UPDATE t SET v = 1 WHERE id = 1").execute(&mut *wtx).await.unwrap_err();
    assert_eq!(err.as_database_error().map(|d| d.code), Some(1205), "{err}");
    assert!(err.is_retryable());
    drop(wtx);
    tx.commit().await.unwrap();
}

#[tokio::test]
#[ignore = "needs a TiDB cluster: run with `make test-cluster`"]
async fn pool_spreads_over_both_tidb_nodes() {
    let (nodes, _up) = require_cluster!();
    let (a, _) = fresh_cluster_db("spread", &nodes).await;
    let urls = [&nodes.0, &nodes.1].map(|u| u.parse::<ConnectOptions>().unwrap());
    let hosts = urls.iter().map(|o| (o.get_host().to_owned(), o.get_port()));
    let pool = PoolOptions::new().min_connections(6).max_connections(6).connect_with(a.hosts(hosts)).await.unwrap();
    let conns: Vec<_> = futures_util::future::try_join_all((0..6).map(|_| pool.acquire())).await.unwrap();
    let mut ports: Vec<u16> = conns.iter().map(|c| c.server_addr().unwrap().port()).collect();
    ports.sort();
    let (p0, p1) = (urls[0].get_port(), urls[1].get_port());
    assert_eq!(ports, [p0, p0, p0, p1, p1, p1], "3 connections on each node");
}

/// Runs `scripts/tidb.sh <action> <node>` (`cluster-stop-db`, `cluster-start-db`) on the TiDB
/// node of the cluster tier listening on `port`.
fn tidb_node(action: &str, node: u16, port: u16) -> bool {
    // The playground's TiDB nodes listen on 4000 + node + offset; give the script that offset.
    let offset = port - 4000 - node;
    let script = concat!(env!("CARGO_MANIFEST_DIR"), "/../scripts/tidb.sh");
    let status = std::process::Command::new(script)
        .args([action, &node.to_string()])
        .env("CLUSTER_PORT_OFFSET", offset.to_string())
        .status();
    status.is_ok_and(|s| s.success())
}

/// Starts a stopped TiDB node again when dropped, so a failing test leaves the cluster whole.
struct StartOnDrop(Option<(u16, u16)>);

impl Drop for StartOnDrop {
    fn drop(&mut self) {
        if let Some((node, port)) = self.0.take()
            && !tidb_node("cluster-start-db", node, port)
        {
            eprintln!("could not start TiDB node {node} again: run `scripts/tidb.sh cluster-start-db {node}`");
        }
    }
}

/// Open connections of `pool` on the server listening on `port`.
fn on_port(pool: &Pool, port: u16) -> u32 {
    let suffix = format!(":{port}");
    pool.host_connections().iter().filter(|(host, _)| host.ends_with(&suffix)).map(|(_, n)| n).sum()
}

/// Checks out `size` connections of `pool` at once and writes a row tagged `phase` on each (the
/// row records the port of the node that took it). Returns the connections whose write
/// succeeded, the sorted ports of those writes, and the number that failed.
async fn write_on_all(pool: &Pool, size: usize, phase: &str) -> (Vec<PoolConnection>, Vec<u16>, usize) {
    let conns: Vec<_> = futures_util::future::try_join_all((0..size).map(|_| pool.acquire())).await.unwrap();
    let (mut kept, mut ports, mut failed) = (Vec::new(), Vec::new(), 0);
    for mut conn in conns {
        let port = conn.server_addr().unwrap().port();
        match query("INSERT INTO t (phase, port) VALUES (?, @@port)").bind(phase).execute(&mut *conn).await {
            Ok(_) => {
                ports.push(port);
                kept.push(conn);
            }
            Err(e) => {
                eprintln!("{phase}: write on port {port} failed: {e}");
                failed += 1;
            }
        }
    }
    ports.sort();
    (kept, ports, failed)
}

#[tokio::test]
#[ignore = "needs a TiDB cluster: run with `make test-cluster`"]
async fn pool_moves_off_a_stopped_tidb_node_and_back() {
    let Some(nodes) = cluster() else { return };
    let _alone = NODES_UP.write().await;
    let (a, _) = fresh_cluster_db("restart", &nodes).await;
    let urls = [&nodes.0, &nodes.1].map(|u| u.parse::<ConnectOptions>().unwrap());
    let (p0, p1) = (urls[0].get_port(), urls[1].get_port());
    let hosts = urls.iter().map(|o| (o.get_host().to_owned(), o.get_port()));
    let mut setup = a.connect().await.unwrap();
    setup
        .execute_raw("CREATE TABLE t (id BIGINT AUTO_INCREMENT PRIMARY KEY, phase VARCHAR(16), port INT)")
        .await
        .unwrap();
    // Default options: connections used moments ago are not pinged, so each one left on the
    // stopped node fails one query (see `PoolOptions::ping_after_idle`), and only those.
    let pool = PoolOptions::new().max_connections(6).connect_with(a.hosts(hosts)).await.unwrap();

    let (conns, ports, failed) = write_on_all(&pool, 6, "before").await;
    assert_eq!((ports, failed), (vec![p0, p0, p0, p1, p1, p1], 0), "3 connections on each node");
    drop(conns);

    // Node 1 crashes (SIGKILL) while its 3 connections sit idle in the pool.
    let stopped_at = Instant::now();
    assert!(tidb_node("cluster-stop-db", 1, p1), "stop TiDB node 1");
    let mut restart = StartOnDrop(Some((1, p1)));
    let (conns, ports, failed) = write_on_all(&pool, 6, "outage").await;
    assert_eq!(failed, 3, "exactly the 3 connections on the stopped node fail, once");
    assert_eq!(ports, [p0, p0, p0]);
    drop(conns);
    // The broken connections are gone; their replacements fail to reach node 1 and land on node 0.
    for round in 0..3 {
        let (conns, ports, failed) = write_on_all(&pool, 6, "outage").await;
        assert_eq!((ports, failed), (vec![p0; 6], 0), "outage round {round}: every write succeeds on node 0");
        drop(conns);
    }
    assert_eq!((on_port(&pool, p0), on_port(&pool, p1)), (6, 0), "{:?}", pool.host_connections());
    eprintln!("node 1 down for {:?}: {:?}", stopped_at.elapsed(), pool.host_connections());

    // Node 1 comes back. Existing connections stay on node 0; replaced ones go to node 1 once
    // its connect backoff (1 s after the failed attempt) is over.
    restart.0 = None;
    assert!(tidb_node("cluster-start-db", 1, p1), "start TiDB node 1 again");
    let back_at = Instant::now();
    let mut rounds = 0;
    loop {
        rounds += 1;
        let (conns, ports, failed) = write_on_all(&pool, 6, "after").await;
        assert_eq!((ports.len(), failed), (6, 0), "after: every write succeeds");
        if (on_port(&pool, p0), on_port(&pool, p1)) == (3, 3) {
            break;
        }
        assert!(
            back_at.elapsed() < Duration::from_secs(40),
            "pool never returned to node 1: {:?}",
            pool.host_connections()
        );
        // Close 3 connections on node 0: the pool opens their replacements on the node with
        // the fewest connections that is not in backoff.
        for conn in conns.into_iter().filter(|c| c.server_addr().unwrap().port() == p0).take(3) {
            conn.close().await.unwrap();
        }
        tokio::time::sleep(Duration::from_millis(250)).await;
    }
    eprintln!("connections back on node 1 {:?} after its restart ({rounds} rounds)", back_at.elapsed());

    let counts: Vec<(String, i32, i64)> =
        raw_sql("SELECT phase, port, COUNT(*) FROM t GROUP BY phase, port ORDER BY 1, 2")
            .fetch_all(&mut setup)
            .await
            .unwrap()
            .iter()
            .map(|r| (r.get(0), r.get(1), r.get(2)))
            .collect();
    eprintln!("writes per phase and node: {counts:?}");
    let ports =
        |phase: &str| counts.iter().filter(|(p, ..)| p == phase).map(|&(_, port, _)| port as u16).collect::<Vec<_>>();
    assert_eq!(ports("before"), [p0, p1]);
    assert_eq!(ports("outage"), [p0], "nothing written on the stopped node");
    assert_eq!(ports("after"), [p0, p1], "node 1 takes writes again");
    let outage: i64 = counts.iter().filter(|(p, ..)| p == "outage").map(|c| c.2).sum();
    assert_eq!(outage, 3 + 3 * 6, "every write that did not fail is there");
}
