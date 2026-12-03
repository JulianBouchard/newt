//! What the server tells about itself: its events and the observers that
//! hear them, the JSONL log, load metrics and Prometheus counters, and the
//! reports built from a log (the cache report card and the run profile).

pub mod cache_card;
pub mod counters;
pub mod events;
pub mod jsonl;
pub mod metrics;
pub mod profile;
