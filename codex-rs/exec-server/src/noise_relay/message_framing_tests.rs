use codex_exec_server_protocol::EXEC_OUTPUT_DELTA_METHOD;
use codex_exec_server_protocol::JSONRPCMessage;
use codex_exec_server_protocol::JSONRPCNotification;
use codex_exec_server_protocol::JSONRPCRequest;
use codex_exec_server_protocol::JSONRPCResponse;
use codex_exec_server_protocol::RequestId;
use pretty_assertions::assert_eq;

use super::ClientJsonRpcMessageDecoder;
use super::JsonRpcMessageDecoder;
use super::MAX_NOISE_JSONRPC_MESSAGE_LEN;
use super::NOISE_RECORD_PLAINTEXT_LEN;
use super::frame_jsonrpc_message;
use crate::ExecServerError;
use crate::client_inbound_request_limit::MAX_CLIENT_INBOUND_REQUEST_LEN;
use crate::connection::JsonRpcConnectionEvent;

#[test]
fn fragments_and_reassembles_large_jsonrpc_message() {
    let message = JSONRPCMessage::Notification(JSONRPCNotification {
        method: EXEC_OUTPUT_DELTA_METHOD.to_string(),
        params: Some(serde_json::json!({
            "data": "x".repeat(128 * 1024),
        })),
    });
    let framed = frame_jsonrpc_message(&message).unwrap();
    assert!(framed.len() > 128 * 1024);

    let mut decoder = ClientJsonRpcMessageDecoder::default();
    let mut decoded = Vec::new();
    for record in framed.chunks(NOISE_RECORD_PLAINTEXT_LEN) {
        decoded.extend(decoder.push(record).unwrap());
    }

    assert!(
        matches!(decoded.as_slice(), [JsonRpcConnectionEvent::Message(actual)] if actual == &message)
    );
}

#[test]
fn rejects_declared_message_length_above_limit_without_payload() {
    let mut decoder = JsonRpcMessageDecoder::default();
    let declared_len = (MAX_NOISE_JSONRPC_MESSAGE_LEN as u32 + 1).to_be_bytes();

    assert!(matches!(
        decoder.push(&declared_len),
        Err(ExecServerError::Protocol(message))
            if message == "Noise relay JSON-RPC message has invalid length"
    ));
}

#[test]
fn rejects_oversized_plaintext_record() {
    let mut decoder = JsonRpcMessageDecoder::default();

    assert!(matches!(
        decoder.push(&vec![0; NOISE_RECORD_PLAINTEXT_LEN + 1]),
        Err(ExecServerError::Protocol(message))
            if message == "Noise relay plaintext record exceeds maximum length"
    ));
}

#[test]
fn client_decoder_rejects_oversized_request_and_preserves_large_response() {
    let request = JSONRPCMessage::Request(JSONRPCRequest {
        id: RequestId::Integer(1),
        method: "network/policyRequest".to_string(),
        params: Some(serde_json::json!({
            "padding": "x".repeat(MAX_CLIENT_INBOUND_REQUEST_LEN),
        })),
        trace: None,
    });
    let request = frame_jsonrpc_message(&request).unwrap();
    let mut client = ClientJsonRpcMessageDecoder::default();
    assert!(matches!(
        client.push(&request),
        Err(ExecServerError::Protocol(message))
            if message == format!(
                "Noise relay JSON-RPC message exceeds maximum length of {MAX_CLIENT_INBOUND_REQUEST_LEN} bytes"
        )
    ));

    let mut client = ClientJsonRpcMessageDecoder::default();
    let split = MAX_CLIENT_INBOUND_REQUEST_LEN / 2;
    assert!(client.push(&request[..split]).unwrap().is_empty());
    assert!(matches!(
        client.push(&request[split..]),
        Err(ExecServerError::Protocol(message))
            if message == format!(
                "Noise relay JSON-RPC message exceeds maximum length of {MAX_CLIENT_INBOUND_REQUEST_LEN} bytes"
            )
    ));

    let response = JSONRPCMessage::Response(JSONRPCResponse {
        id: RequestId::Integer(1),
        result: serde_json::json!({
            "padding": "x".repeat(MAX_CLIENT_INBOUND_REQUEST_LEN),
        }),
    });
    let framed = frame_jsonrpc_message(&response).unwrap();
    let mut client = ClientJsonRpcMessageDecoder::default();
    let events = client.push(&framed).unwrap();
    assert!(
        matches!(events.as_slice(), [JsonRpcConnectionEvent::Message(actual)] if actual == &response)
    );
}

#[test]
fn executor_decoder_preserves_large_request() {
    let request = JSONRPCMessage::Request(JSONRPCRequest {
        id: RequestId::Integer(1),
        method: "process/start".to_string(),
        params: Some(serde_json::json!({
            "padding": "x".repeat(MAX_CLIENT_INBOUND_REQUEST_LEN),
        })),
        trace: None,
    });
    let framed = frame_jsonrpc_message(&request).unwrap();
    let mut executor = JsonRpcMessageDecoder::default();
    assert_eq!(executor.push(&framed).unwrap(), vec![request]);
}

#[test]
fn reassembles_many_messages_from_one_record() {
    let message = JSONRPCMessage::Notification(JSONRPCNotification {
        method: "small/test".to_string(),
        params: None,
    });
    let framed = frame_jsonrpc_message(&message).expect("frame message");
    let message_count = NOISE_RECORD_PLAINTEXT_LEN / framed.len();
    let record = framed.repeat(message_count);

    let mut decoder = JsonRpcMessageDecoder::default();
    let decoded = decoder.push(&record).expect("decode record");

    assert_eq!(decoded, vec![message; message_count]);
}

#[test]
fn binary_responses_can_share_records_with_rpc_replies() -> anyhow::Result<()> {
    use crate::rpc::binary_response::BinaryFrame;
    let mut decoder = ClientJsonRpcMessageDecoder::default();
    let first = BinaryFrame {
        id: 87,
        content_length: Some(4),
        data: bytes::Bytes::from_static(&[0, 255, 1]),
    };
    let last = BinaryFrame {
        id: 87,
        content_length: None,
        data: bytes::Bytes::from_static(&[2]),
    };
    // Keep the original byte layout, including the outer length, tags and
    // big-endian integers. Only the first frame carries the body length.
    let mut encoded = first.clone().encode();
    encoded.extend(last.clone().encode());
    assert_eq!(
        encoded,
        [
            0, 0, 0, 20, 0, 0, 0, 0, 0, 0, 0, 0, 87, 0, 0, 0, 0, 0, 0, 0, 4, 0, 255, 1, 0, 0, 0,
            10, 1, 0, 0, 0, 0, 0, 0, 0, 87, 2,
        ]
    );
    let reply = JSONRPCMessage::Response(JSONRPCResponse {
        id: RequestId::Integer(87),
        result: serde_json::Value::Null,
    });
    encoded.extend_from_slice(&frame_jsonrpc_message(&reply)?);
    assert!(decoder.push(&encoded[..2])?.is_empty());
    assert!(decoder.push(&encoded[2..10])?.is_empty());
    let messages = decoder.push(&encoded[10..])?;
    let [
        JsonRpcConnectionEvent::Binary(start),
        JsonRpcConnectionEvent::Binary(end),
        JsonRpcConnectionEvent::Message(status),
    ] = messages.as_slice()
    else {
        anyhow::bail!("expected two binary frames followed by a response");
    };
    assert_eq!(start, &first);
    assert_eq!(end, &last);
    assert_eq!(status, &reply);
    Ok(())
}

#[test]
fn binary_frame_releases_a_shared_reassembly_buffer() -> anyhow::Result<()> {
    use crate::rpc::binary_response::BinaryFrame;

    let block = BinaryFrame {
        id: 1,
        content_length: Some(1),
        data: bytes::Bytes::from_static(b"x"),
    };
    // One allocation can contain a large RPC result followed by a small binary frame.
    let preceding = 4 * 1024 * 1024;
    let mut batch = vec![0; preceding];
    batch.extend_from_slice(&block.clone().encode());
    let allocation = bytes::Bytes::from(batch);
    let decoded = BinaryFrame::decode(allocation.slice(preceding + 4..))?;
    assert_eq!(decoded, block);
    assert!(allocation.is_unique());
    Ok(())
}

#[test]
fn invalid_binary_headers_and_lengths_fail_closed() {
    use crate::rpc::binary_response::BinaryFrame;
    use crate::rpc::binary_response::MAX_BLOCK_BYTES;
    for payload in [
        vec![0; 16],
        vec![1; 8],
        vec![1; 9],
        vec![1; MAX_BLOCK_BYTES + 10],
        vec![0; 18],
    ] {
        assert!(BinaryFrame::decode(payload.into()).is_err());
    }
}
