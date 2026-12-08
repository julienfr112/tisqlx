# TODO

Known open items. Priority: **P1** is a real bug or a hole in a guarantee, **P2** is worth
doing soon, **P3** is nice to have. The [Done](#done) section lists what was completed and where
it is tested.

## Correctness

- [ ] **P3: A cancelled run on a borrowed connection keeps the migration lock until reused.**
  Pooled connections release it on return. A `&mut TiConnection` releases it at the next
  migrator call on that connection, or when the connection closes.
- [ ] **P3: Session variables set by a migration stay on the connection.** After each
  migration the migrator goes back to the original database, but a `SET sql_mode = …` (or any
  other session variable) reaches the next migrations, and the caller or the pool afterwards.
- [ ] **P3: A top-level `commit()` succeeds after the server ended the transaction.** After an
  implicit commit (DDL) or a raw `ROLLBACK`, only nested levels report it. The top-level
  `COMMIT` has nothing left to commit, and returns `Ok`.
- [ ] **P3: A database change the driver can't see leaves cached statements on the old
  database.** Only a statement that starts with `USE` (after any comments) empties the statement cache.
  A `USE` run by a stored procedure or an executable comment, for example, is not seen.
  *Workaround:* `TiConnection::clear_cached_statements()`.

## Macros and offline data

- [ ] **P3: Check more bind positions.** Arguments are checked where the analyzer
  (`tisqlx-macros/src/params.rs`) finds the column next to a `?`.
  - Still unchecked: function arguments, subqueries, the select list, HAVING, UNION and CTEs,
    `INSERT` without a column list, and `INSERT … SELECT`.
  - A SQL parser (e.g. `sqlparser`) could cover more, at the cost of a large compile-time
    dependency and TiDB syntax it may not know.
- [ ] **P3: A renamed dependency breaks the generated code.** Expansions hard-code `::tisqlx::…`.
  *Fix:* support `#[tisqlx(crate = "...")]` or use `proc-macro-crate`.
- [ ] **P3: Indirect macro users go undetected by `tisqlx prepare`.** Workspace members that use
  the macros only through a crate that re-exports them are not detected or cleaned.
- [ ] **P3: The CLI and the macros look up `.env` differently.** Both read the nearest `.env`
  file, but the CLI starts from the current directory and the macros from the crate's
  manifest directory. On a malformed line the CLI warns and ignores the rest of the file; the
  macros skip the line. `#[tisqlx::test]` reads no `.env` at run time.

## Test infrastructure

- [ ] **P3: Coverage gaps.** `prepare.rs` runs as a subprocess and the macros at compile time,
  so `make coverage` does not see them (88% of lines otherwise). `log::debug!` lines count as
  unrun while logging is off.
- [ ] **P3: RawKV `ttl` live test failed once** on a just-started RawKV cluster: the 1 s TTL
  read back as neither 1 nor 0 (`tests/live.rs:162`). It passed on reruns and the TTL code is
  unchanged; print the value and check TiKV's TTL rounding right after startup.
- [ ] **P3: No test for the race between `Pool::close` and a connection being returned.** The
  fix (checking under the idle lock) isn't covered, because the interleaving is hard to force.

## Performance

- [ ] **P3: Allocations on every packet.** `recv_packet` allocates and zero-fills a fresh `Vec`
  per packet.
  *Fix:* reuse a buffer for control packets.
- [ ] **P3:** each row allocates a second `Vec` of value ranges; use compact offsets.
- [ ] **P3:** `send_execute` copies the bind payload once more. This only matters for large binds.
- [ ] **P3:** statement-cache eviction is O(capacity). Use an LRU list.

## Missing features

- [ ] **P3: Remaining types.**
  - Network address types for `INET6_ATON` values.
  - The macros can't infer `types::Vector`, because TiDB sends VECTOR columns as text; it needs
    an override.
- [ ] **P3: Protocol features.** Compression, `LOAD DATA LOCAL INFILE`,
  `COM_STMT_SEND_LONG_DATA` and cursor fetch are not supported.
- [ ] **P2: RawKV over TLS.** `tisqlx-rawkv` refuses `https://` PD URLs, and connects to TiKV
  in plain text. It needs a rustls connector (ring, like `tisqlx-core`) with a CA and an
  optional client certificate, plus a TLS playground to test against.
- [ ] **P2: RawKV recovery from a TiKV crash can outlast the default deadline.** A new leader
  is elected after TiKV's randomized election timeout (10–20 s by default); the live test saw
  10–18 s, against `Config::retry_deadline`'s 20 s default. Raise the default (30 s), or try
  the region's other peers when the leader's store is unreachable.
- [ ] **P3: RawKV gaps.** API V2 (keyspace-prefixed keys), reverse scans (they need the region
  *before* a key from PD), `RawBatchScan`, `RawChecksum`.
  Splitting a batch TiKV refuses as too large is tested against a fake TiKV only: the default
  playground accepts 12 MiB answers, so a live test needs a TiKV config with smaller limits
  (`raft-entry-max-size`, `server.max-grpc-send-msg-len`).

## Ideas (TiDB-specific)

- Large-table scans in primary-key or `_tidb_rowid` ranges, and wrappers for `BATCH ON … LIMIT`.
- Query tagging (`tidb_session_alias` or comments) for TiDB Dashboard and statement summaries.
- A replica-read pool (`tidb_replica_read`) for stale and read-only traffic.
- Migration DDL progress from `ADMIN SHOW DDL JOBS`, and warnings for DDL that is slow on TiDB.

## Done

Completed work that isn't obvious from the docs, and the test that covers it. "mock" is
`tisqlx-core/tests/mock/`, "live" is `tisqlx-core/tests/live/`. Items marked **(no test)**
were fixed by inspection only.

**Correctness**
- **Migration lock released after a cancelled run.** A run can only be cancelled mid-command;
  the connection is then discarded and the server frees the lock with the session (live
  `cancelled_run_releases_the_migration_lock`). When `RELEASE_LOCK` itself fails, the
  connection is reset with `RELEASE_ALL_LOCKS()` (mock
  `migration_lock_is_released_when_release_lock_fails`).
- **Unknown column types read as strings** instead of breaking prepared queries: mock
  `unknown_column_type_is_read_as_a_string`.
- **Cached statements follow the current database.** TiDB binds a prepared statement to the
  database current when it was prepared, so a statement starting with `USE` empties the cache:
  live `cached_statement_follows_the_current_database`. An index hint (`USE INDEX`) doesn't:
  unit `use_statements_are_spotted`.
- **A database name with a backtick connects.** TiDB builds its own `USE` from the handshake
  without escaping, so the driver selects such a database itself: live
  `database_name_with_a_backtick`.
- **An implicit commit (DDL) is reported at nested levels** instead of error 1305: live
  `ddl_inside_a_nested_transaction`.
- **`rows_affected()` counts matched rows** (`CLIENT_FOUND_ROWS`): live
  `rows_affected_counts_matched_rows`.
- **`clear_cached_statements` closes the statements at once:** mock
  `clearing_the_statement_cache_closes_the_statements_at_once`.
- **A failed `ROLLBACK TO SAVEPOINT` rolls back the whole transaction,** and the outer
  `commit()` then fails: mock `failed_savepoint_rollback_aborts_the_whole_transaction`.
- **A retried transaction rolls back before the next attempt:** mock
  `retried_transaction_rolls_back_before_the_next_attempt`.
- **Pool background work is bounded** by the connect timeout (reset on drop, ping on acquire,
  close): mock `hung_reset_is_abandoned_and_frees_its_slot` covers the reset; the ping and
  the close have **(no test)**.
- **`idle_timeout` and `min_connections` are enforced,** and idle connections are reused most
  recent first: live `maintenance_reaps_idle_connections_and_keeps_the_minimum`,
  `idle_connections_are_reused_most_recent_first`. `idle_timeout` only retires connections
  above `min_connections` (it used to close and reopen them every period): live
  `idle_timeout_keeps_the_minimum_connections_open`.
- **The balancer forgets servers that left the host list** (DNS) once they have no connection:
  unit `servers_no_longer_listed_are_forgotten_once_empty`.
- **A bulk insert whose batch was cancelled mid-send fails** instead of reporting success, and
  `on_duplicate_key_update(&[])` is a configuration error: live
  `a_cancelled_batch_fails_the_writer`, `configuration_errors`.
- **Migration bookkeeping is committed when autocommit is off:** live
  `bookkeeping_is_committed_when_autocommit_is_off`.
- **A failed migration's open transaction is rolled back,** so a later `repair` can't commit
  the half-done migration: live `failed_migration_does_not_leave_its_transaction_open`.
- **`fetch_one` and `fetch_optional` read the whole response,** so the connection goes straight
  back to the pool instead of through a background reset: live
  `sequential_fetch_one_keeps_using_one_connection`.
- **A huge `connect_timeout` means no timeout** instead of a panic: mock
  `huge_connect_timeout_means_no_timeout`.
- **`min_connections` is capped at `max_connections`.** The maintenance task used to open
  connections above the maximum: live `maintenance_never_opens_more_than_max_connections`.
- **Nested transactions inside a stale read are no-ops.** TiDB accepts `SAVEPOINT` there but
  creates nothing, so the nested commit or rollback failed with 1305 and rolled the stale read
  back: live `nesting_inside_a_stale_read`.
- **Inexact decodes are errors.** A DECIMAL too wide for `Decimal` and a DOUBLE out of `f32`
  range used to round or become infinity: live
  `inexact_conversions_are_errors_in_both_protocols`. A date type no longer drops a
  DATETIME's time of day, and the zero date is an error, not `None`: live
  `dates_from_datetimes_and_zero_dates_in_both_protocols`.
- **Configuration mistakes are configuration errors:** mock
  `zero_connect_timeout_is_a_configuration_error`, `no_hosts_is_a_configuration_error`,
  `empty_session_variable_name_is_a_configuration_error`.
- **Pool pings only after `ping_after_idle`:** mock `recently_returned_connection_is_not_pinged`,
  live `recently_used_connection_killed_by_the_server_fails_once`.
- **Migration bookkeeping holds up against the migration's own SQL.** The migrations table is
  qualified with its database, the connection goes back to its original database after every
  migration (so a `USE` reaches neither the next migration nor the caller), and a migration
  that leaves a transaction open fails and stays dirty (live
  `migration_sql_cannot_break_the_bookkeeping`). One that deletes its own record
  fails with `NotApplied` (live `record_deleted_by_the_migration_fails_the_run`).
- **The migration lock timeout is rounded up to whole seconds:** unit test in `migrate.rs`.
- **TiDB older than 8.5 is refused:** mock `tidb_older_than_the_minimum_is_rejected`.
- **A NULL parameter of every Rust type works in every column kind,** in writes and in
  comparisons: live `null_of_every_type_into_every_column`.
- **Hostile input** (`tisqlx-core/src/robustness.rs`): every packet, row and value decoder gets
  random bytes and corrupted valid packets, and must return an error, never panic. It is a
  deterministic stand-in for `cargo fuzz`, which needs nightly; `TISQLX_FUZZ_ITERS` runs it
  longer. It found two overflows, in TIME hours and in binary DATETIME microseconds.
- **(no test)** A failed `BEGIN` with an isolation level marks the connection broken, so the
  one-shot level cannot leak to the next transaction.
- **(no test)** Session variables are quoted unless they are plain decimal literals
  (`inf`/`NaN` are quoted).
- **(no reliable test)** An expired connection's pool slot is no longer over-counted. The live
  pool tests check `size()` after a `max_lifetime` replacement, but the old transient
  over-count would not reliably fail them.
- **A `time_zone` session variable is followed.** `session_var("time_zone", …)` (or
  `?time_zone=` in the URL) is set after `timezone`, so the client now re-reads the zone instead
  of assuming UTC and shifting every instant: live `time_zone_session_variable_is_followed`.
- **An integer text too wide for `Decimal` is an error, not a panic,** and the hostile-input
  test also feeds number- and date-shaped values (long digit strings): unit
  `robustness::structured_values_never_panic`.
- **(no test)** Pool maintenance bounds each new connection by `acquire_timeout`: a hung
  `after_connect` hook or time-zone reload used to hold a permit and stop maintenance for good.
- **RawKV:** a region whose store PD no longer knows is dropped from the cache and routed
  again, and a `ServerIsBusy` without a hint backs off instead of retrying at once **(no test)**.
- **The clear-text password plugin needs a safe channel.** `mysql_clear_password` is answered
  over a Unix socket or verified TLS, over unverified TLS only with `enable-cleartext-plugin`,
  and never over plain TCP: unit `cleartext_needs_a_socket_verified_tls_or_an_opt_in`.
- **Migration checksums ignore line endings,** and checksums recorded before (from the raw
  bytes) still match: unit `line_endings_do_not_change_the_checksum`.
- **`time` replaces `chrono`** (unmaintained, RUSTSEC-2026-0543): `Date`, `PrimitiveDateTime`,
  `UtcDateTime` (inferred for `TIMESTAMP`), `OffsetDateTime` (at the session offset), `Time`
  and `Duration`. `DateTime<Local>` has no sound equivalent in `time` and is gone. Covered by
  the live `types::*`, `timezone::*` and `bulk::*` tests, the cluster stale-read test, and unit
  `stale_read_at_is_a_quoted_wall_time`.
- **Server packets are limited to 1 GiB** (TiDB's largest `max_allowed_packet`): a hostile
  server could otherwise make the client allocate without bound. Unit
  `packets_over_the_limit_are_refused`.
- **`ssl-ca` turns verification on** with `preferred` and `required` (as `verify-ca`, like MySQL
  clients) instead of being ignored: live `tls_config_is_built_per_options`.
- **The migrator refuses to run inside a transaction** (`MigrateError::InTransaction`): its
  DDL and bookkeeping would commit the caller's work. With autocommit off, any open
  transaction counts (a `BEGIN` or not): commit or roll back first. Live
  `refused_inside_a_transaction`.
- **A `.down.sql` without its `.up.sql`** (alone, or next to a simple migration) is refused:
  unit `resolve_dir_names_and_duplicates`.
- **`BulkInsert::execute` reports committed rows** on failure (`Error::BulkPartial`, which
  `as_database_error()` sees through; never retryable, since a rerun would insert the rows
  twice; inside a transaction, judged before the load, not after the failure): unit
  `bulk_partial_is_never_retryable`, live
  `a_failed_batch_reports_what_was_written`.
- **The pool closes connections it drops with `COM_QUIT`** (expired on return, or returned
  to a closed pool), instead of dropping the socket: mock
  `connections_the_pool_drops_are_closed_with_quit`.
- **Failover on more errors:** a server shutting down (1053, 1077), a garbled first handshake
  packet (now an I/O error), or a TiDB too old (rolling upgrade); later protocol errors such
  as an unsupported auth plugin still fail at once: mock `failing_servers_fail_over`.
- **`quote_str` works with `NO_BACKSLASH_ESCAPES`:** strings with a backslash or NUL are sent
  as `_utf8mb4 X'…'`. TiDB applies the mode to text queries only. Live
  `quoted_strings_read_back_in_both_backslash_modes`.
- **Date and time text with extra fields** (`1:02:03:04`, `2026-01-02-03`) is an error instead
  of being truncated: unit `parse_datetime_text`, `time_round_trip`.
- **RawKV region cache keeps the newer region:** a lagging PD answer or `EpochNotMatch` hint
  no longer replaces a region split or merged since (epoch `version`, and `conf_ver` within
  one region): unit `insert_refuses_an_older_epoch`.
- **RawKV retries an unreachable PD** (region and store lookups) within
  `Config::retry_deadline` instead of failing on the first PD hiccup, and finds a new PD leader
  among the members `GetMembers` reported, not only the configured endpoints: unit (fake PD)
  `a_pd_outage_is_retried_within_the_deadline`, `a_new_leader_is_found_among_members_not_configured`.
- **RawKV retries PD calls only on transport errors:** another gRPC code (a cluster-ID
  mismatch) returns at once and keeps the leader: unit `an_answer_is_not_retried_as_a_leader_failure`,
  `grpc::tests::transport_failures`.
- **RawKV batches TiKV refuses as too large** (`RaftEntryTooLarge`, gRPC message size) are
  resent in halves down to single keys: unit (fake TiKV) `too_large_batches_are_halved`,
  `a_too_large_single_key_fails`, `grpc::tests::too_large`.
- **RawKV docs:** a resent `compare_and_swap` may already have been applied (`swapped: false`
  with `previous == Some(new)`): rustdoc on `compare_and_swap` and `RawClient`, docs/how-to.md.
- **RawKV review fixes:** tonic's own size-limit error (`OutOfRange`) is recognized as "too
  large" (unit `grpc::tests::too_large`); a PD leader that just failed is asked last, so a
  hanging one doesn't cost a `connect_timeout` per lookup (unit `the_failed_leader_is_asked_last`);
  `split_regions` retries an unreachable PD like the other operations **(no test)**.
- **Pool balancing counts connections being opened:** connections opened at the same time
  (a burst of `acquire`s, refilling after an outage) no longer all go to the server that had
  the fewest when they started (was 1/5 instead of 3/3): unit `connections_being_opened_count`.

**Macros and offline data**
- **Tuple `FromRow` fields count only the columns read:** a `skip` or `flatten` field no longer
  shifts the next fields' positions: `tisqlx/tests/macros.rs`
  (`tuple_positions_skip_fields_without_a_column`).
- **`tisqlx prepare -- --target-dir X` works:** the directory replaces the default base of
  prepare's own directories instead of being passed to cargo twice: unit
  `user_target_dir_is_split_off`.
- **Bind arguments are type-checked** where the analyzer finds the column next to a `?`:
  unit `params::tests` and `bind_check::tests`, acceptance in `tisqlx/tests/macros.rs`
  (`bind_arguments_of_compatible_types`), rejection in `tests/ui-query/bind_types.rs`.
  Unsuffixed numeric literals are classified from the syntax, since their type is still being
  inferred when the check runs.
- **A `LIKE` pattern is checked only against text and binary columns,** and a statement with
  an executable comment is not analysed: unit `like_patterns_are_told_apart_from_values`,
  `executable_comments_disable_the_analysis`.
- **Unaliased expression names are not parsed as overrides** (`DATE_FORMAT(c, '%H:%i')`), and
  **a directory named `.env` no longer hangs the build:** unit `query::tests::overrides`,
  `describe::tests::a_directory_named_dotenv_is_skipped`.
- **The derives reject attributes they would ignore,** and `rename_all` keeps an acronym as
  one word: `tests/ui/from_row_rename.rs`, `tests/ui/type_derive_errors.rs`, unit
  `acronyms_are_one_word`.
- **The CLI reports a malformed `.env`,** and `migrate build-script` escapes any path:
  `tisqlx-cli/tests/cli.rs` (`dotenv_lookup`, `build_script_compiles_for_any_path`).
- **`tisqlx prepare` honours `-p`/`--package` and `--manifest-path`.** `--workspace` and
  `--all-targets` may be passed again, and with `-p`/`--exclude` the other packages' files are
  kept and not reported stale: unit tests in `prepare.rs`. A relative `--manifest-path` works
  from any directory **(no test)**.
- **(no test)** `describe` times out after 30 s; `query_file!` normalises CRLF, so its offline
  data matches on every OS; the offline lookup stops at the workspace root (the directory with
  `Cargo.lock`).
- **Concurrent runs of a `#[tisqlx::test]`** against one server take turns (a `GET_LOCK` per
  test database) instead of dropping each other's database: live (`tisqlx/tests/test_attr.rs`)
  `concurrent_runs_of_a_test_do_not_collide`.
- **A repeated derive attribute is an error** (`rename`, `rename_all`, `default`, `skip`,
  `flatten`, `json`, `try_from`), not "the last one wins": UI `repeated_attrs`.
- **Expansions are fully path-qualified** (`Ok`, `Err`, `drop` were not): `tisqlx/tests/hygiene.rs`
  compiles every macro with the prelude names shadowed.
- **`prepare` ignores line endings** in `.tisqlx/` (a Windows checkout is not stale): unit
  `line_endings_do_not_make_data_stale`. When it removes stale queries without feature flags,
  it says that queries behind a disabled feature count as unused **(no test)**.

**Session time zones** (`tisqlx-core/src/tz.rs`)
- Zone data comes from jiff with the system tzdata (bundled only on Windows). Around DST
  changes, wall times map to instants exactly as TiDB maps them (Go's `time.Date`, with gap
  times clamped to the transition).
- Tests: unit `tz::tests`; live `timezone::*` (round trips in Europe/Paris, and DST parity with
  `UNIX_TIMESTAMP` in Paris and New York).

**Performance**
- **Cached statements compare result metadata by its bytes** instead of decoding several
  strings per column on every execute, and keep the result's metadata (which TiDB may encode
  differently from the PREPARE answer): about 30% less client CPU per query with 8 columns
  (18.6 → 13 µs, TLS off, single connection). Live `cached_statements_share_their_column_metadata`.

**Features** (described in [docs/](docs/README.md))
- **`BulkInsert`:** unit tests for statement building and the time-zone offsets of appended
  rows; live `bulk::*` for batching by rows and by bytes, instants and NULLs in a Paris session,
  the three conflict modes, a failed second batch, and all or nothing inside a transaction.
  `SHOW CONFIG` falls back to the 100 MB default of `txn-total-size-limit` when it isn't allowed.
- **Several TiDB servers per pool:** unit `balance::tests` and URL parsing; mock (spread over two
  servers, a dead one skipped, an unresponsive one only costs its share of the timeout, a
  connection lost during the TLS handshake and a full server (1040) fail over, a wrong
  password doesn't); live (a dead host in the list, `localhost` with and without DNS
  balancing); cluster (both TiDB nodes get connections).
- **`Acquire`:** live `acquire_accepts_pools_connections_and_transactions`.
- **`#[tisqlx::test]`, with migrations and fixtures:** `tisqlx/tests/test_attr.rs`, and
  `tests/ui/test_attr_errors.rs` for the compile errors.
- **`Pool::transaction_retry_if` and `tisqlx::error::is_retryable`:** live
  `retry_with_a_foreign_error_type`.
- **`i128`/`u128`, `&RawValue`, `Box<T>`/`Arc<T>`:** live `wide_integers_and_raw_json`.
- **`migrate revert --all`,** and the output of a failed revert: `tisqlx-cli/tests/cli.rs`.

**Test infrastructure**
- **A TiDB node restart:** cluster `pool_moves_off_a_stopped_tidb_node_and_back` kills node 1
  under a 3/3 pool (`scripts/tidb.sh cluster-stop-db`): only its 3 connections fail, once
  each; writes continue on node 0 (6/0); after `cluster-start-db`, new connections return
  (3/3).
- **RawKV failover, live** (`make db-rawkv3 test-rawkv-failover`: PD + 3 TiKV, nightly CI
  job `rawkv-failover`): `follows_leader_transfers` moves leaders with PD operators (one
  immediate retry on `NotLeader`, then the cached leader is used); `survives_a_stopped_store`
  kills the leader's TiKV and retries until a new leader is elected (10–18 s).
- **TLS verification is tested against a real CA:** the test TiDB uses a certificate from a
  test CA made by `scripts/tidb.sh` (IP 127.0.0.1 only): live
  `certificates_are_verified_against_a_ca` (verify-ca passes any name, verify-identity checks
  it, unknown CA and unreadable CA files fail).
- **Public API coverage:** every executor (`&Pool`, `&mut PoolConnection`, `&mut Transaction`)
  and `describe`, row accessors, column type names, error helpers: live `api::*`.
- **Every CI job is green:** `audit` since serde_json 1.0.157, `cluster` (nightly), and
  `rawkv` once its tiup components are downloaded up front, with retries
  (`scripts/tidb.sh rawkv-install`): the tiup mirror sometimes serves a `root.json` that
  fails its signature check.
- **Cluster tier** (`make db-cluster test-cluster`, see [TESTING.md](TESTING.md)): TiFlash
  reads, DDL on one node with a cached statement on the other, stale reads returning old data,
  and pessimistic lock-wait timeouts. The `resource-group` option and pool recovery after
  `KILL` work standalone, so they are in the live tier.
- **Skipped tests are visible:** every test that needs a database is `#[ignore]`d with the
  `make` target that runs it.
