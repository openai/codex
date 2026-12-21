//! Caller-specific access programs and Daybreak availability from the model catalog.
//!
//! Discovery metadata does not grant access; inference still enforces authorization.

use schemars::JsonSchema;
use serde::Deserialize;
use serde::Deserializer;
use serde::Serialize;
use ts_rs::TS;

use crate::turn_input::CyberAccessProgram;

#[derive(Debug, Serialize, Clone, PartialEq, Eq, TS, JsonSchema)]
pub struct ModelAccessPrograms {
    /// Accepted explicit selections. An empty list is distinct from missing metadata.
    pub cyber: Vec<CyberAccessProgram>,
    /// Server-resolved Daybreak availability for this caller and model.
    #[serde(default)]
    pub daybreak_availability: DaybreakAvailability,
    /// The provider advertised choices this client cannot represent. Only the
    /// original catalog can establish completeness, never a serialized copy.
    #[serde(skip)]
    #[schemars(skip)]
    #[ts(skip)]
    pub has_unknown_cyber_programs: bool,
}

/// Server-resolved Daybreak availability for this caller and model.
#[derive(Debug, Default, Serialize, Deserialize, Clone, Copy, PartialEq, Eq, TS, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum DaybreakAvailability {
    Available,
    EnrollmentRequired,
    UnavailableForModel,
    #[default]
    #[serde(other)]
    Default,
}

/// Saved preference to resolve against the selected model's advertised programs.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SavedDaybreakChoice {
    Unset,
    On,
    Off,
}

impl From<Option<bool>> for SavedDaybreakChoice {
    fn from(enabled: Option<bool>) -> Self {
        match enabled {
            Some(true) => Self::On,
            Some(false) => Self::Off,
            None => Self::Unset,
        }
    }
}

impl ModelAccessPrograms {
    /// Whether the model offers Daybreak without a Standard alternative.
    pub fn requires_daybreak(&self) -> bool {
        self.standard().is_none() && self.daybreak().is_some()
    }

    /// Select only an advertised program for explicit saved intent. Unset and
    /// unsupported choices remain omitted, including On without Daybreak support.
    pub fn select_saved(&self, choice: SavedDaybreakChoice) -> Option<CyberAccessProgram> {
        match choice {
            SavedDaybreakChoice::On => self.daybreak(),
            SavedDaybreakChoice::Off => self.standard(),
            SavedDaybreakChoice::Unset => None,
        }
    }

    /// Select the preferred Daybreak treatment advertised for this model.
    pub fn daybreak(&self) -> Option<CyberAccessProgram> {
        [
            CyberAccessProgram::DaybreakBlue,
            CyberAccessProgram::DaybreakRed,
        ]
        .into_iter()
        .find(|program| self.cyber.contains(program))
    }

    /// Select the standard treatment when it is advertised.
    pub fn standard(&self) -> Option<CyberAccessProgram> {
        self.cyber
            .contains(&CyberAccessProgram::Standard)
            .then_some(CyberAccessProgram::Standard)
    }
}

impl<'de> Deserialize<'de> for ModelAccessPrograms {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        #[derive(Deserialize)]
        struct AdvertisedPrograms {
            cyber: Vec<String>,
            #[serde(default)]
            daybreak_availability: DaybreakAvailability,
        }

        // Keep known explicit choices even when the catalog adds a new program.
        let advertised = AdvertisedPrograms::deserialize(deserializer)?;
        let count = advertised.cyber.len();
        let cyber: Vec<_> = advertised
            .cyber
            .into_iter()
            .filter_map(|program| serde_json::from_value(serde_json::Value::String(program)).ok())
            .collect();
        Ok(Self {
            has_unknown_cyber_programs: cyber.len() != count,
            cyber,
            daybreak_availability: advertised.daybreak_availability,
        })
    }
}

#[cfg(test)]
#[path = "access_programs_tests.rs"]
mod tests;
