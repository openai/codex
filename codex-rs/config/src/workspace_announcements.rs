//! Managed workspace announcements keep file order and have distinct stable IDs.

use serde::Deserialize;
use serde::Deserializer;
use serde::de::Error as _;
use serde::de::MapAccess;
use serde::de::Visitor;
use serde::de::value::MapAccessDeserializer;
use std::collections::HashSet;
use std::fmt;

const MAX_MESSAGE_CHARS: usize = 500;
const MAX_LABEL_CHARS: usize = 100;

#[derive(Clone, Debug, Deserialize, PartialEq, Eq)]
#[serde(remote = "Self")]
pub struct WorkspaceAnnouncementToml {
    pub id: String,
    pub message: String,
    pub title: Option<String>,
    pub button_label: Option<String>,
}

impl<'de> Deserialize<'de> for WorkspaceAnnouncementToml {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        // Require named fields while keeping ignored keys visible to serde_ignored.
        struct AnnouncementVisitor;

        impl<'de> Visitor<'de> for AnnouncementVisitor {
            type Value = WorkspaceAnnouncementToml;

            fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
                formatter.write_str("a workspace announcement table with id and message")
            }

            fn visit_map<M: MapAccess<'de>>(self, map: M) -> Result<Self::Value, M::Error> {
                WorkspaceAnnouncementToml::deserialize(MapAccessDeserializer::new(map))
            }
        }

        deserializer.deserialize_map(AnnouncementVisitor)
    }
}

pub(crate) fn deserialize<'de, D>(
    deserializer: D,
) -> Result<Option<Vec<WorkspaceAnnouncementToml>>, D::Error>
where
    D: Deserializer<'de>,
{
    let announcements = Vec::<WorkspaceAnnouncementToml>::deserialize(deserializer)?;
    let mut ids = HashSet::new();
    for (index, announcement) in announcements.iter().enumerate() {
        if announcement.id.trim().is_empty() || !ids.insert(&announcement.id) {
            return Err(D::Error::custom(format!(
                "workspace_announcements[{index}].id must be nonblank and unique"
            )));
        }
        for (field, text, max_chars) in [
            (
                "message",
                Some(announcement.message.as_str()),
                MAX_MESSAGE_CHARS,
            ),
            ("title", announcement.title.as_deref(), MAX_LABEL_CHARS),
            (
                "button_label",
                announcement.button_label.as_deref(),
                MAX_LABEL_CHARS,
            ),
        ] {
            if text.is_some_and(|text| text.trim().is_empty() || text.chars().count() > max_chars) {
                return Err(D::Error::custom(format!(
                    "workspace_announcements[{index}].{field} must be nonblank and at most {max_chars} characters"
                )));
            }
        }
    }
    Ok(Some(announcements))
}
