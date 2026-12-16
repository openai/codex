//! Host permissions for feature requests, independent of the feature's release stage.

use crate::FEATURES;
use crate::Feature;
use crate::Features;

/// Which hosts may enable a feature.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Audience {
    General,
}

/// Chosen by the host before loading settings. Permission alone never enables a feature.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum FeaturePolicy {
    #[default]
    Production,
}

impl FeaturePolicy {
    pub fn allows_audience(self, audience: Audience) -> bool {
        match audience {
            Audience::General => true,
        }
    }

    pub fn allows(self, feature: Feature) -> bool {
        self.allows_audience(feature.info().audience)
    }

    /// Check a complete candidate after resolving defaults, dependencies or constraints.
    pub fn first_disallowed(self, features: &Features) -> Option<Feature> {
        FEATURES
            .iter()
            .find(|spec| !self.allows_audience(spec.audience) && features.enabled(spec.id))
            .map(|spec| spec.id)
    }
}
