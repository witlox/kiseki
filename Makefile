# Kiseki — root Makefile
#
# Three test tiers (cascading; each higher tier includes the lower):
#
#   make test-fast        Tier 1 — DEFAULT. Fast unit tests
#                         (kiseki-acceptance excluded; tests marked
#                         `#[ignore = "slow:…"]` skipped) plus the
#                         BDD `@smoke` subset (KISEKI_BDD_FAST=1).
#                         Target: a few minutes wall on a dev box.
#                         Run between every code edit; runs as the
#                         pre-commit gate.
#
#   make test-slow        Tier 2 — adds the `#[ignore = "slow:…"]`
#                         unit tests + every BDD scenario the smoke
#                         filter skipped. Re-runs Tier 1 first so a
#                         single `make test-slow` covers both. Run
#                         pre-PR.
#
#   make test-full        Tier 3 — adds Python e2e via docker compose.
#                         Slowest; weekly / pre-merge / CI release
#                         lane. Runs `make test-slow` first.
#
# `make` (no target) = `make verify` = fmt-check + clippy + Tier 1
# + arch-check. The pre-commit standard.
#
# Tooling:
#   - cargo-nextest is required (`cargo install cargo-nextest --locked`).
#   - Slow unit tests: annotate with `#[ignore = "slow: <reason>"]`.
#     Plain `cargo test` and Tier 1 skip them; Tier 2 picks them up
#     via `cargo nextest run --run-ignored=only`.
#   - BDD smoke selection: the existing `KISEKI_BDD_FAST=1` runtime
#     branch in `crates/kiseki-acceptance/tests/acceptance.rs`. No
#     new tags needed.

.PHONY: runtime-bins all verify verify-full verify-lean \
        test test-fast test-slow test-full e2e perf-gate \
        rust-fmt rust-fmt-check rust-clippy rust-deny rust-build \
        check fmt build clean help arch-check \
        kernel-coverage linked-kernels invariant-attribution unit-source-integrity \
        unbound-steps self-witnessing-steps mutant-patches adr-impl-refs adr-mirror absent-producers audit-sources requester-table docs-sync check-tools bdd-tmpdir

SHELL := /bin/bash

# --- Rust toolchain commands ---
CARGO        ?= cargo

# --- libclang autodetect (kiseki-fuse-sys uses bindgen) ---
# bindgen needs **two** pieces:
#   1. `libclang.so*` itself — via LIBCLANG_PATH.
#   2. clang's resource-dir (where builtin headers like `stdarg.h`
#      live) — via BINDGEN_EXTRA_CLANG_ARGS=-resource-dir=<path>.
# Without (2), bindgen finds libclang OK but then fails with
#   ClangDiagnostic("/usr/include/fuse3/fuse_log.h: fatal error:
#   'stdarg.h' file not found")
# The pair must be exported together so e2e cargo-build fixtures
# in `tests/e2e/test_fuse_client.py` inherit them via subprocess.run().
# Stock Ubuntu/Debian wires both via the system clang package
# (default search path works); Arch + rocm
# (`/opt/rocm/lib/llvm/lib` + `clang/<major>/include`), Fedora
# (`/usr/lib64` + `clang/<major>/include`), or any non-system clang
# install needs explicit pointers.
LIBCLANG_PATH ?= $(shell \
  for d in /usr/lib/llvm-*/lib /usr/lib64 /usr/lib/x86_64-linux-gnu /opt/rocm/lib/llvm/lib; do \
    [ -f "$$d/libclang.so" ] || [ -f "$$d/libclang.so.1" ] && { echo "$$d"; break; }; \
  done)
export LIBCLANG_PATH

# Pick the highest-numbered clang/<major> directory under LIBCLANG_PATH
# (where `include/stdarg.h` lives). On stock Ubuntu/Debian bindgen
# already finds it via /usr/lib/clang/<major>/include with no help;
# on out-of-tree installs the resource-dir flag is mandatory.
BINDGEN_EXTRA_CLANG_ARGS ?= $(shell \
  if [ -n "$(LIBCLANG_PATH)" ] && [ -d "$(LIBCLANG_PATH)/clang" ]; then \
    rdir="$$(ls -1 $(LIBCLANG_PATH)/clang 2>/dev/null | sort -rn | head -1)"; \
    if [ -n "$$rdir" ] && [ -f "$(LIBCLANG_PATH)/clang/$$rdir/include/stdarg.h" ]; then \
      echo "-resource-dir=$(LIBCLANG_PATH)/clang/$$rdir"; \
    fi; \
  fi)
export BINDGEN_EXTRA_CLANG_ARGS

# Tier 1 — fast unit (workspace minus acceptance via default-members
# AND profile filter for safety). No ignored tests. The
# kiseki-chunk-cluster gRPC+TLS round-trip tests need their OWN
# process so the rustls `CryptoProvider::install_default()` they call
# wins uncontested — workspace-parallel load lets another test's tonic
# client install first, after which the TLS handshake codec_path
# rejects with `received corrupt message of type InvalidContentType`
# and the round-trip times out (observed: 360 s × 2 = entire Tier-1
# wall before this split). Two invocations is the cheapest fix; the
# CI workflow does the same. Same shape for Tier 2's
# `--run-ignored=only` lane below.
NEXTEST_FAST_UNIT_MAIN     ?= $(CARGO) nextest run --profile fast --workspace --exclude kiseki-acceptance --exclude kiseki-chunk-cluster --locked
NEXTEST_FAST_UNIT_TLS_PEER ?= $(CARGO) nextest run --profile fast -p kiseki-chunk-cluster --locked
# Tier 1 — BDD @smoke. KISEKI_BDD_FAST=1 flips the cucumber runner
# branch in acceptance.rs to skip @slow + non-smoke @integration.
# `cargo test`, not nextest: the cucumber binary is `harness = false`,
# so nextest's libtest-style enumeration (`--list --format terse`)
# fails on cucumber-rs's clap parser. cargo test invokes the binary
# directly with no libtest pre-flight, which is what cucumber expects.
# BDD scenarios with `@integration` spawn real `kiseki-server`
# processes via `ClusterHarness`. The harness expects the runtime
# binary at `target/debug/kiseki-server` (or wherever
# `KISEKI_SERVER_BIN` points). nextest builds only test binaries —
# not the runtime — so the BDD recipe carries an explicit prerequisite.
KISEKI_SERVER_BIN  ?= target/debug/kiseki-server
# The BDD harness gives every spawned node a `tempfile::tempdir()` data
# dir (`cluster_harness.rs`), which honors TMPDIR and otherwise lands in
# /tmp. On a host where /tmp is a tmpfs that puts every node's fjall
# store in RAM: four concurrent scenarios x three nodes exhausted a 14 GiB
# tmpfs mid-run, and the failure mode is a hard EDQUOT partway through a
# lane rather than a clean error. Pin it to a disk-backed path under
# target/ so the full lane is bounded by disk, not RAM.
BDD_TMPDIR         ?= $(abspath target/bdd-tmp)
BDD_TMP_ENV        ?= TMPDIR=$(BDD_TMPDIR)
NEXTEST_FAST_BDD   ?= $(BDD_TMP_ENV) KISEKI_BDD_FAST=1 KISEKI_SERVER_BIN=$(abspath $(KISEKI_SERVER_BIN)) $(CARGO) test --locked -p kiseki-acceptance --test acceptance --test ports
# Tier 2 — only the slow-marked unit tests (Tier 1 already ran the
# fast ones; this fills in the rest). Same TLS-peer split.
# `--no-tests=warn` because nextest 0.9.x defaults to exit 4 when
# no tests match the filter, and that's the natural state while
# the workspace has zero `#[ignore = "slow:…"]` tests.
# `-E 'not test(measure_)'` — `measure_*` is the manual perf-probe
# naming convention (`#[ignore = "perf probe: …"]`); probes are run
# by hand with --nocapture, never in a CI lane.
NEXTEST_SLOW_UNIT_MAIN     ?= $(CARGO) nextest run --profile slow --run-ignored=only --no-tests=warn -E 'not test(measure_)' --workspace --exclude kiseki-acceptance --exclude kiseki-chunk-cluster --locked
NEXTEST_SLOW_UNIT_TLS_PEER ?= $(CARGO) nextest run --profile slow --run-ignored=only --no-tests=warn -p kiseki-chunk-cluster --locked
# Tier 2 — full BDD (no env var → no @smoke / @slow filtering).
# Same `cargo test` rationale as Tier 1.
NEXTEST_SLOW_BDD   ?= $(BDD_TMP_ENV) KISEKI_SERVER_BIN=$(abspath $(KISEKI_SERVER_BIN)) $(CARGO) test --locked -p kiseki-acceptance --test acceptance

# Plain build (default-members → no acceptance).
CARGO_BUILD  ?= $(CARGO) build --all-targets --locked
# Clippy at the same scope CI runs (full workspace including
# acceptance — clippy is cheap, value is high).
CARGO_CLIPPY ?= $(CARGO) clippy --workspace --all-targets --locked -- -D warnings
CARGO_FMT    ?= $(CARGO) fmt --all

all: verify ## Default: pre-commit (fmt-check + clippy + Tier 1 tests + arch-check)

help: ## Show this help
	@awk 'BEGIN {FS = ":.*?## "} /^[a-zA-Z_-]+:.*?## / {printf "  %-22s %s\n", $$1, $$2}' $(MAKEFILE_LIST)

# ---------------------------------------------------------------------
# Tool checks
# ---------------------------------------------------------------------

check-tools: ## Verify required tools are installed
	@command -v $(CARGO) >/dev/null || { echo "cargo not found in PATH"; exit 1; }
	@$(CARGO) nextest --version >/dev/null 2>&1 || { \
		echo "cargo-nextest not installed."; \
		echo "Install: cargo install cargo-nextest --locked"; \
		exit 1; \
	}

# ---------------------------------------------------------------------
# Rust — formatting + lints
# ---------------------------------------------------------------------

rust-fmt: ## Apply rustfmt to all crates
	$(CARGO_FMT)

rust-fmt-check: ## Check rustfmt without modifying files
	$(CARGO_FMT) -- --check

rust-clippy: ## cargo clippy with -D warnings (workspace, including kiseki-acceptance)
	$(CARGO_CLIPPY)

rust-deny: ## cargo-deny (licenses, advisories, bans)
	@if command -v cargo-deny >/dev/null; then \
		$(CARGO) deny check; \
	else \
		echo "cargo-deny not installed; skipping (install: cargo install cargo-deny)"; \
	fi

rust-build: ## cargo build (default-members — no acceptance)
	$(CARGO_BUILD)

# ---------------------------------------------------------------------
# Rust — test tiers
# ---------------------------------------------------------------------

# Phony on purpose: a file target with no prerequisites ran only when
# the binary was missing, so BDD could run a stale kiseki-server. cargo
# is incremental, so rebuilding every time costs a no-op check.
# kiseki-keyserver is spawned next to it (GH #109): every harnessed node
# fetches its system master key from one.
runtime-bins: ## kiseki-server + kiseki-keyserver (the BDD harness spawns both)
	$(CARGO) build --locked -p kiseki-server
	$(CARGO) build --locked -p kiseki-keymanager --bin kiseki-keyserver

bdd-tmpdir: ## Create the disk-backed TMPDIR the BDD harness uses for node data dirs
	@mkdir -p $(BDD_TMPDIR)

test-fast: check-tools bdd-tmpdir runtime-bins ## Tier 1: fast unit + BDD @smoke (the default)
	$(NEXTEST_FAST_UNIT_MAIN)
	$(NEXTEST_FAST_UNIT_TLS_PEER)
	$(NEXTEST_FAST_BDD)

test-slow: test-fast bdd-tmpdir ## Tier 2: Tier 1 + slow-marked unit + full BDD
	$(NEXTEST_SLOW_UNIT_MAIN)
	$(NEXTEST_SLOW_UNIT_TLS_PEER)
	$(CARGO) build --locked -p kiseki-client --features fuse,native --bin kiseki-client
	$(NEXTEST_SLOW_BDD)

test-full: test-slow e2e ## Tier 3: Tier 2 + Python e2e via docker compose

test: test-fast ## Alias for `test-fast` — the pre-commit standard

perf-gate: ## Perf floor: current tree vs pinned baseline on the local 3-node harness (run before merging write-path/perf PRs)
	bash scripts/perf-gate.sh

verify-lean: ## Formal verification: in-place Anneal MIR units, Lean 4 protocol theorems and the theorem (needs cargo-anneal + pinned Lean)
	bash verification/verify.sh

kernel-coverage: ## Gate: every Anneal-verified kernel fn is reachable from production (no toolchain needed)
	@# A receipt proves a theorem about a function body, not that anything
	@# calls it. This keeps the set of verified-but-unreachable kernel
	@# functions from growing silently. Pure Python + git grep, so it runs
	@# in seconds and needs neither cargo-anneal nor Lean.
	python3 verification/kernel-coverage.py --self-test
	python3 verification/kernel-coverage.py

CLIENT_ALL := fuse,native,remote-http,remote-nfs
linked-kernels: ## Gate: the finished programs contain the proven functions (builds them; CI runs it on every PR)
	@# Asks the linker what kernel-coverage can only guess from source text.
	@# Not part of `check`: it builds six programs that `check` does not.
	python3 verification/linked-kernels.py --self-test
	cargo build --locked -p kiseki-server --bins
	cargo build --locked -p kiseki-keymanager --bin kiseki-keyserver
	cargo build --locked -p kiseki-client --features $(CLIENT_ALL) --bins
	cargo build --locked -p kiseki-client --features ffi,$(CLIENT_ALL) --lib
	python3 verification/linked-kernels.py

requester-table: ## Gate: every operation has its row in ADR-059 D6, and who asks is decided at a listener only
	python3 verification/requester-table.py --self-test
	python3 verification/requester-table.py

absent-producers: ## Gate: the I-A7 event classes nothing produces still have no producer
	python3 verification/absent-producers.py --self-test
	python3 verification/absent-producers.py

audit-sources: ## Gate: every labelled source of audit text has been looked at (I-A3)
	python3 verification/audit-sources.py --self-test
	python3 verification/audit-sources.py

invariant-attribution: ## Gate: every invariant ID verification/README.md claims is actually in that unit's Spec.lean or target .rs
	@# The README is the index of what the proof suite covers, and
	@# CLAUDE.md's family-coverage figure is computed from it. A row
	@# claiming ground the unit never touches inflates the apparent reach
	@# of the whole suite -- the 2026-12-11 audit found `I-NG1..I-NG17`
	@# asserted for a kernel covering {NG6c,9,11,12,14,18,19,22,24,26,28}.
	@# Shrink-only allowlist; pure Python, no toolchain.
	python3 verification/invariant-attribution.py

unit-source-integrity: ## Gate: each Anneal unit still compiles standalone and matches its receipt's source digests (no toolchain needed)
	@# An Anneal in-place unit compiles its target as a standalone crate with
	@# no external crates linked. So wiring a verified file to a kernel in
	@# another crate -- the single most common move in the enforcement-parity
	@# plan -- breaks that unit's compilation even though `cargo build` is
	@# happy, and editing the file at all invalidates the receipt's recorded
	@# source digest. Commit 63a462f did both in one line and it took a
	@# 10-minute CI job to find out. Pure Python + rustc metadata pass, so it
	@# runs in seconds here rather than in the proof lane.
	python3 verification/unit-source-integrity.py

# ---------------------------------------------------------------------
# Architecture enforcement (ADV-3)
# ---------------------------------------------------------------------

arch-check: ## Verify cross-crate boundaries (kiseki-control isolation + ADR-042 §1.8 enforcement)
	@# kiseki-control isolation: forbid data-path crate names appearing
	@# as a dep ENTRY (`<name> = ` at start of line), not in comments
	@# or other prose. Anchored on `^` + `\s*` to match Cargo dep keys.
	@! grep -E '^\s*kiseki-(log|chunk|composition|view|gateway|client|keymanager|crypto|raft|transport|server|audit|advisory)\s*=' \
	    crates/kiseki-control/Cargo.toml \
	    || { echo "VIOLATION: kiseki-control depends on a data-path crate"; exit 1; }
	@# Layering, the other direction: the log layer sits BELOW the control
	@# plane, so kiseki-log must not take kiseki-control as a runtime
	@# dependency ([dev-dependencies] is fine and is what it uses today).
	@# The rule above only guards control -> data-path, so an inversion
	@# here would have passed CI. Phase 18e nearly added one: the I-L15
	@# range predicate was first written into kiseki-control and called
	@# from kiseki-log, which only the compiler objected to. The predicate
	@# now lives in kiseki-common, which both may depend on.
	@awk '/^\[/{sec=$$0} /^[[:space:]]*kiseki-control[[:space:]]*=/{ \
	    if (sec=="[dependencies]") { print "VIOLATION: kiseki-log takes kiseki-control as a runtime dependency (log is below control; put shared rules in kiseki-common)"; exit 1 } }' \
	    crates/kiseki-log/Cargo.toml
	@# ADR-042 §1.8: ServerImpl is binding-agnostic — no
	@# `tonic::Request` / `tonic::Response` / `tonic::Streaming`, no
	@# TCP-framed `ConnectionContext`, no cxi `AttestationContext`
	@# may appear in the handler module. The grpc adapter (sibling
	@# module) is allowed to use tonic; ServerImpl reads request-
	@# source identity ONLY through `&dyn RequestPrincipal`. A future
	@# contributor adding a binding-specific shortcut method to
	@# ServerImpl fails CI before review.
	@#
	@# `tonic::Status` is the per-call error type returned by handler
	@# methods today and stays allowed (the bigger NativeError-mapping
	@# refactor is its own follow-up). All other `tonic::*` symbols
	@# are forbidden.
	@# Skip comment-only lines (`^\s*//`) so module-level docs that
	@# REFERENCE the forbidden symbols (e.g., explaining the rule)
	@# don't trip the grep — only real code references count.
	@violations=$$(grep -nE 'tonic::(Request|Response|Streaming)\b|tcp_framed::ConnectionContext|cxi::AttestationContext' crates/kiseki-gateway/src/native/server.rs | grep -vE '^[0-9]+:[[:space:]]*//' || true); \
	    if [ -n "$$violations" ]; then \
	        echo "VIOLATION (ADR-042 §1.8): kiseki-gateway::native::server references a binding-specific request type:"; \
	        echo "$$violations"; \
	        echo "ServerImpl must read request-source identity ONLY through &dyn RequestPrincipal. Move binding-specific code into kiseki-gateway::native::<binding>::adapter."; \
	        exit 1; \
	    fi

# ---------------------------------------------------------------------
# Aggregate targets
# ---------------------------------------------------------------------

fmt: rust-fmt ## Apply all formatters

mutant-patches: ## Gate: every planted bug in verification/mutants still fits the code
	python3 verification/mutant-patches.py

unbound-steps: ## Gate: no new BDD step definition is unreachable from every scenario
	@# cucumber's `fail_on_skipped` catches a scenario whose steps are
	@# undefined. Nothing caught the reverse -- a step definition no Gherkin
	@# line matches -- and that direction hides fabrications: phase 18f found
	@# two advisory steps deciding I-WA16/I-WA17 policy in the test itself
	@# with the limits hardcoded, waiting for a scenario that would then pass
	@# having tested nothing, plus 16 unbound steps covering the entire
	@# AccessRequest lifecycle. Ratcheting ceiling, not a hard zero.
	python3 verification/unbound-steps.py

.PHONY: self-witnessing-steps
self-witnessing-steps: ## Gate: no BDD Then step asserts on state it wrote itself
	@# A Then that writes world state and then asserts on what it wrote passes
	@# whether or not production does the thing the step is named for. Hard
	@# zero -- unlike unbound-steps there is no backlog to drain.
	python3 verification/self-witnessing-steps.py

.PHONY: docs-sync
docs-sync: ## Copy specs/architecture/adr/ -> docs/decisions/adr/ (specs is the source)
	@# `specs/` is ground truth ("Layer precedence"); the published book needs
	@# the files under mdbook's src (`book.toml` has src = "docs"), so they are
	@# copied rather than symlinked -- a symlink could not be verified against
	@# the CI mdbook build from here. One-way, no allowlist: if the book needs
	@# different text, change the source.
	cp specs/architecture/adr/*.md docs/decisions/adr/
	@echo "docs-sync: $$(ls specs/architecture/adr/*.md | wc -l) ADR(s) copied"

.PHONY: adr-mirror
adr-mirror: ## Gate: docs/decisions/adr/ is a byte-exact copy of the source
	@# Both trees were hand-maintained and 13 of 52 had drifted. Twelve were
	@# harmless (specs held the later rewrite); ADR-008's accepted Rev 2 existed
	@# ONLY in docs/, so the mirror -- not the source -- was authoritative for
	@# one decision, and nothing reported it. Fix with `make docs-sync`.
	python3 verification/adr-mirror.py

.PHONY: theorem-sync
theorem-sync: ## Gate: every specs/theorem.md section-4 line has exactly one tagged Lean def
	@# The clauses are stated twice -- in theorem.md section 4 and in
	@# verification/theorem/ (TheoremClauses.lean, TheoremCrypto.lean). Each def carries a
	@# `-- spec:` tag holding its normalized section-4 line; a line with no tag,
	@# a tag with no line, or a duplicate fails, so the two cannot drift.
	python3 verification/theorem-sync.py --final

.PHONY: lemma-index
lemma-index: ## Gate: specs/theorem.md section 5 says what the derivation's signatures say
	@# The safety rows of the lemma index are derived from
	@# verification/theorem/TheoremDerivation.lean: an ID's role is a clause
	@# whose proof takes its lemma as a hypothesis. The Lean build rejects an
	@# unused hypothesis; this checks the table against the signatures, the
	@# partition of every invariant into one role, the counts, and that each
	@# lemma's docstring still quotes its invariants.md row.
	python3 verification/lemma-index.py

.PHONY: kernel-bridge-sync
kernel-bridge-sync: ## Restated kernel predicates in verification/theorem/ match their Anneal unit specs (Phase 24)
	python3 verification/kernel-bridge-sync.py

.PHONY: lemma-obligations
lemma-obligations: ## Gate: one evidence row per safety lemma, no verdict above its evidence (Phase 24)
	@# specs/architecture/enforcement-map.md's lemma-obligations section
	@# records, per safety lemma, the evidence that the shipped code meets
	@# it. Every cited file, symbol, unit, bridge and mutant must exist,
	@# and a verdict needs the evidence its level names. A row whose
	@# evidence cannot be located fails; it does not pass.
	python3 verification/lemma-obligations.py --self-test
	python3 verification/lemma-obligations.py

.PHONY: adr-impl-refs
adr-impl-refs: ## Gate: ADRs must not cite implementation that does not exist
	@# ADRs name files, lines and symbols; code moves and the references
	@# rot. The expensive failure is a RENAME -- the reference reads as
	@# "never built" when the code shipped elsewhere, which is how work
	@# gets duplicated. Shrink-only baseline: a new miss fails, and a
	@# baselined entry that no longer misses also fails.
	python3 verification/adr-impl-refs.py

check: rust-fmt-check rust-clippy test-fast arch-check kernel-coverage invariant-attribution unit-source-integrity unbound-steps self-witnessing-steps mutant-patches adr-impl-refs adr-mirror theorem-sync lemma-index lemma-obligations kernel-bridge-sync absent-producers audit-sources requester-table ## Pre-commit (Tier 1 + lint + arch + kernel reachability + proof-claim honesty + proof-source integrity + BDD step reachability)

verify: check ## Alias for `check` — the pre-commit standard

verify-full: rust-fmt-check rust-clippy rust-deny test-full arch-check ## CI release-equivalent (Tier 3 + deny)

build: rust-build ## Build all artefacts

e2e: ## Python e2e tests via docker compose (Tier 3 component)
	@# `--wait` blocks until every service either passes its healthcheck
	@# (returns 0) or one fails / times out (returns non-zero). Without
	@# it, `up -d` reports success even when a node stays in `Created`
	@# (e.g. host port already bound), and the pytest run hits
	@# Connection-refused with no explanation. Timeout 180s is sized
	@# for Keycloak's cold start (Quarkus + Liquibase migration takes
	@# 70-90s on first boot); kiseki-server / vault come up in <10s.
	@# Real port conflicts fail in <5s, so we still fail-fast on those.
	docker compose up --build -d --wait --wait-timeout 180 || { \
		echo "compose up failed — service state:"; \
		docker compose ps; \
		echo "--- container logs (tail 50) ---"; \
		docker compose logs --tail=50; \
		docker compose down -v; \
		exit 1; \
	}
	.venv/bin/python3 -m pytest tests/e2e/ -m e2e -v || { docker compose logs --tail=200; docker compose down -v; exit 1; }
	docker compose down -v

clean: ## Remove build artefacts
	$(CARGO) clean
