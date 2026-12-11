#![cfg(test)]

use super::claim;
use super::read;
use codex_network_proxy::PROXY_ATTRIBUTION_TOKEN_ENV_KEY;
use pretty_assertions::assert_eq;
use rustix::fs::MemfdFlags;
use rustix::fs::SealFlags;
use std::collections::HashMap;
use std::fs::File;
use std::io::Write as _;
use std::os::fd::IntoRawFd as _;

#[test]
fn rejects_mutable_and_reserved_environments_and_reads_from_offset_zero()
-> Result<(), Box<dyn std::error::Error>> {
    let flags = MemfdFlags::CLOEXEC | MemfdFlags::ALLOW_SEALING;
    let unsealed = rustix::fs::memfd_create("unsealed", flags)?;
    assert!(claim(unsealed.into_raw_fd()).is_err());
    for (key, accepted) in [
        ("LD_PRELOAD", true),
        (PROXY_ATTRIBUTION_TOKEN_ENV_KEY, false),
    ] {
        let mut file = File::from(rustix::fs::memfd_create("sealed", flags)?);
        let variables = HashMap::from([(key.to_owned(), "synthetic".to_owned())]);
        file.write_all(&serde_json::to_vec(&variables)?)?;
        rustix::fs::fcntl_add_seals(
            &file,
            SealFlags::SEAL | SealFlags::WRITE | SealFlags::SHRINK | SealFlags::GROW,
        )?;
        let result = read(claim(file.into_raw_fd())?);
        if accepted {
            assert_eq!(result?, variables);
        } else {
            assert!(result.is_err());
        }
    }
    Ok(())
}
