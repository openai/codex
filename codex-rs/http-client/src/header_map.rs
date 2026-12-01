//! Typed access to Codex response headers. Text accessors borrow the first
//! value for a name and treat unreadable values and empty IDs as absent.

use std::fmt;

use http::HeaderMap;

/// Owns a complete HTTP header map. Library responses can lend the same
/// typed view without copying header values.
#[derive(Clone, Default, ref_cast::RefCast)]
#[repr(transparent)]
pub struct CodexHeaderMap(HeaderMap);

impl From<HeaderMap> for CodexHeaderMap {
    fn from(headers: HeaderMap) -> Self {
        Self(headers)
    }
}

// tracing needs field names at the span call site. Generate the declaration
// and the lookup table together so a recorded field can't silently go missing.
macro_rules! request_ids {
    ($d:tt; $($field:ident => $header:literal),+ $(,)?) => {
        const REQUEST_IDS: &[(&str, &str)] = &[$((stringify!($field), $header)),+];

        impl CodexHeaderMap {
            $(pub fn $field(&self) -> Option<&str> {
                request_id_value(self.0.get($header)?)
            })+
        }

        /// Create a tracing span with empty fields for [`RequestIdSummary::record_on`].
        #[macro_export]
        macro_rules! span_with_request_ids {
            ($level:expr, $name:expr, $d($d fields:tt)*) => {
                ::tracing::span!($level, $name, $($field = ::tracing::field::Empty,)+ $d($d fields)*)
            };
        }
    };
}

request_ids! { $;
    request_id => "x-request-id",
    oai_request_id => "x-oai-request-id",
    openai_request_id => "x-openai-request-id",
    ms_request_id => "x-ms-request-id",
    cf_ray => "cf-ray",
}

impl CodexHeaderMap {
    pub fn from_http(headers: &HeaderMap) -> &Self {
        ref_cast::RefCast::ref_cast(headers)
    }

    pub fn into_http(self) -> HeaderMap {
        self.0
    }

    fn text(&self, name: &str) -> Option<&str> {
        self.0.get(name)?.to_str().ok()
    }

    pub fn authorization_error(&self) -> Option<&str> {
        self.text("x-openai-authorization-error")
    }

    pub fn encoded_error_json(&self) -> Option<&str> {
        self.text("x-error-json")
    }

    pub fn active_limit(&self) -> Option<&str> {
        self.text("x-codex-active-limit")
    }

    /// Identifies the nested image generation request.
    pub fn imagegen_request_id(&self) -> Option<&str> {
        request_id_value(self.0.get("x-codex-imagegen-request-id")?)
    }

    pub fn preferred_request_id(&self) -> Option<&str> {
        self.request_id()
            .or_else(|| self.oai_request_id())
            .or_else(|| self.openai_request_id())
            .or_else(|| self.ms_request_id())
    }

    pub fn request_id_summary(&self) -> RequestIdSummary<'_> {
        RequestIdSummary(&self.0)
    }

    /// Retain all occurrences for callers forwarding the original ID headers.
    pub fn copy_request_id_headers(&self) -> Self {
        let mut headers = HeaderMap::new();
        for &(_, name) in REQUEST_IDS {
            for value in self.0.get_all(name) {
                headers.append(name, value.clone());
            }
        }
        Self(headers)
    }
}

fn request_id_value(value: &http::HeaderValue) -> Option<&str> {
    value.to_str().ok().filter(|id| !id.is_empty())
}

/// The readable, non-sensitive correlation IDs on one response.
pub struct RequestIdSummary<'a>(&'a HeaderMap);

impl RequestIdSummary<'_> {
    fn entries(&self) -> impl Iterator<Item = (&'static str, &'static str, &str)> {
        REQUEST_IDS.iter().filter_map(|&(field, name)| {
            let value = self.0.get(name).filter(|v| !v.is_sensitive())?;
            Some((field, name, request_id_value(value)?))
        })
    }

    /// Record each present ID on a span created with [`span_with_request_ids!`].
    pub fn record_on(&self, span: &tracing::Span) {
        for (field, _, value) in self.entries() {
            span.record(field, value);
        }
    }
}

impl fmt::Display for RequestIdSummary<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let mut entries = self.entries();
        let Some((_, name, value)) = entries.next() else {
            return f.write_str("none");
        };
        write!(f, "{name}: {value}")?;
        for (_, name, value) in entries {
            write!(f, ", {name}: {value}")?;
        }
        Ok(())
    }
}

impl fmt::Debug for RequestIdSummary<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_map()
            .entries(self.entries().map(|(_, name, value)| (name, value)))
            .finish()
    }
}

#[cfg(test)]
#[path = "header_map_tests.rs"]
mod tests;
