//! Scrub exec-time environment values before unsetting them on Linux.
//! Only use this during single-threaded startup, before any helper can inherit them.

use std::ffi::CStr;
use std::ffi::c_char;

// Walk libc's environment directly so duplicate entries are scrubbed too.
unsafe extern "C" {
    static mut environ: *mut *mut c_char;
}

/// Linux procfs reads the original environment strings, even after unsetenv.
/// Overwrite matching values in place before removing their environment entries.
/// Making the CLI non-dumpable would also prevent the terminal from validating
/// its executable and working directory.
///
/// # Safety
/// Call during single-threaded startup, while the named entries still point to
/// the writable strings supplied by execve and no other code can read them.
pub(super) unsafe fn scrub_value(key: &str) {
    // SAFETY: the environment is stable by the caller's startup invariant.
    let mut slot = unsafe { environ };
    if slot.is_null() {
        return;
    }
    loop {
        // SAFETY: environ is a null-terminated vector of C string pointers.
        let entry = unsafe { slot.read() };
        if entry.is_null() {
            break;
        }
        // SAFETY: entry is a non-null environment C string. The shared borrow
        // ends before overwriting bytes through the raw pointer.
        let value_len = unsafe { CStr::from_ptr(entry) }
            .to_bytes()
            .strip_prefix(key.as_bytes())
            .and_then(|suffix| suffix.strip_prefix(b"="))
            .map(<[u8]>::len);
        if let Some(value_len) = value_len {
            for offset in 0..value_len {
                // SAFETY: this byte is in the matching value's writable storage.
                // Preserve NUL delimiters and make the stores observable to procfs.
                unsafe {
                    entry
                        .cast::<u8>()
                        .add(key.len() + 1 + offset)
                        .write_volatile(b'*')
                };
            }
        }
        // SAFETY: a non-null entry is followed by another slot or the terminator.
        slot = unsafe { slot.add(1) };
    }
}
