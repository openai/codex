//! Coalesce overlapping Rustls root reads. Later callers always reload.
//! macOS pools separately compare platform trust before reusing a connection.

use std::sync::Arc;
use std::sync::Mutex;
use std::sync::OnceLock;
use std::sync::Weak;

use rustls::RootCertStore;

/// Serialized macOS trust settings. Each domain is compared separately on reuse.
#[cfg(target_os = "macos")]
#[derive(PartialEq, Eq)]
pub(crate) struct PlatformTrust {
    user: Box<[u8]>,
    admin: Box<[u8]>,
    system: Box<[u8]>,
}

#[cfg(target_os = "macos")]
pub(crate) fn platform_trust() -> Option<PlatformTrust> {
    // SecTrustSettingsDomain values from Security.framework.
    const USER: u32 = 0;
    const ADMIN: u32 = 1;
    const SYSTEM: u32 = 2;

    Some(PlatformTrust {
        user: trust_settings(USER)?,
        admin: trust_settings(ADMIN)?,
        system: trust_settings(SYSTEM)?,
    })
}

#[cfg(target_os = "macos")]
fn trust_settings(domain: u32) -> Option<Box<[u8]>> {
    use system_configuration::core_foundation::base::TCFType;
    use system_configuration::core_foundation::data::CFData;
    use system_configuration::core_foundation::data::CFDataRef;

    #[link(name = "Security", kind = "framework")]
    unsafe extern "C" {
        fn SecTrustSettingsCreateExternalRepresentation(domain: u32, data: *mut CFDataRef) -> i32;
    }
    let mut data = std::ptr::null();
    // SAFETY: A successful call returns retained CFData, released by the wrapper.
    let status = unsafe { SecTrustSettingsCreateExternalRepresentation(domain, &mut data) };
    match status {
        0 if !data.is_null() => {
            let data = unsafe { CFData::wrap_under_create_rule(data) };
            Some(data.bytes().into())
        }
        -25263 => Some(Box::default()), // errSecNoTrustSettings
        _ => None,
    }
}

#[derive(Default)]
struct NativeRootsLoader {
    in_flight: Mutex<Weak<OnceLock<Arc<RootCertStore>>>>,
}

impl NativeRootsLoader {
    fn load(&self, load: impl FnOnce() -> RootCertStore) -> Arc<RootCertStore> {
        let pending = {
            let mut in_flight = self
                .in_flight
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            match in_flight
                .upgrade()
                .filter(|pending| pending.get().is_none())
            {
                Some(pending) => pending,
                None => {
                    let pending = Arc::new(OnceLock::new());
                    *in_flight = Arc::downgrade(&pending);
                    pending
                }
            }
        };
        Arc::clone(pending.get_or_init(|| Arc::new(load())))
    }
}

pub(crate) fn load() -> Arc<RootCertStore> {
    // rustls-native-certs treats these as overrides of the platform store.
    // Preserve fresh file reads even when several callers construct clients together.
    if std::env::var_os("SSL_CERT_FILE").is_some() || std::env::var_os("SSL_CERT_DIR").is_some() {
        return Arc::new(load_roots());
    }
    static LOADER: NativeRootsLoader = NativeRootsLoader {
        in_flight: Mutex::new(Weak::new()),
    };
    LOADER.load(load_roots)
}

fn load_roots() -> RootCertStore {
    let rustls_native_certs::CertificateResult { certs, errors, .. } =
        rustls_native_certs::load_native_certs();
    if !errors.is_empty() {
        tracing::warn!(
            native_root_error_count = errors.len(),
            "encountered errors while loading native root certificates"
        );
    }
    let mut roots = RootCertStore::empty();
    let _ = roots.add_parsable_certificates(certs);
    roots
}

#[cfg(test)]
#[path = "native_roots_tests.rs"]
mod tests;
