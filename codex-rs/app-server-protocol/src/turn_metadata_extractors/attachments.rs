//! Emits supplied sources from an opening prompt or individual inputs from a steer.

use super::Records;
use crate::ImageReference;
use crate::ThreadTurnMetadataAttachment;
use crate::ThreadTurnMetadataRecord;
use crate::ThreadTurnMetadataSteer;
use crate::UserInput;
use codex_utils_path_uri::LegacyAppPathString;

pub(super) fn collect(
    content: Vec<UserInput>,
    mut client_id: Option<String>,
    in_summary: bool,
    records: &mut Records,
) -> Option<()> {
    for (index, input) in content.into_iter().enumerate() {
        let content_index = index.try_into().ok()?;
        let record = match input {
            UserInput::Audio { .. } | UserInput::LocalAudio { .. } => return None,
            UserInput::LocalImage { path, .. } if in_summary => {
                ThreadTurnMetadataRecord::Attachment(ThreadTurnMetadataAttachment {
                    path: LegacyAppPathString::from_path(&path),
                })
            }
            _ if in_summary => continue,
            UserInput::Image {
                image: ImageReference::Inline { url },
                detail,
            } if codex_rollout::is_rollout_image_reference(url.as_bytes())
                || url
                    .get(.."data:".len())
                    .is_some_and(|prefix| prefix.eq_ignore_ascii_case("data:")) =>
            {
                ThreadTurnMetadataRecord::SteerInlineImage {
                    image_ref: None,
                    detail,
                    content_index,
                    client_id: client_id.take(),
                }
            }
            input => ThreadTurnMetadataRecord::Steer(ThreadTurnMetadataSteer {
                content_index,
                client_id: client_id.take(),
                input,
            }),
        };
        records.push(record);
    }
    Some(())
}

#[cfg(test)]
#[path = "attachments_tests.rs"]
mod tests;
