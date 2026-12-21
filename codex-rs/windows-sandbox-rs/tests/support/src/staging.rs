//! Installs shared test helpers while the caller holds the machine's account test lock.

use std::fs;
use std::fs::File;
use std::io;
use std::io::Read;
use std::io::Seek;
use std::path::Path;

pub(super) fn stage_if_changed(source: &Path, destination: &Path) -> io::Result<()> {
    // Setup spawns a read-ACL helper from its own executable without waiting for it.
    // Even after a test releases the account lock that image can still be mapped,
    // so a subsequent test must not open the same helper for writing.
    let mut source_file = File::open(source)?;
    match File::open(destination) {
        Ok(mut installed) if installed.metadata()?.len() == source_file.metadata()?.len() => {
            let mut expected = [0; 8192];
            let mut actual = [0; 8192];
            loop {
                let n = source_file.read(&mut expected)?;
                if n == 0 {
                    return Ok(());
                }
                installed.read_exact(&mut actual[..n])?;
                if actual[..n] != expected[..n] {
                    break;
                }
            }
        }
        Ok(_) => {}
        Err(err) if err.kind() == io::ErrorKind::NotFound => {}
        Err(err) => return Err(err),
    }

    // Publish complete bytes only. If an older build is still mapped and replacement
    // fails, report that error instead of silently exercising the wrong sandbox.
    let pending = destination.with_extension("staging");
    match fs::remove_file(&pending) {
        Ok(()) => {}
        Err(err) if err.kind() == io::ErrorKind::NotFound => {}
        Err(err) => return Err(err),
    }
    source_file.rewind()?;
    let mut output = File::create_new(&pending)?;
    let copied = io::copy(&mut source_file, &mut output);
    drop(output);
    let result = copied.and_then(|_| fs::rename(&pending, destination));
    if result.is_err() {
        let _ = fs::remove_file(&pending);
    }
    result
}
