#![cfg(test)]

use super::error::classify;
use super::verification_status;
use crate::UserVerificationKeyInfo;
use crate::UserVerificationStatus;
use crate::UserVerificationUnavailableReason;
use pretty_assertions::assert_eq;

#[test]
fn unavailable_biometrics_take_precedence_over_enrollment() {
    let key = UserVerificationKeyInfo {
        credential_id: "existing".into(),
        algorithm: "ES256".into(),
        public_key: "public".into(),
    };
    for credential in [None, Some(key)] {
        let unavailable = classify("com.apple.LocalAuthentication", /*code*/ -6);
        assert_eq!(
            verification_status(credential.clone(), Err(unavailable)),
            Ok(UserVerificationStatus {
                credential,
                unavailable_reason: Some(UserVerificationUnavailableReason::BiometricsUnavailable),
                unavailable_message: Some(
                    "biometric authentication is not available right now".to_string()
                ),
            })
        );
    }
}

#[test]
fn ready_biometrics_allow_first_time_enrollment() {
    assert_eq!(
        verification_status(/*credential*/ None, Ok(())),
        Ok(UserVerificationStatus {
            credential: None,
            unavailable_reason: Some(UserVerificationUnavailableReason::CredentialMissing),
            unavailable_message: Some(
                "no user-verification credential has been created".to_string()
            ),
        })
    );
}

#[test]
fn failed_and_cancelled_checks_are_not_unavailable() {
    for code in [-1, -2] {
        let error = classify("com.apple.LocalAuthentication", code);
        assert_eq!(
            verification_status(/*credential*/ None, Err(error.clone())),
            Err(error)
        );
    }
}
