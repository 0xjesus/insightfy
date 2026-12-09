//! End-to-end regression tests: the built binary, a real ClickHouse, real
//! HTTP. Run them with `scripts/e2e.sh`.

mod dataset;
mod harness;
mod improvements;
mod collect;
mod recordings;
mod reports;
mod resilience;
mod service;
