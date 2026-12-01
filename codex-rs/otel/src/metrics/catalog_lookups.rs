//! Counts catalog reads without taking an instrument or exporter lock on the caller's thread.
//! At collection, pending lookups feed a counter shared by the periodic and runtime readers.

use opentelemetry::KeyValue;
use opentelemetry::metrics::Meter;
use std::collections::BTreeMap;
use std::future::Future;
use std::sync::Arc;
use std::sync::atomic::AtomicU64;
use std::sync::atomic::Ordering;

pub(super) const METRIC: &str = "codex.remote_models.lookup.outcome";
// The same definitions select the atomic slot at record time and label it at collection time.
macro_rules! catalog_dimension {
    (
        $(#[$meta:meta])* $name:ident {
            $($(#[$variant_meta:meta])* $variant:ident => $label:literal),+ $(,)?
        }
    ) => {
        $(#[$meta])*
        #[derive(Debug, Clone, Copy, PartialEq, Eq)]
        pub enum $name {
            $($(#[$variant_meta])* $variant),+
        }

        impl $name {
            const LABELS: &'static [&'static str] = &[$($label),+];

            pub fn as_str(self) -> &'static str {
                Self::LABELS[self as usize]
            }
        }
    };
}

catalog_dimension! {
    /// The operation driving a catalog request. Re-enter the scope in spawned work.
    #[derive(Default)]
    CatalogLookupPurpose {
        #[default]
        Foreground => "foreground",
        ThreadStart => "thread_start",
        ColdResume => "cold_resume",
        Warmup => "warmup",
        Maintenance => "maintenance",
    }
}

catalog_dimension! {
    CatalogLookupResult {
        Hit => "hit",
        Miss => "miss",
        Bypass => "bypass",
        Error => "error",
        Fallback => "fallback",
    }
}

catalog_dimension! {
    CatalogLookupSource {
        CoreMemory => "core_memory",
        StartupMemory => "startup_memory",
        SharedCache => "shared_cache",
        Disk => "disk",
        OtherCache => "other_cache",
        Endpoint => "endpoint",
        Fallback => "fallback",
        None => "none",
    }
}

tokio::task_local! {
    static PURPOSE: CatalogLookupPurpose;
    static EXPECTED_ENDPOINT: String;
}

impl CatalogLookupPurpose {
    pub async fn scope<F: Future>(self, future: F) -> F::Output {
        PURPOSE.scope(self, future).await
    }

    /// Attribute catalog GETs to the host application's configured endpoint.
    /// The endpoint is compared locally and never emitted as a metric label.
    pub async fn scope_with_endpoint<F: Future>(self, endpoint: String, future: F) -> F::Output {
        EXPECTED_ENDPOINT.scope(endpoint, self.scope(future)).await
    }

    pub fn dispatch_target(matches_endpoint: impl FnOnce(&str) -> bool) -> &'static str {
        match EXPECTED_ENDPOINT.try_with(|expected| matches_endpoint(expected)) {
            Ok(true) => "configured",
            Ok(false) => "other",
            Err(_) => "unclassified",
        }
    }

    pub fn current() -> Self {
        PURPOSE.try_with(|p| *p).unwrap_or_default()
    }
}

#[derive(Debug, Default)]
pub(super) struct CatalogLookups {
    pending: [[[AtomicU64; CatalogLookupSource::LABELS.len()]; CatalogLookupResult::LABELS.len()];
        CatalogLookupPurpose::LABELS.len()],
}

impl CatalogLookups {
    pub(super) fn register(meter: &Meter, default_tags: &BTreeMap<String, String>) -> Arc<Self> {
        let counters = Arc::new(Self::default());
        let observed = Arc::clone(&counters);
        let default_tags: Vec<_> = default_tags
            .iter()
            .filter(|(key, _)| !matches!(key.as_str(), "purpose" | "outcome" | "source"))
            .map(|(key, value)| KeyValue::new(key.clone(), value.clone()))
            .collect();
        let counter = meter.u64_counter(METRIC).build();
        // Either reader can trigger collection. Draining once into a synchronous counter gives
        // each reader its own aggregation and leaves idle delta collections empty. The callback
        // instrument only schedules the drain and never publishes a measurement of its own.
        let _collection_hook = meter
            .u64_observable_counter("codex.remote_models.lookup.collect")
            .with_callback(move |_| {
                let mut tags = default_tags.clone();
                for (purpose, outcomes) in
                    CatalogLookupPurpose::LABELS.iter().zip(&observed.pending)
                {
                    for (outcome, sources) in CatalogLookupResult::LABELS.iter().zip(outcomes) {
                        for (source, count) in CatalogLookupSource::LABELS.iter().zip(sources) {
                            let delta = count.swap(/*val*/ 0, Ordering::Relaxed);
                            if delta > 0 {
                                tags.truncate(default_tags.len());
                                tags.extend([
                                    KeyValue::new("purpose", *purpose),
                                    KeyValue::new("outcome", *outcome),
                                    KeyValue::new("source", *source),
                                ]);
                                counter.add(delta, &tags);
                            }
                        }
                    }
                }
            })
            .build();
        counters
    }

    pub(super) fn record(
        &self,
        purpose: CatalogLookupPurpose,
        outcome: CatalogLookupResult,
        source: CatalogLookupSource,
    ) {
        self.pending[purpose as usize][outcome as usize][source as usize]
            .fetch_add(/*val*/ 1, Ordering::Relaxed);
    }
}
