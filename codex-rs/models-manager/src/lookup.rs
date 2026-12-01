//! Measures completed full-catalog reads and initialization. Storage returns a
//! candidate; the manager decides which snapshot actually satisfies the caller.

#[cfg(test)]
use std::future::Future;

use chrono::DateTime;
use chrono::Utc;

use crate::catalog::CatalogSelection;
use crate::catalog::CatalogState;

pub use codex_otel::CatalogLookupPurpose;
use codex_otel::CatalogLookupResult;
use codex_otel::CatalogLookupSource;

/// Where the cache adapter retrieved this candidate. Only used during the read.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CacheLayer {
    StartupMemory,
    Shared,
    Disk,
    Other,
}

impl CacheLayer {
    fn source(self) -> CatalogLookupSource {
        match self {
            Self::StartupMemory => CatalogLookupSource::StartupMemory,
            Self::Shared => CatalogLookupSource::SharedCache,
            Self::Disk => CatalogLookupSource::Disk,
            Self::Other => CatalogLookupSource::OtherCache,
        }
    }
}

/// Track publication until the caller selects its snapshot. Another request
/// can replace a publication between releasing the write lock and selection.
#[derive(Debug)]
pub(crate) enum Resolution {
    Snapshot,
    Cached(CacheLayer, u64),
    Fetched(Option<u64>),
    Disabled,
    Failed,
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) struct LookupOutcome(CatalogLookupResult, CatalogLookupSource);

impl Resolution {
    pub(crate) fn selected(
        self,
        state: &CatalogState,
        selection: CatalogSelection,
    ) -> LookupOutcome {
        let usable = selection == CatalogSelection::CurrentSnapshot
            && state.initialized
            && state.entry.fetched_at != DateTime::<Utc>::MIN_UTC;
        let source = if usable {
            CatalogLookupSource::CoreMemory
        } else {
            CatalogLookupSource::Fallback
        };
        match self {
            Self::Disabled => LookupOutcome(CatalogLookupResult::Bypass, source),
            Self::Snapshot if selection == CatalogSelection::DiscoveryDisabled => {
                LookupOutcome(CatalogLookupResult::Bypass, source)
            }
            Self::Failed => LookupOutcome(CatalogLookupResult::Error, source),
            Self::Fetched(generation) => {
                if usable && generation == Some(state.generation) {
                    LookupOutcome(CatalogLookupResult::Miss, CatalogLookupSource::Endpoint)
                } else {
                    LookupOutcome(CatalogLookupResult::Miss, source)
                }
            }
            Self::Cached(layer, generation) if usable && generation == state.generation => {
                LookupOutcome(CatalogLookupResult::Hit, layer.source())
            }
            Self::Snapshot | Self::Cached(..) => {
                if usable {
                    LookupOutcome(CatalogLookupResult::Hit, source)
                } else {
                    LookupOutcome(CatalogLookupResult::Fallback, source)
                }
            }
        }
    }
}

impl LookupOutcome {
    pub(crate) const BUSY: Self = Self(CatalogLookupResult::Error, CatalogLookupSource::None);

    pub(crate) fn record(self) {
        let purpose = CatalogLookupPurpose::current();
        #[cfg(test)]
        let _ = OBSERVED.try_with(|rows| {
            rows.borrow_mut()
                .push((self.0.as_str(), self.1.as_str(), purpose.as_str()))
        });
        codex_otel::record_model_catalog_lookup(purpose, self.0, self.1);
    }
}

#[cfg(test)]
type Observation = (&'static str, &'static str, &'static str);

#[cfg(test)]
tokio::task_local! {
    static OBSERVED: std::cell::RefCell<Vec<Observation>>;
}

#[cfg(test)]
pub(crate) async fn observe<F: Future>(future: F) -> Vec<Observation> {
    OBSERVED
        .scope(Default::default(), async {
            future.await;
            OBSERVED.with(std::cell::RefCell::take)
        })
        .await
}
