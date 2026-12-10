//! HTTPS credentials issued from files for a single execution. Revocation clears the
//! live table consulted by each request, including requests on established connections.

use super::destination::CredentialDestination;
use super::file::CredentialFileExtraction;
use super::file::mask_credential_file;
use crate::authorization_path::is_safe_for_authorization;
use crate::policy::normalize_host;
use anyhow::Context as _;
use anyhow::Result;
use anyhow::ensure;
use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use rama_http::HeaderMap;
use rama_http::HeaderValue;
use rama_http::Uri;
use rama_http::header::AUTHORIZATION;
use std::collections::HashMap;
use std::sync::RwLock;
use url::Url;

struct RegisteredFile {
    routes: Vec<CredentialDestination>,
    credentials: HashMap<String, String>,
}

pub(crate) struct ExecutionFileCredentials {
    files: RwLock<Option<Vec<RegisteredFile>>>,
}

impl Default for ExecutionFileCredentials {
    fn default() -> Self {
        Self {
            files: RwLock::new(Some(Vec::new())),
        }
    }
}

impl ExecutionFileCredentials {
    pub(crate) fn prepare(
        &self,
        contents: &[u8],
        extraction: CredentialFileExtraction<'_>,
        https_routes: &[String],
        allow_local_binding: bool,
    ) -> Result<Option<Vec<u8>>> {
        ensure!(https_routes.len() <= 64, "too many credential file routes");
        ensure!(
            https_routes
                .iter()
                .fold(0usize, |bytes, route| bytes.saturating_add(route.len()))
                <= 16 * 1024,
            "credential file routes exceed size limit"
        );
        let routes = https_routes
            .iter()
            .map(|url| CredentialDestination::parse_file_route(url))
            .collect::<Result<Vec<_>>>()?;
        ensure!(
            !allow_local_binding
                || !routes
                    .iter()
                    .any(CredentialDestination::bypasses_proxy_with_local_binding),
            "credential file destination bypasses the proxy"
        );
        let mut credentials = HashMap::new();
        let masked = mask_credential_file(contents, extraction, |real, placeholder| {
            credentials.insert(placeholder.to_owned(), real.to_owned());
        })?;
        let mut files = self
            .files
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let files = files.as_mut().context("credential file scope has ended")?;
        if masked.is_some() && !routes.is_empty() {
            ensure!(
                files.len() < 64,
                "too many credential files for this command"
            );
            ensure!(
                !files.iter().any(|file| credentials
                    .keys()
                    .any(|key| file.credentials.contains_key(key))),
                "duplicate credential file placeholder"
            );
            files.push(RegisteredFile {
                routes,
                credentials,
            });
        }
        Ok(masked)
    }

    pub(crate) fn revoke(&self) {
        *self
            .files
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = None;
    }

    pub(crate) fn requires_tls(&self, host: &str, port: u16) -> bool {
        self.files
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .as_ref()
            .is_some_and(|files| {
                files.iter().any(|file| {
                    file.routes
                        .iter()
                        .any(|route| route.requires_mitm(host, port))
                })
            })
    }

    pub(crate) fn selected_authorization(
        &self,
        destination: &str,
        headers: &HeaderMap,
    ) -> Option<HeaderValue> {
        let files = self
            .files
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let files = files.as_ref()?;
        if files.is_empty() {
            return None;
        }
        let values = headers.get_all(AUTHORIZATION);
        let mut authorization = values.iter();
        let original = authorization.next()?;
        if authorization.next().is_some() {
            return None;
        }
        let (scheme, value) = original.to_str().ok()?.split_once(' ')?;
        let value = value.trim_start_matches(' ');
        let uri = destination.parse::<Uri>().ok()?;
        let request = Url::parse(destination).ok()?;
        if request.scheme() != "https"
            || uri.path() != request.path()
            || !is_safe_for_authorization(uri.path())
        {
            return None;
        }
        let host = normalize_host(request.host_str()?);
        let lookup = |field: &[u8]| {
            let placeholder = std::str::from_utf8(field).ok()?;
            files.iter().find_map(|file| {
                let real = file.credentials.get(placeholder)?;
                file.routes
                    .iter()
                    .any(|route| route.matches_request(&host, Some(&request)))
                    .then_some(real.as_str())
            })
        };
        let replacement = if scheme.eq_ignore_ascii_case("bearer") {
            let real = lookup(value.as_bytes())?;
            // RFC 6750 accepts padding only after at least one b64token alphabet byte.
            let token = real.trim_end_matches('=');
            if token.is_empty()
                || !token
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b"-._~+/".contains(&b))
            {
                return None;
            }
            format!("Bearer {real}")
        } else if scheme.eq_ignore_ascii_case("basic") {
            let decoded = STANDARD.decode(value).ok()?;
            let split = decoded.iter().position(|b| *b == b':')?;
            let (user, password) = (&decoded[..split], &decoded[split + 1..]);
            let (real_user, real_password) = (lookup(user), lookup(password));
            if (real_user.is_none() && real_password.is_none())
                || real_user.is_some_and(|s| s.contains(':') || s.chars().any(char::is_control))
                || real_password.is_some_and(|s| s.chars().any(char::is_control))
            {
                return None;
            }
            let user = real_user.map_or(user, str::as_bytes);
            let password = real_password.map_or(password, str::as_bytes);
            let fields = [user, b":", password].concat();
            if fields.iter().any(u8::is_ascii_control) {
                return None;
            }
            format!("Basic {}", STANDARD.encode(fields))
        } else {
            return None;
        };
        let mut replacement = HeaderValue::from_str(&replacement).ok()?;
        replacement.set_sensitive(true);
        Some(replacement)
    }
}
