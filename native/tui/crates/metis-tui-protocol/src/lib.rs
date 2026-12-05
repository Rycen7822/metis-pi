pub mod flow;
pub mod framing;
pub mod messages;
pub mod types;

use serde::Serialize;

pub use flow::{DualLaneScheduler, EnqueueOutcome, QueuedFrame};
pub use framing::{
    BinaryFrame, FrameError, WireDecoder, WireFrame, decode_binary_block_delta_payload,
    decode_binary_frame, decode_json_line, encode_binary_block_delta_payload, encode_binary_frame,
    encode_json_line, encode_wire_frame,
};
pub use messages::*;
pub use types::*;

/// Canonical protocol schema descriptor exported for Rust <-> TypeScript drift verification.
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ProtocolSchemaManifest {
    pub major: u16,
    pub minor: u16,
    pub binary_frame_sentinel: u8,
    pub binary_header_bytes: usize,
    pub default_max_json_line_bytes: usize,
    pub default_max_binary_frame_bytes: usize,
    pub default_max_page_items: u32,
    pub default_max_page_bytes: u32,
    pub message_types: &'static [&'static str],
    pub lanes: &'static [&'static str],
    pub boot_decision_kinds: &'static [&'static str],
    pub history_view_kinds: &'static [&'static str],
    pub durabilities: &'static [&'static str],
    pub coord_units: &'static [&'static str],
    pub decision_kinds: &'static [&'static str],
    pub blocked_kinds: &'static [&'static str],
    pub native_view_kinds: &'static [&'static str],
    pub invalidation_reasons: &'static [&'static str],
    pub reset_reasons: &'static [&'static str],
}

pub fn schema_manifest() -> ProtocolSchemaManifest {
    ProtocolSchemaManifest {
        major: PROTOCOL_MAJOR,
        minor: PROTOCOL_MINOR,
        binary_frame_sentinel: BINARY_FRAME_SENTINEL,
        binary_header_bytes: BINARY_HEADER_BYTES,
        default_max_json_line_bytes: DEFAULT_MAX_JSON_LINE_BYTES,
        default_max_binary_frame_bytes: DEFAULT_MAX_BINARY_FRAME_BYTES,
        default_max_page_items: DEFAULT_MAX_PAGE_ITEMS,
        default_max_page_bytes: DEFAULT_MAX_PAGE_BYTES,
        message_types: Message::KNOWN_TYPES,
        lanes: Lane::KNOWN_WIRE_VALUES,
        boot_decision_kinds: BootDecisionKind::KNOWN_WIRE_VALUES,
        history_view_kinds: HistoryViewKind::KNOWN_WIRE_VALUES,
        durabilities: Durability::KNOWN_WIRE_VALUES,
        coord_units: CoordUnit::KNOWN_WIRE_VALUES,
        decision_kinds: DecisionKind::KNOWN_WIRE_VALUES,
        blocked_kinds: BlockedKind::KNOWN_WIRE_VALUES,
        native_view_kinds: NativeViewKind::KNOWN_WIRE_VALUES,
        invalidation_reasons: InvalidationReason::KNOWN_WIRE_VALUES,
        reset_reasons: ResetReason::KNOWN_WIRE_VALUES,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn jsonl_framing_enforces_pre_parse_cap_and_strict_lf() {
        let env = WireEnvelope::control(
            Some("req-1".into()),
            Some(1),
            Message::Hello(HelloPayload {
                major: PROTOCOL_MAJOR,
                minor: PROTOCOL_MINOR,
                release: "0.25.0".into(),
                client_name: "metis".into(),
                capabilities: vec!["dialogs".into(), "forms".into()],
                limits: WireLimits::default(),
            }),
        );
        let encoded = encode_json_line(&env, 4096).expect("encode hello");
        assert!(encoded.ends_with(b"\n"));
        assert!(!encoded.ends_with(b"\r\n"));

        let decoded = decode_json_line(&encoded, 4096).expect("decode hello");
        assert_eq!(decoded, env);

        let mut crlf = encoded[..encoded.len() - 1].to_vec();
        crlf.extend_from_slice(b"\r\n");
        assert_eq!(decode_json_line(&crlf, 4096), Err(FrameError::CarriageReturnNotAllowed));

        let mut decoder = WireDecoder::new(64, 1024);
        let oversized = vec![b'{'; 80];
        let err = decoder.push(&oversized).expect_err("must reject oversized chunk");
        assert!(matches!(err, FrameError::LineTooLarge { limit: 64, .. }));
        assert_eq!(decoder.buffered_len(), 0);
    }

    #[test]
    fn binary_blob_frame_and_multiplexed_stream_roundtrip() {
        let blob = BinaryFrame {
            kind: BinaryBlobKind::Image,
            payload: vec![0x89, b'P', b'N', b'G', 0x0d, 0x0a, 0x1a, 0x0a, 0x7b],
        };
        let raw = encode_binary_frame(&blob, 1024).expect("encode binary");
        assert_eq!(raw.len(), BINARY_HEADER_BYTES + blob.payload.len());
        assert_eq!(u32::from_le_bytes([raw[0], raw[1], raw[2], raw[3]]) as usize, blob.payload.len());
        assert_eq!(raw[4], 1);
        let (parsed, consumed) = decode_binary_frame(&raw, 1024).expect("decode binary");
        assert_eq!(consumed, raw.len());
        assert_eq!(parsed, blob);

        let mut decoder = WireDecoder::new(1024, 16);
        let mut bad_header = vec![BINARY_FRAME_SENTINEL];
        bad_header.extend_from_slice(&32u32.to_le_bytes());
        bad_header.push(BinaryBlobKind::BodyChunk.to_byte());
        assert_eq!(
            decoder.push(&bad_header),
            Err(FrameError::BinaryTooLarge { limit: 16, declared: 32 })
        );

        let json_env = WireEnvelope::data(
            None,
            Some(7),
            Message::EntryLink(EntryLinkPayload {
                live_id: Some("live-1".into()),
                entry_id: "e001".into(),
                parent_id: None,
                entry_type: "message".into(),
                durability: Durability::Written,
                snapshot_leaf_id: Some("e001".into()),
                store_generation: 2,
            }),
        );
        let mut stream = encode_wire_frame(&WireFrame::Json(Box::new(json_env.clone())), 4096, 4096).unwrap();
        stream.extend(encode_wire_frame(&WireFrame::Binary(blob.clone()), 4096, 4096).unwrap());

        let mut stream_decoder = WireDecoder::new(4096, 4096);
        let mut received = Vec::new();
        for chunk in stream.chunks(3) {
            received.extend(stream_decoder.push(chunk).expect("chunk decode"));
        }
        assert_eq!(received, vec![WireFrame::Json(Box::new(json_env)), WireFrame::Binary(blob)]);
    }

    #[test]
    fn binary_block_delta_roundtrip_and_multiplex_stream() {
        let delta = BlockDeltaPayload {
            run_id: "run-42".into(),
            live_id: "run-42:msg:1".into(),
            part_id: "0".into(),
            block_kind: "thinking".into(),
            offset: 128,
            delta: "Step 1: 正常渲染\n".into(),
        };
        let payload = encode_binary_block_delta_payload(99, &delta).expect("encode binary delta");
        let (seq, decoded) = decode_binary_block_delta_payload(&payload).expect("decode binary delta");
        assert_eq!(seq, 99);
        assert_eq!(decoded, delta);

        let custom = BlockDeltaPayload {
            run_id: "run-42".into(),
            live_id: "run-42:msg:2".into(),
            part_id: "1".into(),
            block_kind: "custom_block".into(),
            offset: 0,
            delta: "hello".into(),
        };
        let c_payload = encode_binary_block_delta_payload(100, &custom).expect("encode custom");
        let (c_seq, c_decoded) = decode_binary_block_delta_payload(&c_payload).expect("decode custom");
        assert_eq!(c_seq, 100);
        assert_eq!(c_decoded, custom);

        let wire = encode_wire_frame(
            &WireFrame::Binary(BinaryFrame { kind: BinaryBlobKind::BlockDelta, payload }),
            4096,
            4096,
        )
        .expect("encode wire");
        let mut decoder = WireDecoder::new(4096, 4096);
        let frames = decoder.push(&wire).expect("decode wire");
        assert_eq!(frames.len(), 1);
        match &frames[0] {
            WireFrame::Binary(bin) => {
                assert_eq!(bin.kind, BinaryBlobKind::BlockDelta);
                let (s, d) = decode_binary_block_delta_payload(&bin.payload).expect("decode payload");
                assert_eq!(s, 99);
                assert_eq!(d, delta);
            }
            other => panic!("expected binary frame, got {other:?}"),
        }
    }

    #[test]
    fn forward_compatible_unknown_messages_and_enums_roundtrip() {
        let unknown_line = br#"{"v":1,"lane":"control","id":"x1","type":"future.feature","payload":{"k":42}}
"#;
        let decoded = decode_json_line(unknown_line, 4096).expect("decode unknown message");
        assert_eq!(
            decoded.message,
            Message::Unknown { msg_type: "future.feature".into(), payload: json!({"k": 42}) }
        );
        let reencoded = encode_json_line(&decoded, 4096).expect("re-encode unknown");
        assert_eq!(decode_json_line(&reencoded, 4096).unwrap(), decoded);

        let future_boot = concat!(
            r#"{"v":1,"lane":"control","type":"boot.decision","payload":{"#,
            r#""requestId":"b1","bootId":"boot-1","kind":"future_prompt","#,
            r#""canonicalCwd":"/repo","title":"Future","options":[],"#,
            r#""blockedKind":"future_block"}}"#,
        )
        .as_bytes();
        let parsed = decode_json_line(future_boot, 4096).expect("decode unknown enum");
        match parsed.message {
            Message::BootDecision(p) => {
                assert_eq!(p.kind, BootDecisionKind::Unknown("future_prompt".into()));
                assert_eq!(p.blocked_kind, BlockedKind::Unknown("future_block".into()));
            }
            other => panic!("expected BootDecision, got {other:?}"),
        }
    }

    #[test]
    fn snapshot_key_and_completion_coord_unit_and_dual_lane_priority() {
        let key = SnapshotKey {
            connection_id: "conn-1".into(),
            session_id: "sess-1".into(),
            store_generation: 3,
            branch_view_epoch: 1,
            snapshot_leaf_id: Some("leaf-9".into()),
            view_kind: HistoryViewKind::Chat,
            projection_rev: 2,
        };
        let query = WireEnvelope::control(
            Some("c-1".into()),
            None,
            Message::CompletionQuery(CompletionQueryPayload {
                session_epoch: 1,
                draft_rev: 12,
                trigger: CompletionTrigger::Mention,
                cursor: 8,
                coord_unit: CoordUnit::Utf16CodeUnit,
                prefix: "foo".into(),
                line_text: "see @foo".into(),
                limit: 20,
            }),
        );
        let raw = encode_json_line(&query, 4096).unwrap();
        assert_eq!(decode_json_line(&raw, 4096).unwrap(), query);

        let mut sched = DualLaneScheduler::new(1024, 100, 120);
        let d1 = WireEnvelope::data(
            None,
            Some(1),
            Message::BlockDelta(BlockDeltaPayload {
                run_id: "r1".into(),
                live_id: "l1".into(),
                part_id: "p1".into(),
                block_kind: "text".into(),
                offset: 0,
                delta: "abc".into(),
            }),
        );
        let c1 = WireEnvelope::control(
            Some("abort-1".into()),
            None,
            Message::TurnAbort(TurnAbortPayload { target_run_id: Some("r1".into()) }),
        );
        assert_eq!(sched.enqueue(d1.clone(), 80, Some(key.clone())), EnqueueOutcome::Enqueued);
        assert_eq!(sched.enqueue(c1.clone(), 60, Some(key.clone())), EnqueueOutcome::Enqueued);
        assert_eq!(sched.pop_next(), Some(c1));
        assert_eq!(sched.pop_next(), Some(d1));

        let d2 = WireEnvelope::data(
            None,
            Some(2),
            Message::BlockDelta(BlockDeltaPayload {
                run_id: "r1".into(),
                live_id: "l1".into(),
                part_id: "p1".into(),
                block_kind: "text".into(),
                offset: 3,
                delta: "oversized".into(),
            }),
        );
        assert_eq!(
            sched.enqueue(d2, 200, Some(key.clone())),
            EnqueueOutcome::ResetTriggered { dropped_through_seq: Some(2) }
        );
        let reset = sched.pop_next().expect("must emit ResetRequired");
        assert_eq!(reset.lane, Lane::Control);
        assert_eq!(
            reset.message,
            Message::ResetRequired(ResetRequiredPayload {
                lane: Lane::Data,
                reason: ResetReason::SlowConsumer,
                latest_snapshot: Some(key.clone()),
                dropped_through_seq: Some(2),
            })
        );
        assert!(sched.is_data_in_reset());
        let d3 = WireEnvelope::data(
            None,
            Some(3),
            Message::BlockDelta(BlockDeltaPayload {
                run_id: "r1".into(),
                live_id: "l1".into(),
                part_id: "p1".into(),
                block_kind: "text".into(),
                offset: 12,
                delta: "x".into(),
            }),
        );
        assert_eq!(
            sched.enqueue(d3.clone(), 10, Some(key.clone())),
            EnqueueOutcome::ResetTriggered { dropped_through_seq: Some(3) }
        );
        assert_eq!(sched.pop_next(), None);
        sched.clear_data_reset();
        assert_eq!(sched.enqueue(d3.clone(), 10, Some(key)), EnqueueOutcome::Enqueued);
        assert_eq!(sched.pop_next(), Some(d3));
    }

    #[test]
    fn schema_manifest_has_no_duplicate_message_types() {
        let manifest = schema_manifest();
        let mut seen = std::collections::BTreeSet::new();
        for ty in manifest.message_types {
            assert!(seen.insert(*ty), "duplicate wire message type: {ty}");
        }
        assert!(seen.contains("hello"));
        assert!(seen.contains("boot.decision"));
        assert!(seen.contains("entry.link"));
        assert!(seen.contains("reset_required"));
    }

    #[test]
    fn wire_envelope_deserializes_type_first_payload_first_omitted_and_unknown_fields() {
        let type_first = concat!(
            r#"{"v":1,"lane":"data","seq":9,"id":null,"extra":{"nested":[1,2]},"type":"block.delta","#,
            r#""payload":{"runId":"r","liveId":"l","partId":"p","blockKind":"text","offset":0,"delta":"hi"}}"#,
        )
        .as_bytes();
        let payload_first = concat!(
            r#"{"payload":{"runId":"r","liveId":"l","partId":"p","blockKind":"text","offset":0,"delta":"hi"},"#,
            r#""v":1,"id":null,"lane":"data","type":"block.delta","seq":9}"#,
        )
        .as_bytes();
        let a = decode_json_line(type_first, 4096).expect("type-first");
        let b = decode_json_line(payload_first, 4096).expect("payload-first");
        assert_eq!(a, b);
        assert_eq!(a.seq, Some(9));
        assert_eq!(a.id, None);

        let unknown_payload_first = br#"{"payload":{"k":7},"type":"future.msg","v":1,"lane":"control"}"#;
        let u = decode_json_line(unknown_payload_first, 4096).expect("unknown payload-first");
        assert_eq!(
            u.message,
            Message::Unknown { msg_type: "future.msg".into(), payload: json!({"k": 7}) }
        );

        let omitted_payload = br#"{"v":1,"lane":"control","type":"host.shutdown"}"#;
        let s = decode_json_line(omitted_payload, 4096).expect("omitted payload");
        assert_eq!(s.message, Message::HostShutdown(HostShutdownPayload { reason: None }));

        let dup_type = br#"{"v":1,"lane":"control","type":"host.shutdown","type":"host.shutdown","payload":{}}"#;
        assert!(matches!(decode_json_line(dup_type, 4096), Err(FrameError::InvalidJson(_))));

        let dup_payload = br#"{"v":1,"lane":"control","type":"host.shutdown","payload":{},"payload":{}}"#;
        assert!(matches!(decode_json_line(dup_payload, 4096), Err(FrameError::InvalidJson(_))));

        let null_payload = br#"{"v":1,"lane":"control","type":"host.shutdown","payload":null}"#;
        assert!(matches!(decode_json_line(null_payload, 4096), Err(FrameError::InvalidJson(_))));

        let mut decoder = WireDecoder::new(128 * 1024, 1024);
        let big_delta = "x".repeat(80 * 1024);
        let big_line = format!(
            concat!(
                r#"{{"v":1,"lane":"data","type":"block.delta","payload":"#,
                r#"{{"runId":"r","liveId":"l","partId":"p","blockKind":"text","offset":0,"delta":"{}"}}}}"#,
                "\n",
            ),
            big_delta
        );
        let mid = big_line.len() / 2;
        assert!(decoder.push(&big_line.as_bytes()[..mid]).expect("first half").is_empty());
        let out = decoder.push(&big_line.as_bytes()[mid..]).expect("second half");
        assert_eq!(out.len(), 1);
        assert_eq!(decoder.buffered_len(), 0);
        let small = decoder.push(omitted_payload).expect("partial small");
        assert!(small.is_empty());
        let done = decoder.push(b"\n").expect("finish small");
        assert_eq!(done.len(), 1);
    }
}
