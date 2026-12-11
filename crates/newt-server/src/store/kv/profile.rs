//! Where an embedded store's time goes: a write from submit to answer, the
//! group commit itself, reads waiting for a blocking thread. Built with the `kv-profile` feature, every
//! sample is kept in memory for [`report`]; otherwise recording does nothing.

use std::time::Instant;
#[cfg(feature = "kv-profile")]
use std::{collections::BTreeMap, fmt::Write as _, sync::Mutex};

#[cfg(feature = "kv-profile")]
static SAMPLES: Mutex<BTreeMap<&'static str, Vec<f64>>> = Mutex::new(BTreeMap::new());

#[cfg(not(feature = "kv-profile"))]
pub fn record(_name: &'static str, _started: Instant) {}

#[cfg(not(feature = "kv-profile"))]
pub fn report() -> String {
    "build with the kv-profile feature for the engine breakdown".to_owned()
}

#[cfg(feature = "kv-profile")]
pub fn record(name: &'static str, started: Instant) {
    let ms = started.elapsed().as_secs_f64() * 1000.0;
    SAMPLES
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .entry(name)
        .or_default()
        .push(ms);
}

#[cfg(feature = "kv-profile")]
pub fn report() -> String {
    let mut samples = SAMPLES
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .clone();
    let mut out = String::from(
        "engine                       p50     p90     p99     max   total s       n\n",
    );
    for (name, values) in &mut samples {
        values.sort_by(f64::total_cmp);
        let at = |fraction: f64| {
            #[expect(
                clippy::cast_possible_truncation,
                clippy::cast_sign_loss,
                clippy::cast_precision_loss,
                reason = "an index into a list"
            )]
            let index = ((values.len() as f64 - 1.0) * fraction).round() as usize;
            values.get(index).copied().unwrap_or_default()
        };
        let total: f64 = values.iter().sum::<f64>() / 1000.0;
        let _ = writeln!(
            out,
            "{name:<26}{:>8.2}{:>8.2}{:>8.2}{:>8.2}{:>10.2}{:>8}",
            at(0.5),
            at(0.9),
            at(0.99),
            at(1.0),
            total,
            values.len()
        );
    }
    out
}
