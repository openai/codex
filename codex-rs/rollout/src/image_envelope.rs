//! Persist references only on the JSONL envelope. Resolve pointers against the typed image
//! visitor, never by assigning an untrusted pointer into arbitrary JSON or model text.

use super::IMAGE_REFERENCE_PREFIX;
use super::ImageRepresentation;
use super::rollout_images;
use super::valid_digest;
use crate::RolloutItem;
use crate::RolloutLine;
use serde::Deserialize;
use serde::Serialize;
use serde_json::Value;
use std::collections::HashMap;
use std::fmt::Write as _;
use std::sync::Arc;
use uuid::Uuid;

// A 120x24 PNG reading "Image unavailable". It is also a valid model input.
const UNAVAILABLE_DATA_URL: &str = "data:image/png;base64,iVBORw0KGgoAAAANSUhEUgAAAHgAAAAYAQAAAAAZ6wQlAAAAiElEQVR42r2QKw7CQBiEv/2rScDVsSeAHoEbcBdM7QbB4zYcoQ5biaxAYBqWYEjIMojyPACMmsk3YjJOfMn4d749nJrYfHL37K/3K18Ox9s0SwGD0eVYMw1RPU0wIMczXxYZHWdHJIXNlazCgD4xOrxBlw+DwmtRt+dTBZJU6iUDyN/73I//uQNz3zV8D3vRdAAAAABJRU5ErkJggg==";

#[derive(Serialize, Deserialize)]
pub(super) struct Image<'a> {
    #[serde(default, skip_serializing_if = "str::is_empty")]
    pub(super) pointer: &'a str,
    pub(super) digest: &'a str,
    pub(super) prefix: &'a str,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) dimensions: Option<[u32; 2]>,
}

impl ImageRepresentation {
    fn fallback(self) -> &'static str {
        match self {
            Self::Base64 => &UNAVAILABLE_DATA_URL["data:image/png;base64,".len()..],
            Self::DataUrl | Self::ReplaySource => UNAVAILABLE_DATA_URL,
        }
    }
}

impl<'a> Image<'a> {
    // SQLite and the in-memory projection share the envelope metadata, without a path.
    pub(super) fn token(&self) -> serde_json::Result<Arc<str>> {
        let json = serde_json::to_string(&Image {
            pointer: "",
            ..*self
        })?;
        Ok(format!("{IMAGE_REFERENCE_PREFIX}{json}").into())
    }

    pub(super) fn parse(
        value: &'a str,
        kind: ImageRepresentation,
    ) -> std::io::Result<Option<Self>> {
        let Some(json) = value.strip_prefix(IMAGE_REFERENCE_PREFIX) else {
            return Ok(None);
        };
        let image: Self = serde_json::from_str(json)?;
        if !valid_digest(image.digest) || !kind.accepts(image.prefix) {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                "invalid rollout image reference",
            ));
        }
        Ok(Some(image))
    }
}

/// A fresh key binds each JSON pointer to one typed slot. Text and tool arguments
/// cannot supply their own keys. Neither keys nor traversal order go on disk.
fn mark_slots(item: &mut RolloutItem) -> HashMap<Uuid, (ImageRepresentation, Arc<str>)> {
    let mut slots = HashMap::new();
    for field in rollout_images([item]) {
        let kind = field.representation;
        if field.is_reference() || field.value.as_ref() == kind.fallback() {
            let key = Uuid::new_v4();
            let original = std::mem::replace(field.value, key.to_string().into());
            slots.insert(key, (kind, original));
        }
    }
    slots
}

/// Serialize a rollout record for disk. Older readers see ordinary inline images.
pub fn encode_rollout_line(line: &RolloutLine) -> serde_json::Result<String> {
    encode(line.clone())
}

pub(crate) fn encode(mut scratch: RolloutLine) -> serde_json::Result<String> {
    let slots = mark_slots(&mut scratch.item);
    let mut value = serde_json::to_value(scratch)?;
    let mut images = Vec::new();
    visit(&mut value, &mut String::new(), &mut |pointer, text| {
        let Some((kind, original)) = Uuid::try_parse(text).ok().and_then(|key| slots.get(&key))
        else {
            return;
        };
        let Ok(Some(image)) = Image::parse(original, *kind) else {
            *text = original.to_string();
            return;
        };
        images.push(serde_json::to_value(Image { pointer, ..image }));
        *text = kind.fallback().to_string();
    });
    if !images.is_empty() {
        value["images"] = Value::Array(images.into_iter().collect::<Result<_, _>>()?);
    }
    serde_json::to_string(&value)
}

fn visit(value: &mut Value, path: &mut String, callback: &mut impl FnMut(&str, &mut String)) {
    let len = path.len();
    match value {
        Value::String(text) => callback(path, text),
        Value::Object(fields) => {
            for (key, child) in fields {
                path.push('/');
                path.push_str(&key.replace('~', "~0").replace('/', "~1"));
                visit(child, path, callback);
                path.truncate(len);
            }
        }
        Value::Array(children) => {
            for (index, child) in children.iter_mut().enumerate() {
                let _ = write!(path, "/{index}");
                visit(child, path, callback);
                path.truncate(len);
            }
        }
        Value::Null | Value::Bool(_) | Value::Number(_) => {}
    }
}

pub(crate) fn discard_untrusted_references(items: &mut [RolloutItem]) {
    // Never interpret a caller-supplied payload as a lookup, even in a mixed record.
    for field in rollout_images(items) {
        if field.is_reference() {
            *field.value = field.representation.fallback().into();
        }
    }
}

pub(crate) fn decode(item: &mut RolloutItem, images: Option<Value>) -> serde_json::Result<()> {
    discard_untrusted_references(std::slice::from_mut(item));
    let Some(Value::Array(entries)) = images else {
        return Ok(());
    };
    let mut slots = mark_slots(item);
    if slots.is_empty() {
        return Ok(());
    }
    let tagged = serde_json::to_value(&*item)?;
    for entry in entries {
        if let Ok(image) = Image::deserialize(&entry)
            && let Some(key) = tagged.pointer(image.pointer).and_then(Value::as_str)
            && let Ok(key) = Uuid::try_parse(key)
            && let Some((kind, value)) = slots.get_mut(&key)
            && valid_digest(image.digest)
            && kind.accepts(image.prefix)
        {
            *value = image.token()?;
        }
    }
    for field in rollout_images([item]) {
        if let Ok(key) = Uuid::try_parse(field.value)
            && let Some((_, value)) = slots.remove(&key)
        {
            *field.value = value;
        }
    }
    Ok(())
}
