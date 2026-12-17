//! macOS Security and LocalAuthentication integration.

use crate::UserVerificationError;
use crate::UserVerificationKeyInfo;
use crate::UserVerificationStatus;
use crate::UserVerificationUnavailableReason;

#[cfg(target_os = "macos")]
mod enrollment_diagnostics;
mod error;
#[cfg(target_os = "macos")]
mod key_protection;
#[cfg(target_os = "macos")]
mod provider;

#[cfg(target_os = "macos")]
pub(crate) use provider::NativeProvider;
#[cfg(target_os = "macos")]
pub(crate) use provider::device_supported;

fn verification_status(
    credential: Option<UserVerificationKeyInfo>,
    readiness: Result<(), UserVerificationError>,
) -> Result<UserVerificationStatus, UserVerificationError> {
    // A missing key calls for enrollment only if biometrics are usable.
    let (unavailable_reason, unavailable_message) = match readiness {
        Ok(()) if credential.is_none() => (
            Some(UserVerificationUnavailableReason::CredentialMissing),
            Some("no user-verification credential has been created".to_string()),
        ),
        Ok(()) => (None, None),
        Err(UserVerificationError::Unavailable { reason, message }) => {
            (Some(reason), Some(message))
        }
        Err(error) => return Err(error),
    };
    Ok(UserVerificationStatus {
        credential,
        unavailable_reason,
        unavailable_message,
    })
}

#[cfg(test)]
#[path = "platform_macos/status_tests.rs"]
mod status_tests;
