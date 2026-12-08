//! The public API around queries: every executor (`&Pool`, `&mut PoolConnection`,
//! `&mut Transaction`), row accessors, column type names, and error helpers.

use tisqlx_core::*;

use crate::common::*;

#[tokio::test]
#[ignore = "needs a TiDB: run with `make test-live`"]
async fn every_executor_runs_and_describes() {
    require_db!();
    let opts = fresh_db("api_exec").await;
    let pool = Pool::connect_with(opts).await.unwrap();
    raw_sql("CREATE TABLE t (id BIGINT PRIMARY KEY, name VARCHAR(20))").execute(&pool).await.unwrap();
    let sql = "SELECT id, name FROM t WHERE id = ?";

    // &Pool
    query("INSERT INTO t VALUES (1, 'a')").execute(&pool).await.unwrap();
    let d = Executor::describe(&pool, sql).await.unwrap();
    assert_eq!((d.columns.len(), d.params.len()), (2, 1));
    // &mut PoolConnection
    let mut conn = pool.acquire().await.unwrap();
    let name: String = query_scalar("SELECT name FROM t WHERE id = ?").bind(1).fetch_one(&mut conn).await.unwrap();
    assert_eq!(name, "a");
    assert_eq!(Executor::describe(&mut conn, sql).await.unwrap().columns[1].name, "name");
    // &mut Transaction
    let mut tx = conn.begin().await.unwrap();
    query("INSERT INTO t VALUES (2, 'b')").execute(&mut tx).await.unwrap();
    let n: i64 = query_scalar("SELECT COUNT(*) FROM t").fetch_one(&mut tx).await.unwrap();
    assert_eq!(n, 2);
    assert_eq!(Executor::describe(&mut tx, sql).await.unwrap().params.len(), 1);
    tx.rollback().await.unwrap();
    let n: i64 = query_scalar("SELECT COUNT(*) FROM t").fetch_one(&pool).await.unwrap();
    assert_eq!(n, 1);
}

#[tokio::test]
#[ignore = "needs a TiDB: run with `make test-live`"]
async fn row_accessors() {
    require_db!();
    let mut conn = TiConnection::connect(&base_url()).await.unwrap();
    for row in [
        query("SELECT 1 AS a, NULL AS b, 'x' AS c").fetch_one(&mut conn).await.unwrap(),
        raw_sql("SELECT 1 AS a, NULL AS b, 'x' AS c").fetch_one(&mut conn).await.unwrap(),
    ] {
        assert_eq!(row.len(), 3);
        assert!(!row.is_empty());
        assert_eq!(row.columns().iter().map(|c| c.name.as_str()).collect::<Vec<_>>(), ["a", "b", "c"]);
        assert_eq!(row.column("c").name, "c");
        assert_eq!(row.column(0usize).name, "a");
        let b = row.try_get_raw("b").unwrap();
        assert!(b.is_null());
        assert_eq!(b.format(), row.format());
        assert!(b.as_bytes().is_err() && b.as_str().is_err());
        assert!(format!("{b:?}").contains("ValueRef"));
        assert_eq!(row.try_get_raw("c").unwrap().as_str().unwrap(), "x");
        let debug = format!("{row:?}");
        assert!(debug.contains("\"a\"") && debug.contains("None"), "{debug}");
        assert!(matches!(row.try_get::<i64, _>(7usize), Err(Error::ColumnIndexOutOfBounds { index: 7, len: 3 })));
        assert!(matches!(row.try_get::<i64, _>("nope"), Err(Error::ColumnNotFound(ref n)) if n == "nope"));
        let null = row.try_get::<i64, _>("b").unwrap_err();
        assert!(null.to_string().contains("unexpected NULL"), "{null}");
        assert_eq!(row.try_get::<Option<i64>, _>("b").unwrap(), None);
    }
}

#[tokio::test]
#[ignore = "needs a TiDB: run with `make test-live`"]
async fn column_type_names() {
    require_db!();
    let opts = fresh_db("api_types").await;
    let mut conn = opts.connect().await.unwrap();
    let columns = [
        ("BOOLEAN", "BOOLEAN"),
        ("TINYINT", "TINYINT"),
        ("TINYINT UNSIGNED", "TINYINT UNSIGNED"),
        ("SMALLINT", "SMALLINT"),
        ("SMALLINT UNSIGNED", "SMALLINT UNSIGNED"),
        ("MEDIUMINT", "MEDIUMINT"),
        ("MEDIUMINT UNSIGNED", "MEDIUMINT UNSIGNED"),
        ("INT", "INT"),
        ("INT UNSIGNED", "INT UNSIGNED"),
        ("BIGINT", "BIGINT"),
        ("BIGINT UNSIGNED", "BIGINT UNSIGNED"),
        ("FLOAT", "FLOAT"),
        ("DOUBLE", "DOUBLE"),
        ("DECIMAL(10,2)", "DECIMAL"),
        ("DATE", "DATE"),
        ("TIME", "TIME"),
        ("DATETIME", "DATETIME"),
        ("TIMESTAMP NULL", "TIMESTAMP"),
        ("YEAR", "YEAR"),
        ("BIT(3)", "BIT"),
        ("JSON", "JSON"),
        ("ENUM('a','b')", "ENUM"),
        ("SET('a','b')", "SET"),
        ("BLOB", "BLOB"),
        ("TEXT", "TEXT"),
        ("VARBINARY(10)", "VARBINARY"),
        ("VARCHAR(10)", "VARCHAR"),
        ("BINARY(4)", "BINARY"),
        ("CHAR(4)", "CHAR"),
    ];
    let defs: Vec<String> = columns.iter().enumerate().map(|(i, (ty, _))| format!("c{i} {ty}")).collect();
    conn.execute_raw(&format!("CREATE TABLE t ({})", defs.join(", "))).await.unwrap();
    let d = conn.describe("SELECT * FROM t").await.unwrap();
    for (col, (ty, name)) in d.columns.iter().zip(columns) {
        assert_eq!(col.type_info.name(), name, "{ty}");
        assert_eq!(col.type_info.to_string(), name);
    }
    let null = conn.describe("SELECT NULL").await.unwrap();
    assert_eq!(null.columns[0].type_info.name(), "NULL");
}

#[tokio::test]
#[ignore = "needs a TiDB: run with `make test-live`"]
async fn database_error_helpers() {
    require_db!();
    let opts = fresh_db("api_errors").await;
    let mut conn = opts.connect().await.unwrap();
    conn.execute_raw(
        "CREATE TABLE p (id INT PRIMARY KEY);
         CREATE TABLE c (id INT PRIMARY KEY, p INT, CONSTRAINT fk FOREIGN KEY (p) REFERENCES p (id));
         INSERT INTO p VALUES (1); INSERT INTO c VALUES (1, 1)",
    )
    .await
    .unwrap();
    let dup = err(&mut conn, "INSERT INTO p VALUES (1)").await;
    assert!(dup.is_unique_violation() && !dup.is_foreign_key_violation());
    assert_eq!(dup.sql_state.as_deref(), Some("23000"));
    assert!(err(&mut conn, "INSERT INTO c VALUES (2, 99)").await.is_foreign_key_violation());
    assert!(err(&mut conn, "DELETE FROM p WHERE id = 1").await.is_foreign_key_violation());
    // (CHECK constraints need a GLOBAL variable: not on a shared test server.)
    assert!(err(&mut conn, "SELECT * FROM missing").await.code == 1146);
}

/// The server error `sql` fails with, checking the helpers every error shares.
async fn err(conn: &mut TiConnection, sql: &str) -> DatabaseError {
    let e = conn.execute_raw(sql).await.unwrap_err();
    let d = e.as_database_error().cloned().unwrap_or_else(|| panic!("{e}"));
    assert!(!e.is_retryable() && !d.is_write_conflict(), "{e}");
    assert!(d.to_string().starts_with(&d.code.to_string()), "{d}");
    d
}

#[tokio::test]
#[ignore = "needs a TiDB: run with `make test-live`"]
async fn cached_statements_share_their_column_metadata() {
    // A cached statement's result metadata is matched by its bytes and reused, not decoded
    // again on every execute: rows of later executes share one column list.
    require_db!();
    let mut conn = TiConnection::connect(&base_url()).await.unwrap();
    let sql = "SELECT 1 AS a, 'x' AS b, ? AS c";
    let mut lists = Vec::new();
    for i in 0..3i64 {
        let row = query(sql).bind(i).fetch_one(&mut conn).await.unwrap();
        assert_eq!(row.get::<i64, _>("c"), i);
        lists.push(row.columns().as_ptr());
    }
    assert_eq!(lists[1], lists[2], "the third execute decoded the metadata again");
}
