//! Instant types (`UtcDateTime`, `OffsetDateTime`) in a session whose time zone is not UTC.

use std::time::Duration;

use time::{Date, Month, OffsetDateTime, PrimitiveDateTime, Time, UtcDateTime, UtcOffset};
use tisqlx_core::pool::PoolOptions;
use tisqlx_core::query::{query, query_scalar, raw_sql};
use tisqlx_core::*;

use crate::common::*;

fn utc(y: i32, mo: u8, d: u8, h: u8, mi: u8) -> UtcDateTime {
    wall(y, mo, d, h, mi).as_utc()
}

fn wall(y: i32, mo: u8, d: u8, h: u8, mi: u8) -> PrimitiveDateTime {
    let date = Date::from_calendar_date(y, Month::try_from(mo).unwrap(), d).unwrap();
    PrimitiveDateTime::new(date, Time::from_hms_micro(h, mi, 0, 123_456).unwrap())
}

/// `NOW()` decoded as an instant matches the client clock (only if the zone is converted right).
async fn assert_now_is_correct(conn: &mut TiConnection) {
    let now: UtcDateTime = query_scalar("SELECT NOW(6)").fetch_one(&mut *conn).await.unwrap();
    let skew = (now - UtcDateTime::now()).whole_seconds().abs();
    assert!(skew < 60, "NOW() decoded {skew}s away from the client clock: {now}");
}

#[tokio::test]
#[ignore = "needs a TiDB: run with `make test-live`"]
async fn instants_round_trip_in_a_non_utc_session() {
    require_db!();
    let opts = fresh_db("tz").await.timezone(Some("Europe/Paris"));
    let mut conn = opts.connect().await.unwrap();
    conn.execute_raw("CREATE TABLE t (id INT PRIMARY KEY, dt DATETIME(6), ts TIMESTAMP(6) NULL)").await.unwrap();
    // summer (+02:00) and winter (+01:00)
    let cases = [
        (1, utc(2026, 7, 1, 12, 0), wall(2026, 7, 1, 14, 0), 7200),
        (2, utc(2026, 1, 15, 23, 30), wall(2026, 1, 16, 0, 30), 3600),
    ];
    for (id, at, _, _) in cases {
        query("INSERT INTO t VALUES (?, ?, ?)").bind(id).bind(at).bind(at).execute(&mut conn).await.unwrap();
    }
    for (id, at, local, offset) in cases {
        // The server received session wall times, and TIMESTAMP stored the right instant.
        let row = query("SELECT dt, ts, UNIX_TIMESTAMP(ts) AS epoch FROM t WHERE id = ?")
            .bind(id)
            .fetch_one(&mut conn)
            .await
            .unwrap();
        assert_eq!(row.get::<PrimitiveDateTime, _>("dt"), local);
        assert_eq!(row.get::<PrimitiveDateTime, _>("ts"), local);
        let epoch: rust_decimal::Decimal = row.get("epoch");
        assert_eq!(epoch.trunc().to_string(), at.unix_timestamp().to_string());
        // Both column types decode back to the same instant, in every instant type and both protocols.
        let text = raw_sql(format!("SELECT dt, ts FROM t WHERE id = {id}")).fetch_one(&mut conn).await.unwrap();
        for r in [&row, &text] {
            for col in ["dt", "ts"] {
                assert_eq!(r.get::<UtcDateTime, _>(col), at, "{col}");
                let fixed = r.get::<OffsetDateTime, _>(col);
                assert_eq!((fixed.to_utc(), fixed.offset().whole_seconds()), (at, offset), "{col}");
            }
        }
        // A bound instant is compared in the session zone too.
        let n: i64 = query_scalar("SELECT COUNT(*) FROM t WHERE ts = ? AND dt = ?")
            .bind(at)
            .bind(at)
            .fetch_one(&mut conn)
            .await
            .unwrap();
        assert_eq!(n, 1);
        let fixed = at.to_offset(UtcOffset::from_whole_seconds(offset).unwrap());
        let n: i64 =
            query_scalar("SELECT COUNT(*) FROM t WHERE ts = ?").bind(fixed).fetch_one(&mut conn).await.unwrap();
        assert_eq!(n, 1);
    }
    let echoed: UtcDateTime = query_scalar("SELECT ?").bind(cases[0].1).fetch_one(&mut conn).await.unwrap();
    assert_eq!(echoed, cases[0].1);
    assert_now_is_correct(&mut conn).await;
}

#[tokio::test]
#[ignore = "needs a TiDB: run with `make test-live`"]
async fn daylight_saving_wall_times_decode_to_the_instant_tidb_stores() {
    // Around DST changes a wall time can be ambiguous or not exist; whatever TiDB makes of it
    // (`UNIX_TIMESTAMP`), decoding must agree, for DATETIME values and stored TIMESTAMPs alike.
    require_db!();
    let opts = fresh_db("tzdst").await;
    for (zone, days) in [("Europe/Paris", [(3u8, 29u8), (10, 25)]), ("America/New_York", [(3, 8), (11, 1)])] {
        let mut conn = opts.clone().timezone(Some(zone)).connect().await.unwrap();
        conn.execute_raw("DROP TABLE IF EXISTS t; CREATE TABLE t (dt DATETIME, ts TIMESTAMP NULL)").await.unwrap();
        for (month, day) in days {
            for minutes in (0..5 * 60u16).step_by(10) {
                let date = Date::from_calendar_date(2026, Month::try_from(month).unwrap(), day).unwrap();
                let wall = PrimitiveDateTime::new(
                    date,
                    Time::from_hms((minutes / 60) as u8, (minutes % 60) as u8, 0).unwrap(),
                );
                query("INSERT INTO t VALUES (?, ?)").bind(wall).bind(wall).execute(&mut conn).await.unwrap();
            }
        }
        let rows = query("SELECT dt, ts, UNIX_TIMESTAMP(dt) AS dt_epoch, UNIX_TIMESTAMP(ts) AS ts_epoch FROM t")
            .fetch_all(&mut conn)
            .await
            .unwrap();
        assert_eq!(rows.len(), 60);
        for r in &rows {
            let dt: PrimitiveDateTime = r.get("dt");
            assert_eq!(
                r.get::<UtcDateTime, _>("dt").unix_timestamp(),
                r.get::<i64, _>("dt_epoch"),
                "{zone} DATETIME {dt}"
            );
            assert_eq!(
                r.get::<UtcDateTime, _>("ts").unix_timestamp(),
                r.get::<i64, _>("ts_epoch"),
                "{zone} TIMESTAMP from {dt}"
            );
        }
    }
}

#[tokio::test]
#[ignore = "needs a TiDB: run with `make test-live`"]
async fn session_zone_follows_the_server_hooks_and_reloads() {
    require_db!();
    let opts = fresh_db("tzserver").await;
    // `timezone=server`: whatever the server runs in (`SYSTEM` -> @@system_time_zone).
    let mut conn = opts.clone().timezone(None).connect().await.unwrap();
    assert_now_is_correct(&mut conn).await;
    // A raw SET is not reported by TiDB; `reload_time_zone` picks it up.
    conn.execute_raw("SET time_zone = '-07:00'").await.unwrap();
    conn.reload_time_zone().await.unwrap();
    assert_now_is_correct(&mut conn).await;
    // A pool hook that changes the zone is followed.
    let pool = PoolOptions::new()
        .max_connections(1)
        .after_connect(|c| Box::pin(async move { c.execute_raw("SET time_zone = 'Asia/Shanghai'").await.map(drop) }))
        .connect_with(opts)
        .await
        .unwrap();
    let mut c = pool.acquire().await.unwrap();
    assert_now_is_correct(&mut c).await;
    tokio::time::timeout(Duration::from_secs(5), pool.close()).await.unwrap();
}

#[tokio::test]
#[ignore = "needs a TiDB: run with `make test-live`"]
async fn time_zone_session_variable_is_followed() {
    require_db!();
    // `timezone` keeps its UTC default; the session variable, set after it, wins on the server.
    let opts = fresh_db("tzvar").await.session_var("time_zone", "Asia/Tokyo");
    let mut conn = opts.connect().await.unwrap();
    let zone: String = query_scalar("SELECT @@session.time_zone").fetch_one(&mut conn).await.unwrap();
    assert_eq!(zone, "Asia/Tokyo");
    let at = utc(2026, 7, 1, 12, 0);
    let back: UtcDateTime = query_scalar("SELECT CAST(? AS DATETIME(6))").bind(at).fetch_one(&mut conn).await.unwrap();
    assert_eq!(back, at);
    assert_now_is_correct(&mut conn).await;
}
