//! What a node serves over HTTP for operators.
//!
//! [`ui`] is the web page. Every node shows the whole cluster, by reading the
//! `/metrics` and `/health` of the others
//! ([`aggregator`]).

pub mod admin_extra;
pub mod aggregator;
pub mod api;
pub mod auth;
pub mod events;
pub mod tenant_reads;
pub(crate) mod ui;
