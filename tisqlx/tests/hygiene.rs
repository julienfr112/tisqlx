//! The macros' expansions must not depend on the caller's scope: every prelude name is
//! shadowed here, so an expansion that writes `Ok(..)` instead of `::core::result::Result::Ok(..)`
//! fails to compile. Only compiling matters; the queries come from the offline data.

#![allow(dead_code, non_camel_case_types)]

struct Ok;
struct Err;
struct Some;
struct None;
struct Option;
struct Result;
struct Vec;
struct String;
struct Box;
struct ToString;
struct Into;
struct From;
struct Default;
struct Iterator;
struct IntoIterator;
struct Send;
struct Sync;
struct Clone;
fn drop() {}

#[derive(tisqlx::FromRow)]
#[tisqlx(rename_all = "snake_case")]
struct Row {
    id: i64,
    #[tisqlx(rename = "name")]
    label: ::std::string::String,
    #[tisqlx(default)]
    missing: ::core::option::Option<i64>,
    #[tisqlx(skip)]
    skipped: i64,
    #[tisqlx(try_from = "i64")]
    small: i32,
}

#[derive(tisqlx::FromRow)]
struct Tuple(i64, #[tisqlx(skip)] i64);

#[derive(tisqlx::Type)]
#[tisqlx(rename_all = "lowercase")]
enum Status {
    Active,
    #[tisqlx(rename = "gone")]
    Deleted,
}

#[derive(tisqlx::Type)]
struct UserId(i64);

static MIGRATOR: tisqlx::migrate::Migrator = tisqlx::migrate!("tests/migrations");

async fn queries(pool: &tisqlx::Pool) -> tisqlx::Result<()> {
    let rows = tisqlx::query!("SELECT id FROM users WHERE id >= ?", 0i64).fetch_all(pool).await?;
    for row in rows {
        let _: i64 = row.id;
    }
    let _: i64 =
        tisqlx::query_scalar!("SELECT COUNT(*) FROM users WHERE id >= ? AND ? = 0", 0i64, 0i64).fetch_one(pool).await?;
    ok(())
}

/// `Ok` is shadowed in this file.
fn ok(v: ()) -> tisqlx::Result<()> {
    ::core::result::Result::Ok(v)
}

#[tisqlx::test(migrations = "tests/migrations")]
#[ignore = "needs DATABASE_URL (make test-live)"]
async fn expands_in_a_hostile_scope(pool: tisqlx::Pool) {
    queries(&pool).await.unwrap();
}

#[tisqlx::test]
#[ignore = "needs DATABASE_URL (make test-live)"]
async fn expands_without_a_pool_too() {}
