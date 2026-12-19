//! Identifies which cached ETag can be compared with an inference response.

/// The response identifies either the whole catalog or the exact model used for inference.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum EtagHint {
    Catalog(String),
    Model { slug: String, etag: String },
}
