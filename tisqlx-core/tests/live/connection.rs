use futures_util::TryStreamExt;
use tisqlx_core::*;

use crate::common::*;

#[tokio::test]
#[ignore = "needs a TiDB: run with `make test-live`"]
async fn select_one_text_and_binary() {
    require_db!();
    let mut conn = TiConnection::connect(&base_url()).await.unwrap();
    assert!(conn.tidb_version().unwrap() >= TiDbVersion::MINIMUM);

    let rows = raw_sql("SELECT 1, 'a', NULL").fetch_all(&mut conn).await.unwrap();
    assert_eq!(rows.len(), 1);
    let v: i64 = rows[0].get(0);
    let s: String = rows[0].get(1);
    let n: Option<String> = rows[0].get(2);
    assert_eq!((v, s.as_str(), n), (1, "a", None));

    let (a, b): (i64, String) =
        query_as("SELECT ? + 1, CONCAT(?, '!')").bind(41i64).bind("hi").fetch_one(&mut conn).await.unwrap();
    assert_eq!((a, b.as_str()), (42, "hi!"));
    conn.ping().await.unwrap();
    conn.close().await.unwrap();
}

#[tokio::test]
#[ignore = "needs a TiDB: run with `make test-live`"]
async fn multi_statement_raw() {
    require_db!();
    let mut conn = TiConnection::connect(&base_url()).await.unwrap();
    let mut s = raw_sql("SELECT 1; SELECT 2 UNION ALL SELECT 3").fetch(&mut conn);
    let mut got = vec![];
    while let Some(r) = s.try_next().await.unwrap() {
        got.push(r.get::<i64, _>(0));
    }
    drop(s);
    // Result sets arrive in order; rows inside a UNION ALL have no guaranteed order in TiDB.
    assert_eq!(got[0], 1);
    got[1..].sort();
    assert_eq!(got, vec![1, 2, 3]);
}

#[tokio::test]
#[ignore = "needs a TiDB: run with `make test-live`"]
async fn auth_caching_sha2_and_native() {
    require_db!();
    let o: ConnectOptions = base_url().parse().unwrap();
    // Test accounts with no privileges (CURRENT_USER() needs none).
    let mut admin = o.connect().await.unwrap();
    admin
        .execute_raw(
            "CREATE USER IF NOT EXISTS 'tisqlx_sha'@'%' IDENTIFIED WITH caching_sha2_password BY 'pw';
             CREATE USER IF NOT EXISTS 'tisqlx_nat'@'%' IDENTIFIED WITH mysql_native_password BY 'pw'",
        )
        .await
        .unwrap();
    let who = |user: &'static str, opts: ConnectOptions| async move {
        let mut c = TiConnection::connect_with(&opts).await.unwrap_or_else(|e| panic!("{user}: {e}"));
        let who: String = query_scalar("SELECT CURRENT_USER()").fetch_one(&mut c).await.unwrap();
        assert!(who.starts_with(user), "{who}");
    };
    // native password works on every transport
    who("tisqlx_nat", o.clone().username("tisqlx_nat").password("pw").ssl_mode(SslMode::Disabled)).await;
    who("tisqlx_nat", o.clone().username("tisqlx_nat").password("pw").ssl_mode(SslMode::Required)).await;
    // caching_sha2 full auth over TLS
    who("tisqlx_sha", o.clone().username("tisqlx_sha").password("pw").ssl_mode(SslMode::Required)).await;
    // ... and over the Unix socket, when present
    match socket() {
        Some(path) => {
            who("tisqlx_sha", o.clone().username("tisqlx_sha").password("pw").ssl_mode(SslMode::Disabled).socket(path))
                .await
        }
        None => eprintln!("socket auth not tested: set TISQLX_TEST_SOCKET"),
    }
    // ... but not over plain TCP: clear error
    let e = TiConnection::connect_with(&o.clone().username("tisqlx_sha").password("pw").ssl_mode(SslMode::Disabled))
        .await
        .unwrap_err();
    assert!(e.to_string().contains("requires TLS"), "{e}");
    // wrong password
    for user in ["tisqlx_sha", "tisqlx_nat"] {
        let bad =
            TiConnection::connect_with(&o.clone().username(user).password("nope").ssl_mode(SslMode::Required)).await;
        assert_eq!(bad.unwrap_err().as_database_error().map(|d| d.code), Some(1045));
    }
}

#[tokio::test]
#[ignore = "needs a TiDB: run with `make test-live`"]
async fn errors_and_recovery() {
    require_db!();
    let mut conn = TiConnection::connect(&base_url()).await.unwrap();
    let e = query("SELECT * FROM no_such_table_xyz").fetch_all(&mut conn).await.unwrap_err();
    assert!(matches!(e.as_database_error().unwrap().code, 1046 | 1146), "{e}");
    // Wrong param count.
    assert!(query("SELECT ?").fetch_all(&mut conn).await.is_err());
    // Connection still usable.
    let v: i64 = query_scalar("SELECT 7").fetch_one(&mut conn).await.unwrap();
    assert_eq!(v, 7);

    // Dropping a stream mid-result leaves the connection usable.
    {
        let mut s = raw_sql("SELECT 1 UNION ALL SELECT 2 UNION ALL SELECT 3").fetch(&mut conn);
        s.try_next().await.unwrap();
    }
    let first = query("SELECT * FROM (SELECT 1 a UNION ALL SELECT 2) t").fetch_optional(&mut conn).await.unwrap();
    assert!(first.is_some());
    let v: i64 = query_scalar("SELECT 8").fetch_one(&mut conn).await.unwrap();
    assert_eq!(v, 8);
}

#[tokio::test]
#[ignore = "needs a TiDB: run with `make test-live`"]
async fn statement_cache_eviction() {
    require_db!();
    let opts: ConnectOptions = base_url().parse::<ConnectOptions>().unwrap().statement_cache_capacity(3);
    let mut conn = opts.connect().await.unwrap();
    for i in 0..10i64 {
        let sql = format!("SELECT ? + {i}");
        let v: i64 = query_scalar(sql).bind(1i64).fetch_one(&mut conn).await.unwrap();
        assert_eq!(v, 1 + i);
    }
    assert_eq!(conn.cached_statements_size(), 3);
    conn.ping().await.unwrap();
}

#[tokio::test]
#[ignore = "needs a TiDB: run with `make test-live`"]
async fn large_packets() {
    require_db!();
    let mut conn = TiConnection::connect(&base_url()).await.unwrap();
    let n = 17 * 1024 * 1024;
    let s: String = query_scalar("SELECT REPEAT('x', 17*1024*1024)").fetch_one(&mut conn).await.unwrap();
    assert_eq!(s.len(), n);
    let r = raw_sql("SELECT REPEAT('y', 17*1024*1024)").fetch_one(&mut conn).await.unwrap();
    assert_eq!(r.get::<&str, _>(0).len(), n);
    // 18 bytes of COM_STMT_EXECUTE header: exactly one full frame, then the empty terminator
    let blob = vec![7u8; 0xFF_FFFF - 18];
    let len: i64 = query_scalar("SELECT LENGTH(?)").bind(&blob).fetch_one(&mut conn).await.unwrap();
    assert_eq!(len as usize, blob.len());
    let blob = vec![7u8; n];
    let len: i64 = query_scalar("SELECT LENGTH(?)").bind(&blob).fetch_one(&mut conn).await.unwrap();
    assert_eq!(len as usize, n);
    let v: i64 = query_scalar("SELECT 1").fetch_one(&mut conn).await.unwrap();
    assert_eq!(v, 1);
}

#[tokio::test]
#[ignore = "needs a TiDB: run with `make test-live`"]
async fn cached_statement_survives_ddl() {
    require_db!();
    let opts = fresh_db("ddlcache").await;
    let mut conn = opts.connect().await.unwrap();
    conn.execute_raw("CREATE TABLE d (id INT PRIMARY KEY); INSERT INTO d VALUES (1)").await.unwrap();
    assert_eq!(query("SELECT * FROM d").fetch_one(&mut conn).await.unwrap().len(), 1);
    conn.execute_raw("ALTER TABLE d ADD COLUMN x INT DEFAULT 5").await.unwrap();
    let r = query("SELECT * FROM d").fetch_one(&mut conn).await.unwrap();
    assert_eq!(r.get::<i32, _>("x"), 5);
}

#[tokio::test]
#[ignore = "needs a TiDB: run with `make test-live`"]
async fn tls_config_is_built_per_options() {
    require_db!();
    let tls: ConnectOptions = base_url().parse::<ConnectOptions>().unwrap().ssl_mode(SslMode::Required);
    // the cached rustls config is reused across connections from the same options
    for _ in 0..2 {
        let mut c = tls.connect().await.unwrap();
        let row = raw_sql("SHOW STATUS LIKE 'Ssl_cipher'").fetch_one(&mut c).await.unwrap();
        assert!(!row.get::<String, _>(1).is_empty(), "the session is not encrypted");
    }
    // a clone changed to verify-identity must not reuse the permissive config:
    // the test server's self-signed certificate is rejected
    let strict = tls.clone().ssl_mode(SslMode::VerifyIdentity);
    assert!(matches!(strict.connect().await, Err(Error::Tls(_))));
    // ... while the original still connects
    tls.connect().await.unwrap();
    // A CA file turns verification on in `required` and `preferred` (as `verify-ca`): the
    // system roots did not sign the test server's certificate.
    let roots = "/etc/ssl/certs/ca-certificates.crt";
    if std::path::Path::new(roots).exists() {
        for mode in [SslMode::Required, SslMode::Preferred] {
            let with_ca = tls.clone().ssl_mode(mode).ssl_ca(roots);
            assert!(matches!(with_ca.connect().await, Err(Error::Tls(_))), "{mode:?} with a CA file");
        }
    }
}

#[tokio::test]
#[ignore = "needs a TiDB: run with `make test-live`"]
async fn database_name_with_a_backtick() {
    require_db!();
    let mut admin = TiConnection::connect(&base_url()).await.unwrap();
    admin
        .execute_raw("DROP DATABASE IF EXISTS `tisqlx_t_back``tick`; CREATE DATABASE `tisqlx_t_back``tick`")
        .await
        .unwrap();
    let opts = base_url().parse::<ConnectOptions>().unwrap().database("tisqlx_t_back`tick");
    let mut conn = opts.connect().await.unwrap();
    let db: String = query_scalar("SELECT DATABASE()").fetch_one(&mut conn).await.unwrap();
    assert_eq!(db, "tisqlx_t_back`tick");
    admin.execute_raw("DROP DATABASE `tisqlx_t_back``tick`").await.unwrap();
}

#[tokio::test]
#[ignore = "needs a TiDB: run with `make test-live`"]
async fn cached_statement_follows_the_current_database() {
    // A prepared statement keeps the database it was prepared in, and the statement cache is
    // keyed by the SQL alone: a `USE` must empty it.
    require_db!();
    let a = fresh_db("use_a").await;
    let b = fresh_db("use_b").await;
    let mut conn = a.connect().await.unwrap();
    conn.execute_raw(
        "CREATE TABLE t (v INT); INSERT INTO t VALUES (1);
         CREATE TABLE tisqlx_t_use_b.t (v BIGINT, w INT); INSERT INTO tisqlx_t_use_b.t VALUES (2, 3)",
    )
    .await
    .unwrap();
    let v: i64 = query("SELECT * FROM t").fetch_one(&mut conn).await.unwrap().get(0);
    assert_eq!(v, 1);
    conn.execute_raw(&format!("USE {}", b.get_database().unwrap())).await.unwrap();
    let row = query("SELECT * FROM t").fetch_one(&mut conn).await.unwrap();
    assert_eq!((row.get::<i64, _>("v"), row.get::<i32, _>("w")), (2, 3));
    assert_eq!(conn.cached_statements_size(), 1);
}

#[tokio::test]
#[ignore = "needs a TiDB: run with `make test-live`"]
async fn rows_affected_counts_matched_rows() {
    require_db!();
    let opts = fresh_db("foundrows").await;
    let mut conn = opts.connect().await.unwrap();
    conn.execute_raw("CREATE TABLE t (id INT PRIMARY KEY, v INT); INSERT INTO t VALUES (1, 1), (2, 2)").await.unwrap();
    // one row changes, both match
    let r = query("UPDATE t SET v = ? WHERE id > 0").bind(1).execute(&mut conn).await.unwrap();
    assert_eq!(r.rows_affected(), 2);
    let r = conn.execute_raw("UPDATE t SET v = 1").await.unwrap();
    assert_eq!(r.rows_affected(), 2);
}

#[tokio::test]
#[ignore = "needs a TiDB: run with `make test-live`"]
async fn quoted_strings_read_back_in_both_backslash_modes() {
    require_db!();
    let mut conn = TiConnection::connect(&base_url()).await.unwrap();
    for mode in ["''", "'NO_BACKSLASH_ESCAPES'"] {
        conn.execute_raw(&format!("SET SESSION sql_mode = {mode}")).await.unwrap();
        for s in ["plain", "it's", "back\\slash", "nul\0byte", "\\'; DROP TABLE x; --", "é\\"] {
            // The text protocol, as for the driver's own `SET`s: TiDB ignores the mode in
            // prepared statements.
            let sql = format!("SELECT {}", util::quote_str(s));
            let got: String = raw_sql(&sql).fetch_one(&mut conn).await.unwrap().get(0);
            assert_eq!(got, s, "sql_mode {mode}");
        }
    }
}

#[tokio::test]
#[ignore = "needs a TiDB: run with `make test-live`"]
async fn certificates_are_verified_against_a_ca() {
    // The test server's certificate is signed by the CA in `TISQLX_TEST_SSL_CA`, for the IP
    // 127.0.0.1 only (scripts/tidb.sh).
    require_db!();
    let Some(ca) = std::env::var_os("TISQLX_TEST_SSL_CA").map(std::path::PathBuf::from).filter(|p| p.exists()) else {
        eprintln!("skipped: TISQLX_TEST_SSL_CA is not set");
        return;
    };
    let base: ConnectOptions = base_url().parse().unwrap();
    let by_ip = base.clone().host("127.0.0.1");
    let by_name = base.clone().host("localhost");
    let connects = |o: ConnectOptions| async move { o.connect().await.map(drop) };
    // verify-ca checks the chain only: any name passes.
    connects(by_ip.clone().ssl_mode(SslMode::VerifyCa).ssl_ca(&ca)).await.unwrap();
    connects(by_name.clone().ssl_mode(SslMode::VerifyCa).ssl_ca(&ca)).await.unwrap();
    // verify-identity also checks the name.
    connects(by_ip.clone().ssl_mode(SslMode::VerifyIdentity).ssl_ca(&ca)).await.unwrap();
    let wrong_name = connects(by_name.ssl_mode(SslMode::VerifyIdentity).ssl_ca(&ca)).await;
    assert!(matches!(&wrong_name, Err(Error::Tls(e)) if e.to_string().contains("not valid for")), "{wrong_name:?}");
    // Without the CA, the chain does not verify.
    let unknown_ca = connects(by_ip.clone().ssl_mode(SslMode::VerifyCa)).await;
    assert!(matches!(unknown_ca, Err(Error::Tls(_))), "{unknown_ca:?}");
    // A CA file that is not PEM is a TLS configuration error, not a silent fallback.
    let not_pem = std::env::temp_dir().join("tisqlx_not_a_ca.pem");
    std::fs::write(&not_pem, "-----BEGIN CERTIFICATE-----\nnot base64!\n-----END CERTIFICATE-----\n").unwrap();
    let bad = connects(by_ip.clone().ssl_mode(SslMode::VerifyCa).ssl_ca(&not_pem)).await;
    assert!(matches!(bad, Err(Error::Tls(_))), "{bad:?}");
    let missing = connects(by_ip.ssl_mode(SslMode::VerifyCa).ssl_ca("/nonexistent/ca.pem")).await;
    assert!(matches!(&missing, Err(Error::Tls(e)) if e.to_string().contains("reading")), "{missing:?}");
}
