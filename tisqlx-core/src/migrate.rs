//! Versioned SQL migrations.
//!
//! Migration files live in a directory and are named either
//! `<VERSION>_<DESCRIPTION>.sql` (simple) or
//! `<VERSION>_<DESCRIPTION>.up.sql` / `.down.sql` (reversible). Simple migrations may
//! only come before the first reversible one. Each file is sent as is, as one
//! multi-statement command.
//!
//! TiDB commits DDL implicitly, so a migration cannot be atomic. tisqlx records
//! the migration as *dirty* before running it and marks it successful afterwards;
//! a failure leaves it dirty, and later runs refuse to continue until it is fixed
//! (see [`Migrator::repair`]).

use std::borrow::Cow;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use sha2::{Digest, Sha384};

use crate::connection::{QueryResult, TiConnection};
use crate::error::{BoxDynError, Error};
use crate::pool::Pool;
use crate::query::{Query, query, query_as};
use crate::util::quote_ident;

/// The table recording applied migrations, in the database the connection is on.
pub const TABLE: &str = "_tisqlx_migrations";

#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum MigrateError {
    #[error("while executing migrations: {0}")]
    Execute(Error),

    #[error("while executing migration {0}: {1}")]
    ExecuteMigration(i64, Error),

    #[error("while resolving migrations: {0}")]
    Source(BoxDynError),

    #[error("migration {0} was previously applied but is missing in the resolved migrations")]
    VersionMissing(i64),

    #[error("migration {0} was previously applied but has been modified")]
    VersionMismatch(i64),

    #[error("migration {0} is not present in the migration source")]
    VersionNotPresent(i64),

    #[error("migration {0} is not reversible: it has no .down.sql file")]
    Irreversible(i64),

    #[error("migration {0} has no record in the migrations table")]
    NotApplied(i64),

    #[error("migration {0} is not dirty; refusing to remove the record of an applied migration")]
    NotDirty(i64),

    #[error("migration {0} is older than the latest applied migration {1}")]
    VersionTooOld(i64, i64),

    #[error("migration {0} is partially applied (dirty); fix the database manually, then run `repair`")]
    Dirty(i64),

    #[error("simple migration {0} comes after a reversible one; simple migrations must all be older")]
    SimpleAfterReversible(i64),

    #[error("could not acquire the migration lock within {0:?}")]
    LockTimeout(Duration),

    #[error(
        "migrations can't run inside a transaction (with autocommit off, any statement opens one): \
         they would commit it; commit or roll back first"
    )]
    InTransaction,
}

impl From<Error> for MigrateError {
    fn from(e: Error) -> Self {
        MigrateError::Execute(e)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MigrationType {
    Simple,
    ReversibleUp,
    ReversibleDown,
}

impl MigrationType {
    pub fn is_up(self) -> bool {
        !matches!(self, Self::ReversibleDown)
    }

    pub fn is_reversible(self) -> bool {
        !matches!(self, Self::Simple)
    }

    fn from_filename(name: &str) -> Self {
        if name.ends_with(".up.sql") {
            Self::ReversibleUp
        } else if name.ends_with(".down.sql") {
            Self::ReversibleDown
        } else {
            Self::Simple
        }
    }

    pub fn suffix(self) -> &'static str {
        match self {
            Self::Simple => ".sql",
            Self::ReversibleUp => ".up.sql",
            Self::ReversibleDown => ".down.sql",
        }
    }
}

/// A single migration.
#[derive(Debug, Clone)]
pub struct Migration {
    pub version: i64,
    pub description: Cow<'static, str>,
    pub migration_type: MigrationType,
    pub sql: Cow<'static, str>,
    /// SHA-384 of `sql` with CRLF line endings read as LF, so a checkout on any OS matches.
    pub checksum: Cow<'static, [u8]>,
}

impl Migration {
    pub fn new(
        version: i64,
        description: Cow<'static, str>,
        migration_type: MigrationType,
        sql: Cow<'static, str>,
    ) -> Self {
        let checksum = Cow::Owned(Sha384::digest(sql.replace("\r\n", "\n").as_bytes()).to_vec());
        Self { version, description, migration_type, sql, checksum }
    }

    /// Whether a recorded checksum is this migration's. Versions before 0.3 hashed the file's
    /// bytes as they were, line endings included: such a record matches too.
    pub fn checksum_matches(&self, recorded: &[u8]) -> bool {
        *self.checksum == *recorded || (self.sql.contains('\r') && *Sha384::digest(self.sql.as_bytes()) == *recorded)
    }
}

/// A migration recorded in the database.
#[derive(Debug, Clone)]
pub struct AppliedMigration {
    pub version: i64,
    pub description: String,
    /// `false` while the migration runs, and after it failed (dirty).
    pub success: bool,
    pub checksum: Vec<u8>,
    /// Nanoseconds; -1 while running, or when marked applied by [`Migrator::repair`].
    pub execution_time: i64,
}

/// Read every migration in `dir` with its file path, sorted by version.
pub fn resolve_dir(dir: impl AsRef<Path>) -> Result<Vec<(Migration, PathBuf)>, MigrateError> {
    let dir = dir.as_ref();
    let entries = std::fs::read_dir(dir)
        .map_err(|e| MigrateError::Source(format!("reading migrations directory {}: {e}", dir.display()).into()))?;
    let mut migrations = Vec::new();
    for entry in entries {
        let entry = entry.map_err(|e| MigrateError::Source(e.into()))?;
        let path = entry.path();
        if !path.is_file() {
            continue;
        }
        let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
            return Err(MigrateError::Source(format!("migration file name {path:?} is not UTF-8").into()));
        };
        if !name.ends_with(".sql") {
            continue;
        }
        let (version, rest) = name.split_once('_').ok_or_else(|| {
            MigrateError::Source(format!("migration file {name:?} must be named <VERSION>_<DESCRIPTION>.sql").into())
        })?;
        let version: i64 = version
            .parse()
            .map_err(|_| MigrateError::Source(format!("migration file {name:?} has a non-numeric version").into()))?;
        let migration_type = MigrationType::from_filename(name);
        let description = rest.strip_suffix(migration_type.suffix()).unwrap_or(rest).replace('_', " ");
        let sql = std::fs::read_to_string(&path)
            .map_err(|e| MigrateError::Source(format!("reading {}: {e}", path.display()).into()))?;
        migrations.push((Migration::new(version, description.into(), migration_type, sql.into()), path));
    }
    migrations.sort_by_key(|(m, _)| (m.version, m.migration_type.is_up()));
    // e.g. `0001_a.sql` and `1_b.sql`, or `2_x.sql` and `2_x.up.sql`
    for pair in migrations.windows(2) {
        let (a, b) = (&pair[0].0, &pair[1].0);
        if a.version == b.version && a.migration_type.is_up() == b.migration_type.is_up() {
            return Err(MigrateError::Source(
                format!(
                    "duplicate migration version {}: {} and {}",
                    a.version,
                    pair[0].1.display(),
                    pair[1].1.display()
                )
                .into(),
            ));
        }
    }
    // A `.down.sql` reverts its `.up.sql`: alone, or next to a simple migration, it is a typo
    // or a leftover. Sorted by (version, is_up), each down comes right before its up.
    for (i, (m, path)) in migrations.iter().enumerate() {
        let paired = migrations
            .get(i + 1)
            .is_some_and(|(next, _)| next.version == m.version && next.migration_type == MigrationType::ReversibleUp);
        if m.migration_type == MigrationType::ReversibleDown && !paired {
            return Err(MigrateError::Source(format!("{} has no matching .up.sql migration", path.display()).into()));
        }
    }
    Ok(migrations)
}

/// Applies and reverts migrations.
#[derive(Debug, Clone)]
pub struct Migrator {
    pub migrations: Cow<'static, [Migration]>,
    /// Tolerate applied migrations that are missing locally, and pending ones older than the latest applied.
    pub ignore_missing: bool,
    /// How long to wait for the migration lock (`GET_LOCK`).
    pub lock_timeout: Duration,
}

impl Migrator {
    /// Construct from pre-built migrations (used by the `migrate!` macro).
    pub const fn from_static(migrations: &'static [Migration]) -> Self {
        Self { migrations: Cow::Borrowed(migrations), ignore_missing: false, lock_timeout: Duration::from_secs(600) }
    }

    /// Load migrations from a directory at runtime.
    pub fn new(dir: impl AsRef<Path>) -> Result<Self, MigrateError> {
        let migrations = resolve_dir(dir)?.into_iter().map(|(m, _)| m).collect::<Vec<_>>();
        Ok(Self { migrations: Cow::Owned(migrations), ..Self::from_static(&[]) })
    }

    /// The local up (or simple) migration with this version.
    pub fn find_up(&self, version: i64) -> Option<&Migration> {
        self.migrations.iter().find(|m| m.version == version && m.migration_type.is_up())
    }

    /// Simple migrations are allowed only before the first reversible one.
    fn check_mix(&self) -> Result<(), MigrateError> {
        let Some(first) = self.migrations.iter().find(|m| m.migration_type.is_reversible()) else {
            return Ok(());
        };
        match self.migrations.iter().find(|m| !m.migration_type.is_reversible() && m.version > first.version) {
            Some(simple) => Err(MigrateError::SimpleAfterReversible(simple.version)),
            None => Ok(()),
        }
    }

    /// Check the recorded migrations against the local ones: none dirty, none
    /// modified, none missing (unless `ignore_missing`).
    pub fn validate(&self, applied: &[AppliedMigration]) -> Result<(), MigrateError> {
        if let Some(dirty) = applied.iter().find(|m| !m.success) {
            return Err(MigrateError::Dirty(dirty.version));
        }
        for a in applied {
            match self.find_up(a.version) {
                Some(m) if !m.checksum_matches(&a.checksum) => return Err(MigrateError::VersionMismatch(a.version)),
                Some(_) => {}
                None if self.ignore_missing => {}
                None => return Err(MigrateError::VersionMissing(a.version)),
            }
        }
        Ok(())
    }

    /// The migrations [`run_to`](Self::run_to) would apply, in order.
    pub fn pending(&self, applied: &[AppliedMigration], target: Option<i64>) -> Result<Vec<&Migration>, MigrateError> {
        self.check_mix()?;
        self.validate(applied)?;
        let latest = applied.iter().map(|a| a.version).max();
        let mut pending = Vec::new();
        for m in self.migrations.iter().filter(|m| m.migration_type.is_up()) {
            if applied.iter().any(|a| a.version == m.version) {
                continue;
            }
            if target.is_some_and(|t| m.version > t) {
                break;
            }
            if let Some(latest) = latest.filter(|&l| m.version < l)
                && !self.ignore_missing
            {
                return Err(MigrateError::VersionTooOld(m.version, latest));
            }
            pending.push(m);
        }
        Ok(pending)
    }

    /// The down migrations [`undo`](Self::undo) would run, newest first: every
    /// applied migration newer than `target`, or only the latest one if `None`.
    pub fn to_revert(
        &self,
        applied: &[AppliedMigration],
        target: Option<i64>,
    ) -> Result<Vec<&Migration>, MigrateError> {
        self.check_mix()?;
        self.validate(applied)?;
        let mut versions: Vec<i64> = applied.iter().map(|a| a.version).collect();
        versions.sort_unstable_by(|a, b| b.cmp(a));
        let versions = match target {
            Some(t) => versions.into_iter().filter(|&v| v > t).collect(),
            None => versions.into_iter().take(1).collect::<Vec<_>>(),
        };
        versions
            .into_iter()
            .map(|v| {
                self.migrations
                    .iter()
                    .find(|m| m.version == v && m.migration_type == MigrationType::ReversibleDown)
                    .ok_or(if self.find_up(v).is_some() {
                        MigrateError::Irreversible(v)
                    } else {
                        MigrateError::VersionNotPresent(v)
                    })
            })
            .collect()
    }

    /// Apply every pending migration using a connection from `pool`.
    pub async fn run(&self, pool: &Pool) -> Result<(), MigrateError> {
        let mut conn = pool.acquire().await?;
        self.run_on(&mut conn).await
    }

    /// Apply every pending migration on `conn`.
    pub async fn run_on(&self, conn: &mut TiConnection) -> Result<(), MigrateError> {
        self.with_lock(conn, |this, conn, db| Box::pin(this.run_locked(conn, db, None))).await
    }

    /// Apply pending migrations up to and including `target` version.
    pub async fn run_to(&self, conn: &mut TiConnection, target: i64) -> Result<(), MigrateError> {
        self.with_lock(conn, move |this, conn, db| Box::pin(this.run_locked(conn, db, Some(target)))).await
    }

    /// Revert applied reversible migrations newer than `target` (or only the latest one if `None`).
    pub async fn undo(&self, conn: &mut TiConnection, target: Option<i64>) -> Result<(), MigrateError> {
        self.with_lock(conn, move |this, conn, db| Box::pin(this.undo_locked(conn, db, target))).await
    }

    /// Clear the dirty flag of `version` after fixing the database by hand,
    /// marking it applied (`applied = true`, also accepting a modified file) or
    /// removing its record (`false`, only for a dirty migration).
    pub async fn repair(&self, conn: &mut TiConnection, version: i64, applied: bool) -> Result<(), MigrateError> {
        // Under the lock: a migration that is still running also looks dirty.
        self.with_lock(conn, move |this, conn, db| Box::pin(this.repair_locked(conn, db, version, applied))).await
    }

    async fn repair_locked(
        &self,
        conn: &mut TiConnection,
        db: String,
        version: i64,
        applied: bool,
    ) -> Result<(), MigrateError> {
        let table = Self::qualified_table(&db);
        if !applied && self.applied(conn).await?.iter().any(|a| a.version == version && a.success) {
            return Err(MigrateError::NotDirty(version));
        }
        let done = if applied {
            let m = self.find_up(version).ok_or(MigrateError::VersionNotPresent(version))?;
            let update = query(format!("UPDATE {table} SET success = TRUE, checksum = ? WHERE version = ?"));
            record(conn, update.bind(&*m.checksum).bind(version)).await
        } else {
            record(conn, query(format!("DELETE FROM {table} WHERE version = ?")).bind(version)).await
        };
        match done {
            Ok(r) if r.rows_affected > 0 => Ok(()),
            // A missing table (1146) means nothing was ever applied.
            Ok(_) => Err(MigrateError::NotApplied(version)),
            Err(Error::Database(e)) if e.code == 1146 => Err(MigrateError::NotApplied(version)),
            Err(e) => Err(e.into()),
        }
    }

    /// Migrations recorded in the database, oldest first (empty if the table does not exist).
    pub async fn applied(&self, conn: &mut TiConnection) -> Result<Vec<AppliedMigration>, MigrateError> {
        type Record = (i64, String, bool, Vec<u8>, i64);
        let rows: Result<Vec<Record>, Error> = query_as(format!(
            "SELECT version, description, success, checksum, execution_time FROM {TABLE} ORDER BY version"
        ))
        .fetch_all(&mut *conn)
        .await;
        let rows = match rows {
            Err(Error::Database(e)) if e.code == 1146 => Vec::new(),
            other => other?,
        };
        Ok(rows
            .into_iter()
            .map(|(version, description, success, checksum, execution_time)| AppliedMigration {
                version,
                description,
                success,
                checksum,
                execution_time,
            })
            .collect())
    }

    /// Run `f` holding the migration lock. `f` gets the current database, quoted.
    async fn with_lock<'a, F>(&'a self, conn: &'a mut TiConnection, f: F) -> Result<(), MigrateError>
    where
        F: for<'c> FnOnce(
            &'c Self,
            &'c mut TiConnection,
            String,
        ) -> futures_core::future::BoxFuture<'c, Result<(), MigrateError>>,
    {
        self.check_mix()?;
        // The migrations table's `CREATE TABLE`, the migrations' DDL and the bookkeeping's
        // `COMMIT` would commit the caller's open transaction, and its later rollback do nothing.
        // With autocommit off, any statement opens one: the caller commits or rolls back first.
        if conn.in_any_transaction() {
            return Err(MigrateError::InTransaction);
        }
        let db: Option<String> = crate::query::query_scalar("SELECT DATABASE()").fetch_one(&mut *conn).await?;
        let db = db.ok_or_else(|| {
            MigrateError::Execute(Error::config("no database selected: put the database name in the URL"))
        })?;
        // A previous run on this connection may have been cancelled while holding the lock.
        conn.release_user_locks().await?;
        let lock_name = Self::lock_name(&db);
        // Set before GET_LOCK: if this future is dropped from here on, a pooled
        // connection releases the lock when it is returned (`reset_session`).
        conn.user_locks = true;
        let got: Option<i64> = crate::query::query_scalar("SELECT GET_LOCK(?, ?)")
            .bind(&lock_name)
            .bind(lock_timeout_secs(self.lock_timeout))
            .fetch_one(&mut *conn)
            .await?;
        if got != Some(1) {
            conn.user_locks = false;
            return Err(MigrateError::LockTimeout(self.lock_timeout));
        }
        let result = f(self, &mut *conn, quote_ident(&db)).await;
        let released = query("SELECT RELEASE_LOCK(?)").bind(&lock_name).execute(&mut *conn).await;
        if released.is_ok() {
            conn.user_locks = false;
        }
        result?;
        released?;
        Ok(())
    }

    /// `GET_LOCK` names are limited to 64 characters.
    fn lock_name(db: &str) -> String {
        let hash = crate::util::hex(&Sha384::digest(format!("{db}.{TABLE}").as_bytes())[..16]);
        format!("tisqlx_migrate_{hash}")
    }

    async fn ensure_table(&self, conn: &mut TiConnection) -> Result<(), MigrateError> {
        conn.execute_raw(&format!(
            "CREATE TABLE IF NOT EXISTS {TABLE} (
                version BIGINT PRIMARY KEY,
                description TEXT NOT NULL,
                installed_on TIMESTAMP NOT NULL DEFAULT CURRENT_TIMESTAMP,
                success BOOLEAN NOT NULL,
                checksum VARBINARY(64) NOT NULL,
                execution_time BIGINT NOT NULL
            )"
        ))
        .await?;
        Ok(())
    }

    /// The migrations table qualified with `db`, so that migration SQL running
    /// `USE other` cannot redirect the bookkeeping.
    fn qualified_table(db: &str) -> String {
        format!("{db}.{TABLE}")
    }

    /// Run the SQL of `m`, then undo what it may have done to the session.
    async fn execute(&self, conn: &mut TiConnection, db: &str, m: &Migration) -> Result<(), MigrateError> {
        let ran = conn.execute_raw(&m.sql).await;
        // After a `USE other`, later migrations and the caller still expect the original database.
        let restored = conn.execute_raw(&format!("USE {db}")).await;
        // The bookkeeping that follows (now, or a later `repair` on this connection) would join
        // an open transaction and commit it: roll it back, leaving the migration dirty.
        let left_open = conn.in_transaction();
        let rolled_back = if left_open { conn.execute_raw("ROLLBACK").await.map(drop) } else { Ok(()) };
        ran.map_err(|e| MigrateError::ExecuteMigration(m.version, e))?;
        restored?;
        rolled_back?;
        if left_open {
            return Err(MigrateError::ExecuteMigration(
                m.version,
                Error::config("the migration left a transaction open (missing COMMIT); it was rolled back"),
            ));
        }
        Ok(())
    }

    async fn run_locked(&self, conn: &mut TiConnection, db: String, target: Option<i64>) -> Result<(), MigrateError> {
        let table = Self::qualified_table(&db);
        self.ensure_table(conn).await?;
        let applied = self.applied(conn).await?;
        for m in self.pending(&applied, target)? {
            log::info!("applying migration {} {}", m.version, m.description);
            let insert = query(format!(
                "INSERT INTO {table} (version, description, success, checksum, execution_time) VALUES (?, ?, FALSE, ?, -1)"
            ));
            record(conn, insert.bind(m.version).bind(&*m.description).bind(&*m.checksum)).await?;
            let start = Instant::now();
            self.execute(conn, &db, m).await?;
            let elapsed = start.elapsed().as_nanos() as i64;
            let update = query(format!("UPDATE {table} SET success = TRUE, execution_time = ? WHERE version = ?"));
            let done = record(conn, update.bind(elapsed).bind(m.version)).await?;
            if done.rows_affected == 0 {
                // The record was removed while the migration ran.
                return Err(MigrateError::NotApplied(m.version));
            }
        }
        Ok(())
    }

    async fn undo_locked(&self, conn: &mut TiConnection, db: String, target: Option<i64>) -> Result<(), MigrateError> {
        let table = Self::qualified_table(&db);
        let applied = self.applied(conn).await?;
        for down in self.to_revert(&applied, target)? {
            let version = down.version;
            log::info!("reverting migration {version} {}", down.description);
            record(conn, query(format!("UPDATE {table} SET success = FALSE WHERE version = ?")).bind(version)).await?;
            self.execute(conn, &db, down).await?;
            record(conn, query(format!("DELETE FROM {table} WHERE version = ?")).bind(version)).await?;
        }
        Ok(())
    }
}

/// Write to the migrations table, and commit. With `autocommit` off (in the session, or
/// turned off by a migration) the write would wait in a transaction that nothing commits.
async fn record(conn: &mut TiConnection, write: Query<'_>) -> Result<QueryResult, Error> {
    let done = write.execute(&mut *conn).await?;
    if conn.in_transaction() {
        conn.execute_raw("COMMIT").await?;
    }
    Ok(done)
}

/// `GET_LOCK` takes whole seconds: round up, so a sub-second timeout still waits.
fn lock_timeout_secs(d: Duration) -> i64 {
    d.as_secs_f64().ceil() as i64
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lock_timeout_rounds_up() {
        assert_eq!(lock_timeout_secs(Duration::from_millis(1)), 1);
        assert_eq!(lock_timeout_secs(Duration::from_secs(2)), 2);
        assert_eq!(lock_timeout_secs(Duration::from_millis(2500)), 3);
    }

    fn m(version: i64, ty: MigrationType, sql: &'static str) -> Migration {
        Migration::new(version, Cow::Borrowed("m"), ty, Cow::Borrowed(sql))
    }

    fn simple(versions: &[i64]) -> Migrator {
        let ms = versions.iter().map(|&v| m(v, MigrationType::Simple, "SELECT 1")).collect::<Vec<_>>();
        Migrator { migrations: Cow::Owned(ms), ..Migrator::from_static(&[]) }
    }

    fn reversible(versions: &[i64]) -> Migrator {
        let ms = versions
            .iter()
            .flat_map(|&v| [m(v, MigrationType::ReversibleDown, "DOWN"), m(v, MigrationType::ReversibleUp, "UP")])
            .collect::<Vec<_>>();
        Migrator { migrations: Cow::Owned(ms), ..Migrator::from_static(&[]) }
    }

    fn applied(m: &Migrator, versions: &[i64]) -> Vec<AppliedMigration> {
        versions
            .iter()
            .map(|&v| AppliedMigration {
                version: v,
                description: "m".into(),
                success: true,
                checksum: m.find_up(v).map_or_else(Vec::new, |m| m.checksum.to_vec()),
                execution_time: 1,
            })
            .collect()
    }

    fn versions(ms: Vec<&Migration>) -> Vec<i64> {
        ms.into_iter().map(|m| m.version).collect()
    }

    #[test]
    fn pending_in_order_up_to_target() {
        let mig = simple(&[1, 2, 3]);
        assert_eq!(versions(mig.pending(&[], None).unwrap()), [1, 2, 3]);
        assert_eq!(versions(mig.pending(&applied(&mig, &[1]), None).unwrap()), [2, 3]);
        assert_eq!(versions(mig.pending(&applied(&mig, &[1]), Some(2)).unwrap()), [2]);
        assert!(mig.pending(&applied(&mig, &[1, 2, 3]), None).unwrap().is_empty());
        // reversible pairs yield only the up half
        let rev = reversible(&[1, 2]);
        let pending = rev.pending(&[], None).unwrap();
        assert!(pending.iter().all(|m| m.migration_type == MigrationType::ReversibleUp));
        assert_eq!(versions(pending), [1, 2]);
    }

    #[test]
    fn validation_errors() {
        let mig = simple(&[1, 2, 3]);
        let mut a = applied(&mig, &[1, 2]);
        a[1].success = false;
        assert!(matches!(mig.pending(&a, None), Err(MigrateError::Dirty(2))));

        let mut a = applied(&mig, &[1]);
        a[0].checksum = vec![0];
        assert!(matches!(mig.pending(&a, None), Err(MigrateError::VersionMismatch(1))));

        // applied 9 is unknown locally
        let mut a = applied(&mig, &[1]);
        a.push(AppliedMigration { version: 9, ..a[0].clone() });
        assert!(matches!(mig.pending(&a, None), Err(MigrateError::VersionMissing(9))));
        let lenient = Migrator { ignore_missing: true, ..mig.clone() };
        assert_eq!(versions(lenient.pending(&a, None).unwrap()), [2, 3]);

        // 2 was added after 3 was applied
        let a = applied(&mig, &[1, 3]);
        assert!(matches!(mig.pending(&a, None), Err(MigrateError::VersionTooOld(2, 3))));
        assert_eq!(versions(lenient.pending(&a, None).unwrap()), [2]);
    }

    #[test]
    fn line_endings_do_not_change_the_checksum() {
        let (lf, crlf) = (
            m(1, MigrationType::Simple, "CREATE TABLE t (id INT);\nSELECT 1;\n"),
            m(1, MigrationType::Simple, "CREATE TABLE t (id INT);\r\nSELECT 1;\r\n"),
        );
        assert_eq!(lf.checksum, crlf.checksum, "a checkout on any OS records the same checksum");
        // Records written before, from the file's bytes as they were, still match.
        let legacy = Sha384::digest(crlf.sql.as_bytes()).to_vec();
        assert!(crlf.checksum_matches(&legacy));
        assert!(crlf.checksum_matches(&lf.checksum) && lf.checksum_matches(&crlf.checksum));
        // An LF file's checksum is unchanged.
        assert_eq!(*lf.checksum, *Sha384::digest(lf.sql.as_bytes()));
        // A real change still mismatches.
        let edited = m(1, MigrationType::Simple, "CREATE TABLE t (id BIGINT);\r\nSELECT 1;\r\n");
        assert!(!edited.checksum_matches(&legacy) && !edited.checksum_matches(&lf.checksum));
        let mig = Migrator { migrations: Cow::Owned(vec![crlf]), ..Migrator::from_static(&[]) };
        let mut a = applied(&mig, &[1]);
        a[0].checksum = legacy;
        assert!(mig.validate(&a).is_ok());
    }

    #[test]
    fn revert_plan() {
        let rev = reversible(&[1, 2, 3]);
        let a = applied(&rev, &[1, 2, 3]);
        assert_eq!(versions(rev.to_revert(&a, None).unwrap()), [3]);
        assert_eq!(versions(rev.to_revert(&a, Some(1)).unwrap()), [3, 2]);
        assert_eq!(versions(rev.to_revert(&a, Some(0)).unwrap()), [3, 2, 1]);
        assert!(rev.to_revert(&[], None).unwrap().is_empty());
        assert!(rev.to_revert(&a, None).unwrap().iter().all(|m| m.migration_type == MigrationType::ReversibleDown));

        let mig = simple(&[1, 2]);
        assert!(matches!(mig.to_revert(&applied(&mig, &[1, 2]), None), Err(MigrateError::Irreversible(2))));
        let lenient = Migrator { ignore_missing: true, ..rev.clone() };
        let mut a = applied(&rev, &[1]);
        a.push(AppliedMigration { version: 7, ..a[0].clone() });
        assert!(matches!(lenient.to_revert(&a, None), Err(MigrateError::VersionNotPresent(7))));
    }

    #[test]
    fn simple_after_reversible_is_rejected() {
        let mut ms = reversible(&[1]).migrations.into_owned();
        ms.push(m(2, MigrationType::Simple, "S"));
        let mig = Migrator { migrations: Cow::Owned(ms), ..Migrator::from_static(&[]) };
        assert!(matches!(mig.pending(&[], None), Err(MigrateError::SimpleAfterReversible(2))));
        // simple before the first reversible one is fine
        let mut ms = simple(&[1]).migrations.into_owned();
        ms.extend(reversible(&[2]).migrations.iter().cloned());
        let mig = Migrator { migrations: Cow::Owned(ms), ..Migrator::from_static(&[]) };
        assert_eq!(versions(mig.pending(&[], None).unwrap()), [1, 2]);
    }

    #[test]
    fn resolve_dir_names_and_duplicates() {
        let dir = std::env::temp_dir().join(format!("tisqlx_resolve_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let write = |name: &str| std::fs::write(dir.join(name), "SELECT 1").unwrap();
        write("0001_create_users.up.sql");
        write("0001_create_users.down.sql");
        write("2_add_index.up.sql");
        write("2_add_index.down.sql");
        write("README.md");
        let ms = resolve_dir(&dir).unwrap();
        let got: Vec<_> = ms.iter().map(|(m, _)| (m.version, &*m.description, m.migration_type)).collect();
        assert_eq!(
            got,
            [
                (1, "create users", MigrationType::ReversibleDown),
                (1, "create users", MigrationType::ReversibleUp),
                (2, "add index", MigrationType::ReversibleDown),
                (2, "add index", MigrationType::ReversibleUp),
            ]
        );
        write("1_other.up.sql"); // same version as 0001
        let err = resolve_dir(&dir).unwrap_err();
        assert!(err.to_string().contains("duplicate migration version 1"), "{err}");
        std::fs::remove_file(dir.join("1_other.up.sql")).unwrap();
        // A down migration needs its up migration, not a simple one or nothing.
        write("3_orphan.down.sql");
        assert!(resolve_dir(&dir).unwrap_err().to_string().contains("3_orphan.down.sql has no matching"));
        write("3_orphan.sql");
        assert!(resolve_dir(&dir).unwrap_err().to_string().contains("3_orphan.down.sql has no matching"));
        std::fs::remove_file(dir.join("3_orphan.sql")).unwrap();
        std::fs::remove_file(dir.join("3_orphan.down.sql")).unwrap();
        write("x_bad.sql");
        assert!(resolve_dir(&dir).unwrap_err().to_string().contains("non-numeric"));
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
