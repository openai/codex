//! Preserve local storage stages in anyhow contexts without parsing diagnostic text.

use std::borrow::Cow;
use std::fmt;

#[derive(Debug)]
pub(super) struct LocalContext {
    stage: &'static str,
    message: Cow<'static, str>,
}

impl fmt::Display for LocalContext {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.message)
    }
}

pub(super) fn at(stage: &'static str, message: impl Into<Cow<'static, str>>) -> LocalContext {
    LocalContext {
        stage,
        message: message.into(),
    }
}

/// Return only fixed labels. The diagnostic context itself can contain a path or account.
pub fn local_failure(error: &anyhow::Error) -> Option<(&'static str, Option<&'static str>)> {
    let stage = error.downcast_ref::<LocalContext>()?.stage;
    let reason = match error.downcast_ref::<age::DecryptError>() {
        Some(age::DecryptError::DecryptionFailed) => Some("decryption_failed"),
        Some(age::DecryptError::InvalidHeader | age::DecryptError::InvalidMac) => {
            Some("invalid_ciphertext")
        }
        Some(age::DecryptError::KeyDecryptionFailed | age::DecryptError::NoMatchingKeys) => {
            Some("key_decryption_failed")
        }
        Some(age::DecryptError::ExcessiveWork { .. }) => Some("excessive_work"),
        Some(age::DecryptError::UnknownFormat) => Some("unknown_format"),
        _ => None,
    };
    Some((stage, reason))
}
