//! Recover the ID of one rejected MCP response without retaining its payload.
//! Only the outer JSON-RPC object is decoded, and only after the line ends.

use std::io;

use memchr::memchr2;
use rmcp::model::ErrorData;
use rmcp::model::JsonRpcError;
use rmcp::model::JsonRpcVersion2_0;
use rmcp::model::RequestId;
use serde::Deserialize;
use serde_json::Map;
use serde_json::Value;

use super::MAX_MCP_STDOUT_LINE_BYTES;

// Bound the bytes scanned, including the buffered prefix. Request timeouts
// belong to callers, not the shared stdout reader.
const MAX_RECOVERABLE_BYTES: usize = 128 * 1024 * 1024;
const MAX_ENVELOPE_BYTES: usize = 8192;
const MAX_DEPTH: usize = 128;

pub(super) struct OversizedReply {
    remaining: usize,
    envelope: Vec<u8>,
    closers: Vec<u8>,
    quoted: bool,
    escaped: bool,
}

impl OversizedReply {
    pub(super) fn new(prefix: &[u8]) -> io::Result<Self> {
        let mut reply = Self {
            remaining: MAX_RECOVERABLE_BYTES,
            envelope: Vec::new(),
            closers: Vec::new(),
            quoted: false,
            escaped: false,
        };
        reply.push(prefix)?;
        Ok(reply)
    }

    /// Keep top-level fields, collapsing nested objects and arrays to their
    /// delimiters. A response can put its ID after a multi-megabyte result.
    pub(super) fn push(&mut self, mut bytes: &[u8]) -> io::Result<()> {
        self.remaining = self
            .remaining
            .checked_sub(bytes.len())
            .ok_or_else(|| io::Error::other("oversized MCP reply exceeded drain budget"))?;
        while !bytes.is_empty() {
            let mut keep = self.closers.len() <= 1;
            // Skip large image or text strings without walking the entire
            // buffered prefix byte by byte while executor events accumulate.
            if !keep && self.quoted && !self.escaped {
                let Some(index) = memchr2(b'"', b'\\', bytes) else {
                    break;
                };
                bytes = &bytes[index..];
            }
            let byte = bytes[0];
            bytes = &bytes[1..];
            if self.quoted {
                if self.escaped {
                    self.escaped = false;
                } else if byte == b'\\' {
                    self.escaped = true;
                } else if byte == b'"' {
                    self.quoted = false;
                }
            } else {
                match byte {
                    b'"' => self.quoted = true,
                    b'{' | b'[' => {
                        if self.closers.len() == MAX_DEPTH {
                            return Err(invalid_envelope());
                        }
                        self.closers.push(if byte == b'{' { b'}' } else { b']' });
                    }
                    b'}' | b']' => {
                        if self.closers.pop() != Some(byte) {
                            return Err(invalid_envelope());
                        }
                        keep = self.closers.len() <= 1;
                    }
                    _ => {}
                }
            }
            if keep {
                if self.envelope.len() == MAX_ENVELOPE_BYTES {
                    return Err(invalid_envelope());
                }
                self.envelope.push(byte);
            }
        }
        Ok(())
    }

    pub(super) fn into_error_line(self) -> io::Result<Vec<u8>> {
        // Like rmcp, ignore extension fields but reject any top-level method,
        // even null: a server request can reuse one of our pending call IDs.
        #[derive(Deserialize)]
        struct Response {
            #[serde(rename = "jsonrpc")]
            _version: JsonRpcVersion2_0,
            id: RequestId,
            #[serde(rename = "result", alias = "error")]
            _body: Map<String, Value>,
            #[serde(default, rename = "method", deserialize_with = "reject_method")]
            _method: (),
        }

        fn reject_method<'de, D: serde::Deserializer<'de>>(_: D) -> Result<(), D::Error> {
            Err(serde::de::Error::custom(
                "unexpected method in MCP response",
            ))
        }

        // Serde also accepts structs encoded as positional arrays. Such a
        // line is not a response, even if its second element looks like an ID.
        if !self.envelope.trim_ascii_start().starts_with(b"{") {
            return Err(invalid_envelope());
        }
        let response: Response =
            serde_json::from_slice(&self.envelope).map_err(|_| invalid_envelope())?;
        let limit_mib = MAX_MCP_STDOUT_LINE_BYTES / (1024 * 1024);
        let error = ErrorData::internal_error(
            format!(
                "MCP reply exceeded {limit_mib} MiB and was discarded. The tool may already have completed its action. Request less output."
            ),
            None,
        );
        let mut line = serde_json::to_vec(&JsonRpcError::new(Some(response.id), error))?;
        line.push(b'\n');
        Ok(line)
    }
}

fn invalid_envelope() -> io::Error {
    io::Error::new(
        io::ErrorKind::InvalidData,
        "cannot identify oversized MCP response",
    )
}
