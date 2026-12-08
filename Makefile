# Single entry point for local development and CI. `make help` prints this list.
#
#   make db-up          start the dedicated test TiDB (v8.5.8, port 4100, TLS + socket)
#   make db-down        stop it
#   make test           unit + live tests (starts nothing; run db-up first); same as test-live
#   make test-unit      the tests that need no database
#   make lint           rustfmt --check and clippy -D warnings (make fmt reformats)
#   make doc            rustdoc with warnings as errors (broken intra-doc links)
#   make prepare        regenerate the offline query data (.tisqlx/); prepare-check verifies it
#   make ci             lint, doc, test-live, prepare-check
#   make msrv           check on Rust 1.88
#   make audit          RustSec advisories (needs cargo-audit)
#   make coverage       HTML coverage report over the live tier (needs cargo-llvm-cov)
#   make db-cluster     start the cluster tier (tiup playground: 2 TiDB, PD, TiKV, TiFlash)
#   make test-cluster   tests that need the real cluster; db-cluster-down stops it
#   make db-rawkv       start the RawKV tier (tiup playground: PD + TiKV only, TTL enabled)
#   make test-rawkv     the tisqlx-rawkv tests against it; db-rawkv-down stops it
#   make db-rawkv3      start the RawKV failover tier (PD + 3 TiKV, offset 35000)
#   make test-rawkv-failover  leader transfers and a stopped store against it; db-rawkv3-down stops it
#   make bench          throughput against the test DB (10 connections, 10 s per workload)
#   make bench-cluster  the same on a production-shaped playground (1 TiDB, 3 TiKV), started and stopped
#
# Tests never use a shared server: TISQLX_TEST_URL points at the dedicated instance.
# `make db-up TIDB_PORT=4200` (and the same TIDB_PORT on the test targets) uses another port.

TIDB_PORT   ?= 4100
TEST_URL    ?= tidb://root@127.0.0.1:$(TIDB_PORT)
TEST_SOCKET ?= $(CURDIR)/target/tidb/tidb.sock
MACROS_URL  := $(TEST_URL)/tisqlx_macros
MSRV        := 1.88
CLI         := cargo run -q -p tisqlx-cli --

# Live tier: tests run against the test DB, and the query macros are checked online too.
LIVE_ENV := TISQLX_TEST_URL=$(TEST_URL) TISQLX_TEST_SOCKET="$(TEST_SOCKET)" TISQLX_TEST_REQUIRE=1 \
	TISQLX_TEST_SSL_CA=$(CURDIR)/target/tidb/tls/ca.pem \
	DATABASE_URL=$(MACROS_URL) TISQLX_OFFLINE=false

.PHONY: help doc bench bench-cluster db-up db-down db-cluster db-cluster-down test-cluster db-rawkv db-rawkv-down test-rawkv db-rawkv3 db-rawkv3-down test-rawkv-failover fmt lint test-unit test test-live macros-db prepare prepare-check msrv audit coverage ci

help:
	@sed -n 's/^#   \(make .*\)/\1/p' Makefile

db-up:
	TIDB_PORT=$(TIDB_PORT) scripts/tidb.sh up

db-down:
	TIDB_PORT=$(TIDB_PORT) scripts/tidb.sh down

db-cluster:
	scripts/tidb.sh cluster-up

db-cluster-down:
	scripts/tidb.sh cluster-down

# Tests that need PD/TiKV/TiFlash and two TiDB nodes (skipped by the other tiers).
test-cluster:
	TISQLX_TEST_CLUSTER=$$(scripts/tidb.sh cluster-urls) TISQLX_TEST_REQUIRE_CLUSTER=1 \
		cargo test -p tisqlx-core --test live cluster:: -- --include-ignored

# RawKV client tests: a TiKV-only playground, since TTLs (API V1TTL) are refused next to TiDB.
db-rawkv:
	scripts/tidb.sh rawkv-up

db-rawkv-down:
	scripts/tidb.sh rawkv-down

test-rawkv:
	TISQLX_TEST_RAWKV_PD=$$(scripts/tidb.sh rawkv-pd) TISQLX_TEST_REQUIRE_RAWKV=1 \
		cargo test -p tisqlx-rawkv -- --include-ignored

# RawKV failover: 3 TiKV (3 replicas) so a region survives a stopped store. Its tests move
# leaders and stop and restart a store, so it is a cluster of its own, at port offset 35000.
RAWKV3 := RAWKV_PORT_OFFSET=35000 RAWKV_KV=3
db-rawkv3:
	$(RAWKV3) scripts/tidb.sh rawkv-up

db-rawkv3-down:
	$(RAWKV3) scripts/tidb.sh rawkv-down

test-rawkv-failover:
	TISQLX_TEST_RAWKV3_PD=$$($(RAWKV3) scripts/tidb.sh rawkv-pd) TISQLX_TEST_REQUIRE_RAWKV3=1 \
		cargo test -p tisqlx-rawkv --test failover -- --include-ignored --nocapture

fmt:
	cargo fmt --all

lint:
	cargo fmt --all --check
	cargo clippy --workspace --all-targets -- -D warnings

doc:
	RUSTDOCFLAGS="-D warnings" cargo doc -q --workspace --no-deps

# No database needed: live tests skip, macros compile from .tisqlx/.
test-unit:
	cargo test --workspace

# Unit + live tests (the `#[ignore]`d ones need the database); fails if it is unreachable.
test-live test: macros-db
	$(LIVE_ENV) cargo test --workspace --exclude tisqlx-rawkv -- --include-ignored --skip cluster::

# Schema the query macros are checked against.
macros-db:
	DATABASE_URL=$(MACROS_URL) $(CLI) database setup --source tisqlx/tests/migrations

# Regenerate the offline query data (.tisqlx/) against the test database.
prepare: macros-db
	DATABASE_URL=$(MACROS_URL) $(CLI) prepare

# Fail if the committed offline data is stale.
prepare-check: macros-db
	DATABASE_URL=$(MACROS_URL) $(CLI) prepare --check

msrv:
	CARGO_TARGET_DIR=target/msrv cargo +$(MSRV) check -q --workspace --all-targets

# Throughput (release build). Override e.g. `make bench BENCH_ARGS="--connections 50 --workload select"`.
BENCH_ARGS ?=
bench:
	cargo run -q --release -p tisqlx-core --example bench -- --url $(TEST_URL) $(BENCH_ARGS)

# Not the default benchmark: a production-shaped cluster (3 TiKV, so every write is replicated
# 3 times; 1 TiDB; no TiFlash) at port offset 20000, started for the run and stopped after.
BENCH_CLUSTER := CLUSTER_PORT_OFFSET=20000 CLUSTER_DB=1 CLUSTER_KV=3 CLUSTER_TIFLASH=0
bench-cluster:
	$(BENCH_CLUSTER) scripts/tidb.sh cluster-up
	cargo run -q --release -p tisqlx-core --example bench -- --url $$($(BENCH_CLUSTER) scripts/tidb.sh cluster-url) $(BENCH_ARGS); \
		status=$$?; $(BENCH_CLUSTER) scripts/tidb.sh cluster-down; exit $$status

audit:
	cargo audit

coverage: macros-db
	$(LIVE_ENV) cargo llvm-cov --workspace --exclude tisqlx-rawkv --html -- --include-ignored --skip cluster::
	@echo "report: target/llvm-cov/html/index.html"

ci: lint doc test-live prepare-check
