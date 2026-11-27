//! Bounded GET transactions shared by surveys and offline hydration tests.
//! No device is opened here. The caller supplies the sole transport owner.

use crate::{HidError, QualificationIo};
use ac_proto::{pad_output_report, ProtoError, Protocol};
use ac_schema::Value;
use std::time::{Duration, Instant};
use thiserror::Error;

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct GetDiagnostics {
    pub received_frames: usize,
    pub identity_mismatches: usize,
    pub unsolicited_frames: usize,
}

#[derive(Debug)]
pub struct GetReply {
    /// Preserve the schema shape, including counted arrays and count=1 arrays.
    pub value: Value,
    /// Exact matching HID input frame, retained for explicit survey evidence.
    pub raw_response: Vec<u8>,
    pub diagnostics: GetDiagnostics,
}

#[derive(Debug, Error)]
pub enum GetError {
    #[error(transparent)]
    Hid(#[from] HidError),
    #[error(transparent)]
    Protocol(#[from] ProtoError),
    #[error("GET short write: {actual}/{expected}")]
    ShortWrite { actual: usize, expected: usize },
    #[error("{request} ext3={ext3}: response timeout; received={received}, wrong_identity={wrong_identity}, unsolicited={unsolicited}", received=.diagnostics.received_frames, wrong_identity=.diagnostics.identity_mismatches, unsolicited=.diagnostics.unsolicited_frames)]
    Timeout {
        request: String,
        ext3: u8,
        diagnostics: GetDiagnostics,
    },
}

/// Exactly one GET, no SET, no retries. A matching malformed response is an
/// explicit decode error, never mislabeled as device silence. Wrong identities
/// and cyclic traffic are counted and forwarded to the owner.
pub fn run_read_only_query<I: QualificationIo>(
    io: &mut I,
    protocol: &mut Protocol,
    request: &str,
    ext3: Option<u8>,
    timeout: Duration,
) -> Result<GetReply, GetError> {
    // Validate before touching the transport (including its input queue).
    let logical = protocol.encode_get_named(request, ext3)?;
    let address = ext3.unwrap_or(protocol.request_spec(request)?.header.ext3);
    let report = pad_output_report(&logical, 320).map_err(ProtoError::from)?;
    io.drain_pending()?;
    let actual = io.write_report(&report)?;
    if actual != report.len() {
        return Err(GetError::ShortWrite {
            actual,
            expected: report.len(),
        });
    }
    let mut diagnostics = GetDiagnostics::default();
    let deadline = Instant::now() + timeout;
    while Instant::now() < deadline {
        let remaining = deadline
            .saturating_duration_since(Instant::now())
            .min(Duration::from_millis(10));
        if let Some(frame) = io.read_timeout(remaining)? {
            diagnostics.received_frames += 1;
            match protocol.decode_get_response_at(request, ext3, &frame) {
                Ok(value) => {
                    return Ok(GetReply {
                        value,
                        raw_response: frame,
                        diagnostics,
                    })
                }
                Err(ProtoError::ResponseIdentityMismatch { .. }) => {
                    diagnostics.identity_mismatches += 1;
                }
                Err(error @ (ProtoError::Bitpack(_) | ProtoError::RejectedGetResponse { .. })) => {
                    return Err(error.into())
                }
                Err(_) => diagnostics.unsolicited_frames += 1,
            }
            io.forward_unsolicited(&frame);
        }
    }
    Err(GetError::Timeout {
        request: request.into(),
        ext3: address,
        diagnostics,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::VecDeque;
    use std::path::PathBuf;

    struct FakeIo {
        input: VecDeque<Vec<u8>>,
        writes: Vec<Vec<u8>>,
        forwarded: usize,
        short_write: bool,
    }

    impl QualificationIo for FakeIo {
        fn write_report(&mut self, report: &[u8]) -> Result<usize, HidError> {
            self.writes.push(report.to_vec());
            Ok(report.len() - usize::from(self.short_write))
        }
        fn read_timeout(&mut self, _: Duration) -> Result<Option<Vec<u8>>, HidError> {
            Ok(self.input.pop_front())
        }
        fn forward_unsolicited(&mut self, _: &[u8]) {
            self.forwarded += 1;
        }
    }

    fn protocol() -> Protocol {
        Protocol::load(
            PathBuf::from(env!("CARGO_MANIFEST_DIR"))
                .join("../../devices/discrete4/report_format.json"),
        )
        .unwrap()
    }

    fn response(ext2: u32, ext3: u32, body: &[u8]) -> Vec<u8> {
        let mut out = [0x75u32, 16, ext2, ext3]
            .into_iter()
            .flat_map(u32::to_le_bytes)
            .collect::<Vec<_>>();
        out.extend_from_slice(body);
        out
    }

    fn io(frames: Vec<Vec<u8>>) -> FakeIo {
        FakeIo {
            input: frames.into(),
            writes: Vec::new(),
            forwarded: 0,
            short_write: false,
        }
    }

    #[test]
    fn counted_mixer_reply_is_returned_instead_of_discarded_until_timeout() {
        let mut body = Vec::new();
        for i in 0..33u8 {
            body.extend_from_slice(&[i, 32 | 0x40]);
        }
        let mut io = io(vec![response(4, 2, &body)]);
        let reply = run_read_only_query(
            &mut io,
            &mut protocol(),
            "get_mixer",
            Some(2),
            Duration::from_millis(20),
        )
        .unwrap();
        let Value::Array(records) = reply.value else {
            panic!("counted records lost")
        };
        assert_eq!(records.len(), 33);
        let Value::Object(last) = &records[32] else {
            panic!()
        };
        assert_eq!(last["level"], Value::UInt(32));
        assert_eq!(last["mute"], Value::UInt(1));
        assert_eq!(io.writes.len(), 1);
        assert_eq!(io.writes[0][12], 2);
    }

    #[test]
    fn strip_count_one_and_capacity_arrays_preserve_their_shape() {
        for (name, ext2, ext3, body_len, count) in [
            ("get_afx_strip_order", 25, 35, 8, 1),
            ("get_afx_order", 9, 0, 288, 36),
            ("get_reel_to_reel_conf", 7, 46, 176, 16),
            ("get_afx_available_instances", 12, 0, 180, 90),
            ("get_afx_remaining_featured_instances", 21, 0, 182, 91),
        ] {
            let mut io = io(vec![response(ext2, ext3, &vec![0; body_len])]);
            let reply = run_read_only_query(
                &mut io,
                &mut protocol(),
                name,
                Some(ext3 as u8),
                Duration::from_millis(20),
            )
            .unwrap();
            let Value::Array(records) = reply.value else {
                panic!()
            };
            assert_eq!(records.len(), count);
        }
    }

    #[test]
    fn wrong_bank_and_cyclic_traffic_do_not_satisfy_the_request() {
        let mut io = io(vec![
            vec![0x73; 229],
            response(4, 0, &[0; 66]),
            response(4, 3, &[1; 66]),
        ]);
        let reply = run_read_only_query(
            &mut io,
            &mut protocol(),
            "get_mixer",
            Some(3),
            Duration::from_millis(20),
        )
        .unwrap();
        assert_eq!(
            reply.raw_response,
            response(4, 3, &[1; 66]),
            "only the matching frame is captured"
        );
        assert_eq!(reply.diagnostics.received_frames, 3);
        assert_eq!(reply.diagnostics.identity_mismatches, 1);
        assert_eq!(reply.diagnostics.unsolicited_frames, 1);
        assert_eq!(io.forwarded, 2);
    }

    #[test]
    fn matching_truncated_reply_is_a_decode_error_not_a_timeout() {
        let mut io = io(vec![response(4, 0, &[0; 65])]);
        let error = run_read_only_query(
            &mut io,
            &mut protocol(),
            "get_mixer",
            None,
            Duration::from_millis(20),
        )
        .unwrap_err();
        assert!(matches!(error, GetError::Protocol(ProtoError::Bitpack(_))));
        assert_eq!(io.writes.len(), 1);
    }

    #[test]
    fn silence_and_wrong_identity_have_distinct_timeout_diagnostics() {
        for frames in [vec![], vec![response(4, 1, &[0; 66])]] {
            let received = frames.len();
            let mut io = io(frames);
            let error = run_read_only_query(
                &mut io,
                &mut protocol(),
                "get_mixer",
                None,
                Duration::from_millis(2),
            )
            .unwrap_err();
            let GetError::Timeout { diagnostics, .. } = error else {
                panic!()
            };
            assert_eq!(diagnostics.received_frames, received);
            assert_eq!(diagnostics.identity_mismatches, received);
            assert_eq!(io.writes.len(), 1);
        }
    }

    #[test]
    fn setter_is_refused_before_io_and_short_writes_are_not_retried() {
        let mut io = io(vec![]);
        let error = run_read_only_query(
            &mut io,
            &mut protocol(),
            "set_mixer",
            None,
            Duration::from_millis(2),
        )
        .unwrap_err();
        assert!(matches!(
            error,
            GetError::Protocol(ProtoError::NotGetRequest(_))
        ));
        assert!(io.writes.is_empty());
        io.short_write = true;
        assert!(matches!(
            run_read_only_query(
                &mut io,
                &mut protocol(),
                "get_mixer",
                None,
                Duration::from_millis(2),
            ),
            Err(GetError::ShortWrite { .. })
        ));
        assert_eq!(io.writes.len(), 1);
    }

    #[test]
    fn object_only_qualification_api_refuses_counted_data_explicitly() {
        let mut io = io(vec![response(4, 0, &[0; 66])]);
        let error = crate::run_read_only_get(&mut io, &mut protocol(), "get_mixer").unwrap_err();
        assert!(matches!(error, crate::GenericCycleError::ExpectedObject(_)));
        assert_eq!(io.writes.len(), 1);
    }

    #[test]
    fn mic_and_trim_gets_preserve_counted_shapes_and_report_identity_diagnostics() {
        for (name, ext2, body, count) in [
            ("get_mic_emulations", 22, vec![255; 16], 4),
            (
                "get_trim_configs",
                14,
                vec![1, 1, 6, 0, 5, 25, 4, 50, 3, 75],
                1,
            ),
        ] {
            let frame = response(ext2, 0, &body);
            let mut transport = io(vec![response(ext2, 1, &body), frame.clone()]);
            let reply = run_read_only_query(
                &mut transport,
                &mut protocol(),
                name,
                None,
                Duration::from_millis(20),
            )
            .unwrap();
            let Value::Array(records) = reply.value else {
                panic!()
            };
            assert_eq!(records.len(), count);
            assert_eq!(reply.raw_response, frame);
            assert_eq!(reply.diagnostics.identity_mismatches, 1);
            assert_eq!(transport.writes.len(), 1);
            let mut truncated = io(vec![response(ext2, 0, &body[..body.len() - 1])]);
            assert!(matches!(
                run_read_only_query(
                    &mut truncated,
                    &mut protocol(),
                    name,
                    None,
                    Duration::from_millis(20)
                ),
                Err(GetError::Protocol(ProtoError::Bitpack(_)))
            ));
        }
    }

    #[test]
    fn mic_and_trim_nondefault_addresses_fail_before_any_transport_call() {
        struct NoIo;
        impl QualificationIo for NoIo {
            fn write_report(&mut self, _: &[u8]) -> Result<usize, HidError> {
                panic!("unexpected write")
            }
            fn read_timeout(&mut self, _: Duration) -> Result<Option<Vec<u8>>, HidError> {
                panic!("unexpected read")
            }
        }
        for name in ["get_mic_emulations", "get_trim_configs"] {
            for address in [1, 2, 255] {
                assert!(matches!(
                    run_read_only_query(
                        &mut NoIo,
                        &mut protocol(),
                        name,
                        Some(address),
                        Duration::from_millis(2)
                    ),
                    Err(GetError::Protocol(ProtoError::InvalidAddress(_)))
                ));
                assert!(matches!(
                    protocol().decode_get_response_at(name, Some(address), &[]),
                    Err(ProtoError::InvalidAddress(_))
                ));
            }
        }
    }

    #[test]
    fn device_config_gets_preserve_raw_words_and_feature_payload_with_bounded_diagnostics() {
        for (name, ext2, ext3, body) in [
            ("get_panning_law", 18, 0, vec![255]),
            (
                "get_daw_mode",
                19,
                0,
                [1u32.to_le_bytes(), u32::MAX.to_le_bytes()].concat(),
            ),
            ("get_feature_mask", 17, 1, vec![255; 200]),
        ] {
            let raw = response(ext2, ext3, &body);
            let mut transport = io(vec![response(ext2, ext3 + 1, &body), raw.clone()]);
            let reply = run_read_only_query(
                &mut transport,
                &mut protocol(),
                name,
                None,
                Duration::from_millis(20),
            )
            .unwrap();
            assert_eq!(reply.raw_response, raw);
            assert_eq!(reply.diagnostics.identity_mismatches, 1);
            assert_eq!(transport.writes.len(), 1);
            let Value::Object(fields) = reply.value else {
                panic!()
            };
            match name {
                "get_panning_law" => assert_eq!(fields["panning"].as_u64(), Some(255)),
                "get_daw_mode" => {
                    assert_eq!(fields["split_point"].as_u64(), Some(u64::from(u32::MAX)))
                }
                _ => assert!(matches!(&fields["payload"],Value::Array(bytes) if bytes.len()==200)),
            }
            let mut short = io(vec![response(ext2, ext3, &body[..body.len() - 1])]);
            assert!(matches!(
                run_read_only_query(
                    &mut short,
                    &mut protocol(),
                    name,
                    None,
                    Duration::from_millis(20)
                ),
                Err(GetError::Protocol(ProtoError::Bitpack(_)))
            ));
        }
    }

    #[test]
    fn actual_device_config_survey_frames_accept_two_reads_and_reject_flagged_daw() {
        let panning = include_bytes!("../../../devices/discrete4/captures/device-config-get-verification-20261021T144513Z/00-get_panning_law-0-response.bin");
        let feature = include_bytes!("../../../devices/discrete4/captures/device-config-get-verification-20261021T144513Z/remaining-feature-mask/00-get_feature_mask-1-response.bin");
        let rejected = include_bytes!("../../../devices/discrete4/captures/device-config-get-verification-20261021T144513Z/01-get_daw_mode-0-response.bin");
        for (name, raw) in [("get_panning_law", panning), ("get_feature_mask", feature)] {
            let mut transport = io(vec![raw.to_vec()]);
            let reply = run_read_only_query(
                &mut transport,
                &mut protocol(),
                name,
                None,
                Duration::from_millis(20),
            )
            .unwrap();
            assert_eq!(reply.raw_response, raw);
            assert_eq!(transport.writes.len(), 1);
        }
        // Some HID stacks prepend report ID zero. Neither form may turn the
        // captured rejection's zero padding into a successful DAW value.
        for raw in [rejected.to_vec(), [vec![0], rejected.to_vec()].concat()] {
            let mut transport = io(vec![raw, response(19, 0, &[1; 8])]);
            let error = run_read_only_query(
                &mut transport,
                &mut protocol(),
                "get_daw_mode",
                None,
                Duration::from_millis(20),
            )
            .unwrap_err();
            assert!(matches!(
                error,
                GetError::Protocol(ProtoError::RejectedGetResponse {
                    command: 0x8000_0075,
                    ext2: 0x8000_0013,
                    ext3: 0,
                    ..
                })
            ));
            assert!(error.to_string().contains("body is not valid state"));
            assert_eq!(transport.writes.len(), 1);
            assert_eq!(transport.input.len(), 1, "rejection is terminal, no retry");
            assert_eq!(transport.forwarded, 0);
        }
    }

    #[test]
    fn full_header_words_and_unrelated_rejections_cannot_alias_the_expected_get() {
        let valid = response(19, 0, &[0; 8]);
        let mut frames = Vec::new();
        // Low bytes alone used to match all four of these malformed headers.
        for offset in [0, 4, 8, 12] {
            let mut alias = valid.clone();
            alias[offset + 1] = 1;
            frames.push(alias);
        }
        let mut unrelated = response(0x8000_0012, 0, &[0; 8]);
        unrelated[..4].copy_from_slice(&0x8000_0075u32.to_le_bytes());
        frames.push(unrelated);
        frames.push(valid.clone());
        let mut transport = io(frames);
        let reply = run_read_only_query(
            &mut transport,
            &mut protocol(),
            "get_daw_mode",
            None,
            Duration::from_millis(20),
        )
        .unwrap();
        assert_eq!(reply.raw_response, valid);
        assert_eq!(reply.diagnostics.identity_mismatches, 5);
        assert_eq!(reply.diagnostics.received_frames, 6);
        assert_eq!(transport.writes.len(), 1);
    }

    #[test]
    fn device_config_address_aliases_and_parameterized_gets_fail_before_any_io() {
        struct NoIo;
        impl QualificationIo for NoIo {
            fn write_report(&mut self, _: &[u8]) -> Result<usize, HidError> {
                panic!("unexpected hardware output")
            }
            fn read_timeout(&mut self, _: Duration) -> Result<Option<Vec<u8>>, HidError> {
                panic!("unexpected hardware input")
            }
        }
        for (name, address) in [
            ("get_panning_law", 1),
            ("get_daw_mode", 1),
            ("get_feature_mask", 0),
            ("get_feature_mask", 2),
            ("get_feature_mask", 3),
        ] {
            assert!(matches!(
                run_read_only_query(
                    &mut NoIo,
                    &mut protocol(),
                    name,
                    Some(address),
                    Duration::from_millis(2)
                ),
                Err(GetError::Protocol(ProtoError::InvalidAddress(_)))
            ));
            assert!(matches!(
                protocol().decode_get_response_at(name, Some(address), &[]),
                Err(ProtoError::InvalidAddress(_))
            ));
        }
        for name in [
            "get_cmd_set_assignment",
            "get_guitar_amp_configs",
            "get_guitar_cab_configs",
            "get_ssl4kbus_conf",
            "get_ssl4kstrip_conf",
        ] {
            assert!(matches!(
                run_read_only_query(
                    &mut NoIo,
                    &mut protocol(),
                    name,
                    None,
                    Duration::from_millis(2)
                ),
                Err(GetError::Protocol(ProtoError::UnsupportedGetParameters(_)))
            ));
        }
    }
}
