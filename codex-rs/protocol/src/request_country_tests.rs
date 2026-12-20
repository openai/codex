#![cfg(test)]

use super::*;
use pretty_assertions::assert_eq;

#[test]
fn request_country_preserves_tor_marker() {
    let country = RequestCountry::from_iso_code(" t1 ").unwrap();
    assert_eq!(serde_json::to_value(country).unwrap(), "T1");
}

#[test]
fn request_country_rejects_malformed_values() {
    for malformed in ["", "D", "USA", "D1", "T2", "DÉ", "D E", "DE\nX"] {
        assert_eq!(
            RequestCountry::from_iso_code(malformed),
            Err(InvalidRequestCountry),
        );
    }
}
