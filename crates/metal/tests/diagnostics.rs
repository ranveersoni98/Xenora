// SPDX-License-Identifier: GPL-3.0-or-later

//! Verification of the native diagnostics modules against synthetic data.
//!
//! Every test here asserts structured output (decoded values, exact report
//! text, error variants), never merely that a call returns. The real-device
//! tests at the bottom run only with the `gpu-tests` feature on Apple Silicon;
//! without it they are `#[ignore]`d with a reason. The verification harness at
//! the end reports which diagnostics are device-verified and which are
//! CPU-verified in the current build.
//!
//! Modules covered:
//! - `encoder_status`: synthetic `MTLCommandBufferEncoderInfo` records.
//! - `counter_sampling`: synthetic resolved counter payloads.
//! - `log_state`: synthetic log-handler and `MTLFunctionLog` records.
//! - `function_constants`: canonical encoding and specialization key.
//! - `pipeline_data_set`: manifest round-trip and serialize decision.
//! - `timeline`: generation replacement through the public epoch-chain
//!   simulation surface (`FenceEpochChain` + `TimelineSharedEvent`).

// ---------------------------------------------------------------------------
// encoder_status
// ---------------------------------------------------------------------------

mod encoder_status {
    use xenora_metal::encoder_status::{
        CommandBufferFailure, EncoderExecutionState, EncoderStatus, ReportLimits, failure_summary,
    };

    fn status(label: &str, state: EncoderExecutionState, signposts: &[&str]) -> EncoderStatus {
        EncoderStatus {
            label: label.to_string(),
            state,
            signposts: signposts
                .iter()
                .map(|signpost| (*signpost).to_string())
                .collect(),
        }
    }

    #[test]
    fn sdk_states_round_trip_and_only_failure_states_rank_a_culprit() {
        // Raw values come from `MTLCommandEncoderErrorState`.
        let table = [
            (0isize, EncoderExecutionState::Unknown, "unknown"),
            (1, EncoderExecutionState::Completed, "completed"),
            (2, EncoderExecutionState::Affected, "affected"),
            (3, EncoderExecutionState::Pending, "not-started"),
            (4, EncoderExecutionState::Faulted, "faulted"),
        ];
        for (raw, state, name) in table {
            assert_eq!(EncoderExecutionState::from_raw(raw), state);
            assert_eq!(state.raw(), raw);
            assert_eq!(state.name(), name);
        }
        // Values outside the SDK enum are unknown, never a neighbouring state.
        assert_eq!(
            EncoderExecutionState::from_raw(5),
            EncoderExecutionState::Unknown
        );
        assert_eq!(
            EncoderExecutionState::from_raw(-1),
            EncoderExecutionState::Unknown
        );
        assert!(!EncoderExecutionState::Completed.is_failure());
        assert!(!EncoderExecutionState::Unknown.is_failure());
        for state in [
            EncoderExecutionState::Affected,
            EncoderExecutionState::Pending,
            EncoderExecutionState::Faulted,
        ] {
            assert!(state.is_failure(), "{state:?}");
        }
    }

    #[test]
    fn failing_encoder_prefers_faulted_then_affected_then_not_started() {
        let failure = CommandBufferFailure {
            description: "GPU fault".to_string(),
            encoders: vec![
                status("upload", EncoderExecutionState::Completed, &[]),
                status("pass-a", EncoderExecutionState::Pending, &[]),
                status("pass-b", EncoderExecutionState::Affected, &[]),
                status("pass-c", EncoderExecutionState::Faulted, &[]),
            ],
            reported_encoders: 4,
        };
        let (index, encoder) = failure.failing_encoder().expect("a failed encoder");
        assert_eq!((index, encoder.label.as_str()), (3, "pass-c"));

        // No faulted encoder: affected outranks an encoder that never started.
        let affected = CommandBufferFailure {
            encoders: vec![
                status("pass-a", EncoderExecutionState::Pending, &[]),
                status("pass-b", EncoderExecutionState::Affected, &[]),
            ],
            ..failure
        };
        let (index, encoder) = affected.failing_encoder().expect("a failed encoder");
        assert_eq!((index, encoder.label.as_str()), (1, "pass-b"));

        // A clean buffer blames nobody.
        let clean = CommandBufferFailure {
            description: "ok".to_string(),
            encoders: vec![
                status("pass", EncoderExecutionState::Completed, &[]),
                status("tick", EncoderExecutionState::Unknown, &[]),
            ],
            reported_encoders: 2,
        };
        assert!(clean.failing_encoder().is_none());
    }

    #[test]
    fn summary_is_an_exact_structured_report() {
        let failure = CommandBufferFailure {
            description: "Execution failed on pass".to_string(),
            encoders: vec![
                status("upload", EncoderExecutionState::Completed, &[]),
                status(
                    "xenora.draw",
                    EncoderExecutionState::Faulted,
                    &["before draw 3", "after bind"],
                ),
            ],
            reported_encoders: 2,
        };
        let report = failure.summary(&ReportLimits::default());
        assert_eq!(
            report,
            concat!(
                "command buffer failed: Execution failed on pass\n",
                "encoders: 2 reported, 2 kept\n",
                "failing encoder: [1] state=faulted label=\"xenora.draw\"\n",
                "[0] state=completed signposts=0 label=\"upload\"\n",
                "[1] state=faulted signposts=2 label=\"xenora.draw\"\n",
                "  - \"before draw 3\"\n",
                "  - \"after bind\"\n",
            )
        );
    }

    #[test]
    fn summary_without_encoder_info_still_names_the_error() {
        let failure = CommandBufferFailure {
            description: "Out of memory".to_string(),
            encoders: Vec::new(),
            reported_encoders: 0,
        };
        let report = failure.summary(&ReportLimits::default());
        assert_eq!(
            report,
            "command buffer failed: Out of memory\nencoders: 0 reported, 0 kept\n"
        );
        assert!(!report.contains("failing encoder"));
    }

    #[test]
    fn summary_distinguishes_reported_from_kept_encoders() {
        let failure = CommandBufferFailure {
            description: "many".to_string(),
            encoders: (0..5)
                .map(|index| status(&format!("e{index}"), EncoderExecutionState::Completed, &[]))
                .collect(),
            reported_encoders: 9,
        };
        let limits = ReportLimits {
            max_encoders: 3,
            ..ReportLimits::default()
        };
        let report = failure.summary(&limits);
        assert!(report.contains("encoders: 9 reported, 3 kept"), "{report}");
        assert!(report.contains("[0] state=completed"), "{report}");
        assert!(report.contains("[2] state=completed"), "{report}");
        assert!(!report.contains("[3] state=completed"), "{report}");
        assert!(report.contains("... 2 more encoders"), "{report}");
    }

    #[test]
    fn summary_never_exceeds_the_total_budget() {
        let failure = CommandBufferFailure {
            description: "x".repeat(10_000),
            encoders: (0..100)
                .map(|index| {
                    status(
                        &format!("encoder-{index}-{}", "y".repeat(1_000)),
                        EncoderExecutionState::Faulted,
                        &[&"z".repeat(1_000), "short"],
                    )
                })
                .collect(),
            reported_encoders: 100,
        };
        for limit in [0usize, 1, 7, 64, 1_000, 8 * 1024] {
            let limits = ReportLimits {
                max_total_bytes: limit,
                ..ReportLimits::default()
            };
            let report = failure.summary(&limits);
            assert!(
                report.len() <= limit,
                "report of {} bytes exceeds limit {limit}",
                report.len()
            );
        }
    }

    #[test]
    fn summary_honours_per_field_limits_and_flattens_control_characters() {
        let failure = CommandBufferFailure {
            description: "line\nbreak".to_string(),
            encoders: vec![status(
                "a\tb",
                EncoderExecutionState::Faulted,
                &["one", "two", "three"],
            )],
            reported_encoders: 1,
        };
        let limits = ReportLimits {
            max_label_bytes: 8,
            max_signposts: 2,
            max_signpost_bytes: 2,
            ..ReportLimits::default()
        };
        let report = failure.summary(&limits);
        assert!(
            report.contains("command buffer failed: line break"),
            "{report}"
        );
        assert!(report.contains("label=\"a b\""), "{report}");
        assert!(!report.contains('\t'), "{report}");
        assert!(!report.contains('\r'), "{report}");
        assert!(report.contains("signposts=3"), "{report}");
        assert!(report.contains("  - \"on\""), "{report}");
        assert!(report.contains("  - \"tw\""), "{report}");
        assert!(!report.contains("three"), "{report}");
        assert!(report.contains("... 1 more signposts"), "{report}");
    }

    /// The one encoder-status path this suite cannot exercise: extracting
    /// encoder info from a *failing* command buffer. Forcing a deterministic
    /// GPU fault, and relying on Metal attaching `MTLCommandBufferEncoderInfo`
    /// to it, is not something a correctness suite should do, so the real
    /// `NSError.userInfo` extraction stays device-only and unverified here.
    /// What is verifiable on the CPU is the fallback report used when no
    /// encoder info is attached; the structured parsing itself is covered by
    /// the synthetic `CommandBufferFailure` tests above.
    #[test]
    fn failing_command_buffer_extraction_is_documented_and_cpu_verified() {
        let report = failure_summary(None, "no encoder info attached", &ReportLimits::default());
        assert_eq!(report, "command buffer failed: no encoder info attached");
        super::record_verified(
            "failing_command_buffer_extraction_is_documented_and_cpu_verified",
            super::Verification::Cpu,
        );
    }
}

// ---------------------------------------------------------------------------
// counter_sampling
// ---------------------------------------------------------------------------

mod counter_sampling {
    use xenora_metal::counter_sampling::{
        COUNTER_SET_PREFERENCE, CounterError, CounterSamplingAvailability, CounterSet,
        MTL_COUNTER_DONT_SAMPLE, MTL_COUNTER_ERROR_VALUE, PassSampleIndices, PassTiming,
        SampleIndexPair, SamplePlan, SamplingPoint, SamplingRoute, StageUtilizationSample,
        StatisticSample, TimestampSample, decode_stage_utilization_samples,
        decode_statistic_samples, decode_timestamp_samples, select_counter_set,
    };

    /// Resolved counter data is an array of `uint64_t` in native byte order.
    fn payload(values: &[u64]) -> Vec<u8> {
        values
            .iter()
            .flat_map(|value| value.to_ne_bytes())
            .collect()
    }

    #[test]
    fn timestamp_payload_decodes_values_and_error_flags() {
        let samples =
            decode_timestamp_samples(&payload(&[100, 250, MTL_COUNTER_ERROR_VALUE])).unwrap();
        assert_eq!(
            samples,
            vec![
                TimestampSample { timestamp: 100 },
                TimestampSample { timestamp: 250 },
                TimestampSample {
                    timestamp: MTL_COUNTER_ERROR_VALUE
                },
            ]
        );
        assert!(!samples[0].has_error_value());
        assert!(!samples[1].has_error_value());
        assert!(samples[2].has_error_value());
        assert_eq!(MTL_COUNTER_ERROR_VALUE, u64::MAX);
        assert!(decode_timestamp_samples(&[]).unwrap().is_empty());
    }

    #[test]
    fn stage_utilization_payload_decodes_every_field_and_flags_any_error() {
        let samples =
            decode_stage_utilization_samples(&payload(&[10, 20, 30, 40, 50, 60])).unwrap();
        assert_eq!(
            samples,
            vec![StageUtilizationSample {
                total_cycles: 10,
                vertex_cycles: 20,
                tessellation_cycles: 30,
                post_tessellation_vertex_cycles: 40,
                fragment_cycles: 50,
                render_target_cycles: 60,
            }]
        );
        assert!(!samples[0].has_error_value());

        // Any single counter being the error sentinel marks the sample.
        for errored_word in 0..6 {
            let mut words = [1, 2, 3, 4, 5, 6];
            words[errored_word] = MTL_COUNTER_ERROR_VALUE;
            let decoded = decode_stage_utilization_samples(&payload(&words)).unwrap();
            assert!(
                decoded[0].has_error_value(),
                "word {errored_word} error not flagged"
            );
        }
    }

    #[test]
    fn statistic_payload_decodes_every_field_and_flags_any_error() {
        let samples = decode_statistic_samples(&payload(&[1, 2, 3, 4, 5, 6, 7, 8])).unwrap();
        assert_eq!(
            samples,
            vec![StatisticSample {
                tessellation_input_patches: 1,
                vertex_invocations: 2,
                post_tessellation_vertex_invocations: 3,
                clipper_invocations: 4,
                clipper_primitives_out: 5,
                fragment_invocations: 6,
                fragments_passed: 7,
                compute_kernel_invocations: 8,
            }]
        );
        assert!(!samples[0].has_error_value());

        for errored_word in 0..8 {
            let mut words = [1u64, 2, 3, 4, 5, 6, 7, 8];
            words[errored_word] = MTL_COUNTER_ERROR_VALUE;
            let decoded = decode_statistic_samples(&payload(&words)).unwrap();
            assert!(
                decoded[0].has_error_value(),
                "word {errored_word} error not flagged"
            );
        }
    }

    #[test]
    fn truncated_payloads_report_the_exact_lengths() {
        assert_eq!(
            decode_timestamp_samples(&[0; 7]),
            Err(CounterError::TruncatedResolvedData { len: 7, stride: 8 })
        );
        assert_eq!(
            decode_stage_utilization_samples(&[0; 49]),
            Err(CounterError::TruncatedResolvedData {
                len: 49,
                stride: 48
            })
        );
        assert_eq!(
            decode_statistic_samples(&[0; 65]),
            Err(CounterError::TruncatedResolvedData {
                len: 65,
                stride: 64
            })
        );
    }

    #[test]
    fn sample_plans_pair_passes_and_reject_impossible_counts() {
        assert_eq!(SamplePlan::new(0), Err(CounterError::ZeroSampleCount));
        assert_eq!(SamplePlan::new(3), Err(CounterError::OddSampleCount(3)));
        let plan = SamplePlan::new(6).unwrap();
        assert_eq!((plan.sample_count(), plan.pass_count()), (6, 3));
        assert_eq!(plan.pass(0).unwrap(), SampleIndexPair { begin: 0, end: 1 });
        assert_eq!(plan.pass(2).unwrap(), SampleIndexPair { begin: 4, end: 5 });
        assert_eq!(plan.pass(2).unwrap().resolve_range(), 4..=5);
        assert_eq!(
            plan.pass(3),
            Err(CounterError::PassOutOfRange {
                pass: 3,
                pass_count: 3
            })
        );
    }

    #[test]
    fn pass_attachment_uses_outer_boundaries_and_detach_takes_nothing() {
        let indices = PassSampleIndices::whole_pass(SampleIndexPair { begin: 4, end: 5 });
        assert_eq!(
            indices,
            PassSampleIndices {
                start_of_vertex: 4,
                end_of_vertex: MTL_COUNTER_DONT_SAMPLE,
                start_of_fragment: MTL_COUNTER_DONT_SAMPLE,
                end_of_fragment: 5,
            }
        );
        assert!(indices.is_attached());
        assert!(!PassSampleIndices::DETACHED.is_attached());
        assert_eq!(MTL_COUNTER_DONT_SAMPLE, usize::MAX);
    }

    #[test]
    fn counter_set_selection_follows_the_documented_preference() {
        assert_eq!(COUNTER_SET_PREFERENCE[0], CounterSet::StageUtilization);
        assert_eq!(
            select_counter_set(&[CounterSet::Statistic, CounterSet::StageUtilization]),
            Some(CounterSet::StageUtilization)
        );
        assert_eq!(
            select_counter_set(&[CounterSet::Statistic, CounterSet::Timestamp]),
            Some(CounterSet::Timestamp)
        );
        assert_eq!(select_counter_set(&[]), None);
        assert_eq!(CounterSet::Timestamp.sample_stride(), 8);
        assert_eq!(CounterSet::StageUtilization.sample_stride(), 48);
        assert_eq!(CounterSet::Statistic.sample_stride(), 64);
        assert_eq!(CounterSet::Timestamp.sample_buffer_bytes(4), Some(32));
        assert_eq!(CounterSet::Statistic.sample_buffer_bytes(usize::MAX), None);
    }

    #[test]
    fn availability_gates_the_render_route() {
        let none = CounterSamplingAvailability::default();
        assert_eq!(none.render_route(), SamplingRoute::Unsupported);
        assert!(!none.supports(SamplingPoint::StageBoundary));
        assert!(!none.compute_supported());

        let draw_only = CounterSamplingAvailability {
            has_counter_sets: true,
            draw_boundary: true,
            ..CounterSamplingAvailability::default()
        };
        assert_eq!(draw_only.render_route(), SamplingRoute::RenderEncoder);
        assert!(!draw_only.compute_supported());

        let stage = CounterSamplingAvailability {
            has_counter_sets: true,
            stage_boundary: true,
            ..CounterSamplingAvailability::default()
        };
        assert_eq!(stage.render_route(), SamplingRoute::RenderPassAttachment);

        let full = CounterSamplingAvailability {
            has_counter_sets: true,
            stage_boundary: true,
            draw_boundary: true,
            dispatch_boundary: true,
            tile_dispatch_boundary: true,
            blit_boundary: true,
        };
        assert!(full.supports(SamplingPoint::TileDispatchBoundary));
        assert!(full.compute_supported());
        assert!(full.blit_supported());
    }

    #[test]
    fn pass_timing_subtracts_only_valid_ordered_pairs() {
        let begin = TimestampSample { timestamp: 100 };
        let end = TimestampSample { timestamp: 250 };
        let timing = PassTiming::new(begin, end);
        assert_eq!(
            (timing.begin_ticks, timing.end_ticks),
            (Some(100), Some(250))
        );
        assert_eq!(timing.elapsed_ticks(), Some(150));
        assert_eq!(PassTiming::new(begin, begin).elapsed_ticks(), Some(0));
        assert_eq!(PassTiming::new(end, begin).elapsed_ticks(), None);
        let errored = PassTiming::new(
            begin,
            TimestampSample {
                timestamp: MTL_COUNTER_ERROR_VALUE,
            },
        );
        assert_eq!(errored.end_ticks, None);
        assert_eq!(errored.elapsed_ticks(), None);
    }
}

// ---------------------------------------------------------------------------
// log_state
// ---------------------------------------------------------------------------

mod log_state {
    use xenora_metal::log_state::{
        DebugLocation, FunctionLogRecord, FunctionLogType, LogLevel, LogMessage,
        LogStateDescriptor, LogStateError, MIN_LOG_BUFFER_SIZE, RawFunctionLog, UnknownLogLevel,
    };

    #[test]
    fn levels_round_trip_and_reject_out_of_range_values() {
        for (raw, level, name) in [
            (0isize, LogLevel::Undefined, "undefined"),
            (1, LogLevel::Debug, "debug"),
            (2, LogLevel::Info, "info"),
            (3, LogLevel::Notice, "notice"),
            (4, LogLevel::Error, "error"),
            (5, LogLevel::Fault, "fault"),
        ] {
            assert_eq!(LogLevel::from_raw(raw), Some(level));
            assert_eq!(level.raw(), raw);
            assert_eq!(level.name(), name);
            assert_eq!(LogLevel::parse(&name.to_uppercase()), Some(level));
        }
        assert_eq!(LogLevel::from_raw(6), None);
        assert_eq!(LogLevel::from_raw(-1), None);
        assert_eq!(LogLevel::parse("warn"), None);
        assert_eq!(LogLevel::parse(""), None);
    }

    #[test]
    fn descriptor_validates_the_documented_minimum() {
        let under = LogStateDescriptor {
            level: LogLevel::Error,
            buffer_size: MIN_LOG_BUFFER_SIZE - 1,
        };
        assert_eq!(
            under.validate(),
            Err(LogStateError::BelowMinimum {
                requested: MIN_LOG_BUFFER_SIZE - 1,
                minimum: MIN_LOG_BUFFER_SIZE,
            })
        );
        assert_eq!(under.validate().unwrap_err().sdk_code(), 1);
        assert!(under.validate().unwrap_err().to_string().contains("1024"));

        let exact = LogStateDescriptor::with_minimum_buffer(LogLevel::Notice);
        assert_eq!(exact.validate(), Ok(()));
        assert!(!exact.admits(LogLevel::Info));
        assert!(exact.admits(LogLevel::Notice));
        assert!(exact.admits(LogLevel::Fault));

        let too_large = LogStateDescriptor {
            level: LogLevel::Error,
            buffer_size: isize::MAX as usize + 1,
        };
        assert!(matches!(
            too_large.validate(),
            Err(LogStateError::ExceedsInteger { .. })
        ));
    }

    #[test]
    fn handler_messages_decode_nullables_and_render_canonically() {
        let full = LogMessage::decode(
            Some("com.apple.Metal"),
            Some("validation"),
            4,
            "invalid binding",
        )
        .unwrap();
        assert_eq!(
            full,
            LogMessage {
                subsystem: Some("com.apple.Metal".to_string()),
                category: Some("validation".to_string()),
                level: LogLevel::Error,
                message: "invalid binding".to_string(),
            }
        );
        assert_eq!(
            full.render(),
            "com.apple.Metal/validation [error] invalid binding"
        );

        let subsystem_only = LogMessage::decode(Some("xenora"), None, 2, "compiled").unwrap();
        assert_eq!(subsystem_only.render(), "xenora [info] compiled");
        let category_only = LogMessage::decode(None, Some("gpu"), 1, "hello").unwrap();
        assert_eq!(category_only.render(), "gpu [debug] hello");
        let bare = LogMessage::decode(None, None, 1, "hello").unwrap();
        assert_eq!(bare.render(), "[debug] hello");

        // An unknown level is reported, never folded into a neighbour.
        assert_eq!(
            LogMessage::decode(None, None, 42, "future"),
            Err(UnknownLogLevel(42))
        );
    }

    #[test]
    fn function_log_records_decode_and_choose_an_origin() {
        let record = FunctionLogRecord::decode(RawFunctionLog {
            log_type: 0,
            encoder_label: Some("compute-pass".to_string()),
            function_name: Some("xenora_kernel".to_string()),
            debug_location: Some(DebugLocation {
                function_name: Some("xenora_kernel".to_string()),
                url: Some("file:///shaders/xenora.msl".to_string()),
                line: 42,
                column: 7,
            }),
        });
        assert_eq!(record.log_type, FunctionLogType::Validation);
        assert_eq!(record.origin(), "compute-pass");
        let location = record.debug_location.as_ref().unwrap();
        assert_eq!((location.line, location.column), (42, 7));

        // The origin falls back encoder -> function -> debug location.
        let mut fallback = FunctionLogRecord::decode(RawFunctionLog {
            function_name: Some("kernel_a".to_string()),
            ..RawFunctionLog::default()
        });
        assert_eq!(fallback.origin(), "kernel_a");
        fallback.function_name = None;
        fallback.debug_location = Some(DebugLocation {
            function_name: Some("kernel_b".to_string()),
            ..DebugLocation::default()
        });
        assert_eq!(fallback.origin(), "kernel_b");

        // Unknown log types keep their raw value; absent optionals stay None.
        let sparse = FunctionLogRecord::decode(RawFunctionLog {
            log_type: 9,
            ..RawFunctionLog::default()
        });
        assert_eq!(sparse.log_type, FunctionLogType::Unknown(9));
        assert_eq!(sparse.log_type.raw(), 9);
        assert_eq!(sparse.origin(), "unknown");
        assert!(sparse.encoder_label.is_none());
        assert!(sparse.debug_location.is_none());
    }
}

// ---------------------------------------------------------------------------
// function_constants
// ---------------------------------------------------------------------------

mod function_constants {
    use xenora_metal::function_constants::{
        ConstantType, ConstantValue, FunctionConstantValues, half_bits_from_f32,
    };

    const DOMAIN: &[u8] = b"xenora-function-constants-v1\0";
    const FNV_OFFSET: u128 = 0x6c62_272e_07bb_0142_62b8_2175_6295_c58d;
    const FNV_PRIME: u128 = 0x0000_0000_0100_0000_0000_0000_0000_013b;

    /// Independent FNV-1a 128 over the bytes, written from the documented
    /// algorithm rather than calling the module's hasher.
    fn fnv1a_128(bytes: &[u8]) -> u128 {
        let mut hash = FNV_OFFSET;
        for &byte in bytes {
            hash ^= u128::from(byte);
            hash = hash.wrapping_mul(FNV_PRIME);
        }
        hash
    }

    #[test]
    fn canonical_encoding_is_versioned_indexed_and_type_tagged() {
        let values = FunctionConstantValues::new()
            .with(2, ConstantValue::Bool(true))
            .with(0, ConstantValue::U32(0x0102_0304))
            .with(1, ConstantValue::Half(0x3c00));

        let mut expected = Vec::new();
        expected.extend_from_slice(DOMAIN);
        expected.extend_from_slice(&3u64.to_le_bytes());
        expected.extend_from_slice(&0u64.to_le_bytes());
        expected.push(7); // ConstantType::U32 tag
        expected.extend_from_slice(&0x0102_0304u32.to_le_bytes());
        expected.extend_from_slice(&1u64.to_le_bytes());
        expected.push(11); // ConstantType::Half tag
        expected.extend_from_slice(&0x3c00u16.to_le_bytes());
        expected.extend_from_slice(&2u64.to_le_bytes());
        expected.push(1); // ConstantType::Bool tag
        expected.push(1);

        // Insertion order does not matter: entries encode in ascending index.
        assert_eq!(values.encoded(), expected);
        let same = FunctionConstantValues::new()
            .with(0, ConstantValue::U32(0x0102_0304))
            .with(1, ConstantValue::Half(0x3c00))
            .with(2, ConstantValue::Bool(true));
        assert_eq!(same.encoded(), expected);
    }

    #[test]
    fn specialization_key_is_fnv1a_128_of_the_encoding() {
        let empty = FunctionConstantValues::new();
        assert_eq!(
            empty.specialization_key().bits(),
            fnv1a_128(&empty.encoded())
        );
        assert_eq!(
            empty.specialization_key().hex(),
            format!("{:032x}", empty.specialization_key().bits())
        );

        let values = FunctionConstantValues::new()
            .with(0, ConstantValue::I32(-7))
            .with(1, ConstantValue::f32(-1.5));
        let expected = fnv1a_128(&values.encoded());
        assert_eq!(values.specialization_key().bits(), expected);
        assert_eq!(
            values.specialization_key().hex(),
            format!("{expected:032x}")
        );
        assert_eq!(values.specialization_key().hex().len(), 32);

        // Type, index and value each change the key.
        let mut keys = vec![
            FunctionConstantValues::new()
                .with(0, ConstantValue::U32(0))
                .specialization_key(),
            FunctionConstantValues::new()
                .with(0, ConstantValue::F32(0))
                .specialization_key(),
            FunctionConstantValues::new()
                .with(1, ConstantValue::U32(0))
                .specialization_key(),
            FunctionConstantValues::new()
                .with(0, ConstantValue::U32(1))
                .specialization_key(),
        ];
        keys.sort();
        keys.dedup();
        assert_eq!(keys.len(), 4);
    }

    #[test]
    fn builder_is_indexed_and_last_write_wins() {
        let mut values = FunctionConstantValues::new();
        assert_eq!(values.set(3, ConstantValue::U8(7)), None);
        assert_eq!(values.set(1, ConstantValue::I64(-2)), None);
        assert_eq!(
            values.set(3, ConstantValue::U8(9)),
            Some(ConstantValue::U8(7))
        );
        assert_eq!(values.len(), 2);
        assert_eq!(values.get(3), Some(ConstantValue::U8(9)));
        assert_eq!(
            values.iter().collect::<Vec<_>>(),
            vec![(1, ConstantValue::I64(-2)), (3, ConstantValue::U8(9))]
        );
        assert_eq!(values.remove(1), Some(ConstantValue::I64(-2)));
        values.clear();
        assert!(values.is_empty());
    }

    #[test]
    fn half_conversion_matches_known_bit_patterns() {
        let cases: &[(f32, u16)] = &[
            (0.0, 0x0000),
            (-0.0, 0x8000),
            (1.0, 0x3c00),
            (-2.0, 0xc000),
            (0.5, 0x3800),
            (65504.0, 0x7bff),
            (65520.0, 0x7c00),
            (f32::INFINITY, 0x7c00),
            (f32::NEG_INFINITY, 0xfc00),
            (f32::NAN, 0x7e00),
        ];
        for &(input, expected) in cases {
            assert_eq!(half_bits_from_f32(input), expected, "input {input:e}");
        }
        // A NaN payload never masquerades as a different NaN.
        assert_eq!(
            half_bits_from_f32(f32::from_bits(0x7fc0_1234)),
            half_bits_from_f32(f32::from_bits(0x7f80_0001))
        );
    }

    #[test]
    fn type_widths_and_metal_names_are_consistent() {
        let types = [
            ConstantType::Bool,
            ConstantType::I8,
            ConstantType::U8,
            ConstantType::I16,
            ConstantType::U16,
            ConstantType::I32,
            ConstantType::U32,
            ConstantType::I64,
            ConstantType::U64,
            ConstantType::F32,
            ConstantType::Half,
        ];
        let values = [
            ConstantValue::Bool(false),
            ConstantValue::I8(-1),
            ConstantValue::U8(1),
            ConstantValue::I16(-1),
            ConstantValue::U16(1),
            ConstantValue::I32(-1),
            ConstantValue::U32(1),
            ConstantValue::I64(-1),
            ConstantValue::U64(1),
            ConstantValue::f32(1.0),
            ConstantValue::Half(0x3c00),
        ];
        let mut names = Vec::new();
        for (ty, value) in types.iter().zip(values) {
            assert_eq!(value.constant_type(), *ty);
            let mut bytes = Vec::new();
            value.encode_into(&mut bytes);
            assert_eq!(bytes.len(), ty.size(), "{value:?}");
            assert!(ty.metal_type_name().starts_with("MTLDataType"));
            names.push(ty.metal_type_name());
        }
        names.sort_unstable();
        names.dedup();
        assert_eq!(names.len(), types.len());
    }
}

// ---------------------------------------------------------------------------
// pipeline_data_set
// ---------------------------------------------------------------------------

mod pipeline_data_set {
    use xenora_metal::pipeline_data_set::{
        DataSetConfiguration, DataSetError, DataSetIdentity, DataSetManifest, DataSetOutput,
        HoldReason, PipelineDescriptorKey, PipelineKind, SerializationCandidate,
        SerializationDecision, SerializationPolicy,
    };

    fn identity() -> DataSetIdentity {
        DataSetIdentity {
            configuration: DataSetConfiguration::all(),
            device_name: "Apple M4 Max".to_string(),
            os: (26, 0, 0),
            shader_validation: false,
            layout: DataSetIdentity::CURRENT_LAYOUT,
        }
    }

    #[test]
    fn descriptor_keys_are_typed_and_round_trip_through_canonical_bytes() {
        let content = [7u8; 32];
        let compute = PipelineDescriptorKey::compute(content, "main0");
        let render = PipelineDescriptorKey::render(content, "vs0", "fs0", &[28, 0, 1]);
        assert_eq!(compute.kind(), PipelineKind::Compute);
        assert_eq!(render.kind(), PipelineKind::Render);
        assert_ne!(compute, render);
        assert_eq!(
            PipelineDescriptorKey::from_canonical_bytes(compute.canonical_bytes()),
            Ok(compute.clone())
        );
        assert_eq!(
            PipelineDescriptorKey::from_canonical_bytes(&compute.canonical_bytes()[..4]),
            Err(DataSetError::Truncated)
        );
        let mut wrong_version = compute.canonical_bytes().to_vec();
        wrong_version[0] = 9;
        assert_eq!(
            PipelineDescriptorKey::from_canonical_bytes(&wrong_version),
            Err(DataSetError::UnsupportedDescriptorVersion(9))
        );
    }

    #[test]
    fn manifest_round_trips_and_rejects_corruption() {
        let identity = identity();
        let namespace = identity.namespace();
        assert!(namespace.starts_with("apple-m4-max-"), "{namespace}");
        assert!(namespace.contains("-macos26.0.0-val0-xpd1-"), "{namespace}");

        let content = [7u8; 32];
        let compute = PipelineDescriptorKey::compute(content, "main0");
        let render = PipelineDescriptorKey::render(content, "vs0", "fs0", &[28, 0, 1]);
        let mut manifest = DataSetManifest::new(identity.clone());
        assert!(manifest.is_empty());
        assert!(manifest.insert(render.clone()));
        assert!(!manifest.insert(render.clone()));
        assert!(manifest.insert(compute.clone()));
        assert_eq!(manifest.len(), 2);

        let encoded = manifest.encode().expect("manifest encodes");
        let decoded = DataSetManifest::decode(&encoded).expect("manifest decodes");
        assert_eq!(decoded, manifest);
        assert_eq!(decoded.identity(), &identity);
        assert!(decoded.contains(&compute));
        assert_eq!(
            decoded.descriptors().cloned().collect::<Vec<_>>(),
            vec![compute.clone(), render.clone()]
        );

        // A flipped body byte fails the trailing checksum.
        let mut corrupt = encoded.clone();
        corrupt[10] ^= 0xff;
        assert_eq!(
            DataSetManifest::decode(&corrupt),
            Err(DataSetError::ChecksumMismatch)
        );
        // Dropping the last checksum byte shifts the split and also fails.
        assert_eq!(
            DataSetManifest::decode(&encoded[..encoded.len() - 1]),
            Err(DataSetError::ChecksumMismatch)
        );
        assert_eq!(
            DataSetManifest::decode(b"nope"),
            Err(DataSetError::Truncated)
        );
    }

    #[test]
    fn manifest_merge_requires_identical_identity() {
        let content = [1u8; 32];
        let mut primary = DataSetManifest::new(identity());
        primary.insert(PipelineDescriptorKey::compute(content, "a"));
        let mut extra = DataSetManifest::new(identity());
        extra.insert(PipelineDescriptorKey::compute(content, "b"));
        assert_eq!(primary.merge(&extra), Ok(1));
        assert_eq!(primary.len(), 2);

        let mut different = DataSetManifest::new(DataSetIdentity {
            device_name: "Apple M5".to_string(),
            ..identity()
        });
        different.insert(PipelineDescriptorKey::compute(content, "c"));
        assert_eq!(
            primary.merge(&different),
            Err(DataSetError::IdentityMismatch)
        );
    }

    #[test]
    fn configuration_names_the_output_it_can_capture() {
        let descriptors = DataSetConfiguration::CAPTURE_DESCRIPTORS;
        let binaries = DataSetConfiguration::CAPTURE_BINARIES;
        assert!(descriptors.supports(DataSetOutput::PipelinesScript));
        assert!(!descriptors.supports(DataSetOutput::BinaryArchive));
        assert!(binaries.supports(DataSetOutput::BinaryArchive));
        assert!(!binaries.supports(DataSetOutput::PipelinesScript));
        assert_eq!(
            DataSetConfiguration::all().bits(),
            descriptors.bits() | binaries.bits()
        );
        assert_eq!(DataSetOutput::PipelinesScript.name(), "pipelines-script");
        assert_eq!(DataSetOutput::BinaryArchive.name(), "binary-archive");
    }

    #[test]
    fn serialize_decision_covers_every_branch_in_order() {
        let policy = SerializationPolicy {
            max_serialized_bytes: 1_000,
            min_new_descriptors: 2,
        };
        let mut candidate = SerializationCandidate {
            output: DataSetOutput::PipelinesScript,
            configuration: DataSetConfiguration::CAPTURE_DESCRIPTORS,
            new_descriptors: 2,
            total_descriptors: 5,
            persisted_descriptors: 3,
            estimated_serialized_bytes: 500,
        };
        assert_eq!(candidate.decide(&policy), SerializationDecision::Serialize);
        assert!(SerializationDecision::Serialize.should_serialize());

        candidate.configuration = DataSetConfiguration::CAPTURE_BINARIES;
        assert_eq!(
            candidate.decide(&policy),
            SerializationDecision::Hold(HoldReason::UnsupportedConfiguration)
        );
        candidate.configuration = DataSetConfiguration::all();
        candidate.new_descriptors = 0;
        assert_eq!(
            candidate.decide(&policy),
            SerializationDecision::Hold(HoldReason::NoNewDescriptors)
        );
        candidate.new_descriptors = 2;
        candidate.persisted_descriptors = 5;
        assert_eq!(
            candidate.decide(&policy),
            SerializationDecision::Hold(HoldReason::AlreadyPersisted)
        );
        candidate.persisted_descriptors = 3;
        candidate.new_descriptors = 1;
        assert_eq!(
            candidate.decide(&policy),
            SerializationDecision::Hold(HoldReason::BelowThreshold)
        );
        candidate.new_descriptors = 2;
        candidate.estimated_serialized_bytes = 1_001;
        assert_eq!(
            candidate.decide(&policy),
            SerializationDecision::Hold(HoldReason::OverBudget)
        );
        for reason in [
            HoldReason::UnsupportedConfiguration,
            HoldReason::NoNewDescriptors,
            HoldReason::AlreadyPersisted,
            HoldReason::BelowThreshold,
            HoldReason::OverBudget,
        ] {
            assert!(!reason.name().is_empty());
        }
    }
}

// ---------------------------------------------------------------------------
// timeline: generation replacement through the public simulation surface
// ---------------------------------------------------------------------------

mod timeline {
    use std::cell::Cell;
    use std::rc::Rc;

    use xenora_metal::timeline::{FenceEpochChain, MetalTimelineQueue, TimelineSharedEvent};

    /// Fake `MTLSharedEvent` standing in for the raw signaled value.
    #[derive(Clone, Debug)]
    struct FakeEvent(Rc<Cell<u64>>);

    impl FakeEvent {
        fn new(value: u64) -> Self {
            Self(Rc::new(Cell::new(value)))
        }

        fn is(&self, other: &Self) -> bool {
            Rc::ptr_eq(&self.0, &other.0)
        }
    }

    impl TimelineSharedEvent for FakeEvent {
        fn signaled_value(&self) -> u64 {
            self.0.get()
        }

        fn set_signaled_value(&self, value: u64) {
            self.0.set(value);
        }
    }

    fn land(targets: &[(FakeEvent, u64)]) {
        for (event, raw) in targets {
            event.set_signaled_value(*raw);
        }
    }

    #[test]
    fn queue_lanes_have_stable_distinct_labels() {
        assert_eq!(
            MetalTimelineQueue::ALL,
            [
                MetalTimelineQueue::Compute,
                MetalTimelineQueue::Render,
                MetalTimelineQueue::Copy
            ]
        );
        let mut labels: Vec<_> = MetalTimelineQueue::ALL
            .iter()
            .map(MetalTimelineQueue::label)
            .collect();
        assert_eq!(labels[0], "xenora.timeline.compute");
        labels.sort_unstable();
        labels.dedup();
        assert_eq!(labels.len(), 3);
    }

    #[test]
    fn lost_value_on_a_dead_generation_does_not_block_the_next_generation() {
        // Simulation only, mirroring the sentinel replacement: the old queue
        // signalled 4 and then died with 5 planned but never landed. The new
        // generation's first value is 5 and must signal in place (no
        // predecessor wait on the dead value), so completion advances to 5.
        let mut chain = FenceEpochChain::new(FakeEvent::new(0), 0);
        let old = chain
            .encode_signal(4, || panic!("in-place signal must not allocate"))
            .expect("old generation signals 4");
        land(&old);
        assert_eq!(chain.completed(), 4);

        // The dead generation reserved 5; it is never landed.
        assert!(!chain.wait_satisfied(5), "lost value stays unsatisfied");

        // New generation, first value 5: the chain has last target 4, so this
        // advances the same epoch in place and releases the wait.
        let replacement = chain
            .encode_signal(5, || {
                panic!("first value of a generation advances in place")
            })
            .expect("new generation first signal");
        land(&replacement);
        assert_eq!(chain.completed(), 5);
        assert!(chain.wait_satisfied(5));
    }

    #[test]
    fn rewound_generation_replaces_the_epoch_and_carries_waiters() {
        // Simulation only, mirroring a GPU rewind: the old epoch reached 5,
        // a rewind to 0 must allocate a fresh epoch (the queue generation is
        // replaced) and a wait registered before it must be carried to the
        // old event rather than passing on the stale 5.
        let mut chain = FenceEpochChain::new(FakeEvent::new(5), 5);
        assert_eq!(chain.completed(), 5);

        let stale_wait = chain.encode_wait(6).expect("waiter parks on epoch 0");
        let old_event = stale_wait.0.clone();

        let rewind = chain
            .encode_signal(0, || Some(FakeEvent::new(0)))
            .expect("rewind allocates a replacement epoch");
        assert_eq!(
            rewind[0].1, 1,
            "a GPU rewind epoch signals at raw value + offset 1"
        );
        land(&rewind);
        assert_eq!(
            chain.completed(),
            0,
            "the replacement epoch reports the new cycle"
        );
        assert_eq!(
            old_event.signaled_value(),
            5,
            "rewind must not release the pre-registered wait"
        );

        // The next signal pays the carried waiter on the superseded event.
        let next = chain
            .encode_signal(6, || panic!("rewound epoch advances in place"))
            .expect("gated signal 6");
        assert!(
            next.iter()
                .any(|(event, raw)| event.is(&old_event) && *raw == stale_wait.1),
            "signal must pay the carried waiter on the old event"
        );
        land(&next);
        assert!(old_event.signaled_value() >= stale_wait.1);
        assert!(chain.wait_satisfied(6));
        assert_eq!(chain.completed(), 6);
    }

    #[test]
    fn repeated_value_starts_a_new_epoch_instead_of_reusing_the_landed_one() {
        let mut chain = FenceEpochChain::new(FakeEvent::new(0), 0);
        let first = chain
            .encode_signal(1, || panic!("first signal advances in place"))
            .expect("signal 1");
        land(&first);
        assert_eq!(chain.completed(), 1);

        let repeat = chain
            .encode_signal(1, || Some(FakeEvent::new(0)))
            .expect("repeated signal allocates a fresh epoch");
        assert_eq!(repeat[0].1, 2, "offset-1 epoch signals at raw 2");
        assert!(
            !chain.wait_satisfied(1),
            "pending repeat epoch blocks the stale satisfied path"
        );
        let wait = chain
            .encode_wait(1)
            .expect("wait parks on the repeat epoch");
        assert!(wait.0.is(&repeat[0].0));
        land(&repeat);
        assert_eq!(chain.completed(), 1);
        assert!(chain.wait_satisfied(1));
    }
}

// ---------------------------------------------------------------------------
// Real-device tests (GPU). Ignored by default; never run as part of the CPU
// suite. Run explicitly on a machine with a Metal GPU.
// ---------------------------------------------------------------------------

#[cfg(all(target_arch = "aarch64", target_os = "macos"))]
mod gpu {
    use objc2_foundation::NSString;
    use objc2_metal::{
        MTLCommandBuffer, MTLCommandBufferDescriptor, MTLCommandBufferErrorOption,
        MTLCommandBufferStatus, MTLCommandEncoder, MTLCommandQueue, MTLDevice,
    };
    use xenora_metal::NativeCompute;
    use xenora_metal::encoder_status::ReportLimits;
    use xenora_metal::timeline::MetalTimelineQueue;

    #[test]
    #[cfg_attr(
        not(feature = "gpu-tests"),
        ignore = "requires a Metal GPU and the gpu-tests feature; run: cargo test -p xenora-metal --features gpu-tests --test diagnostics -- --ignored"
    )]
    fn encoder_status_reads_a_real_successful_command_buffer() {
        let compute = NativeCompute::new().expect("Metal device");
        let device = compute.device();
        let queue = device.newCommandQueue().expect("command queue");

        let descriptor = MTLCommandBufferDescriptor::new();
        descriptor.setErrorOptions(MTLCommandBufferErrorOption::EncoderExecutionStatus);
        let command = queue
            .commandBufferWithDescriptor(&descriptor)
            .expect("command buffer");

        let blit = command.blitCommandEncoder().expect("blit encoder");
        blit.setLabel(Some(&NSString::from_str("diagnostics.blit")));
        blit.endEncoding();

        command.commit();
        command.waitUntilCompleted();

        assert_eq!(command.status(), MTLCommandBufferStatus::Completed);
        assert!(command.error().is_none());
        // A successful buffer has no NSError, so extraction yields no report.
        assert!(
            xenora_metal::encoder_status::command_buffer_failure(
                &command,
                &ReportLimits::default()
            )
            .is_none()
        );
        super::record_verified(
            "encoder_status_reads_a_real_successful_command_buffer",
            super::Verification::Device,
        );
    }

    #[test]
    #[cfg_attr(
        not(feature = "gpu-tests"),
        ignore = "requires a Metal GPU and the gpu-tests feature; run: cargo test -p xenora-metal --features gpu-tests --test diagnostics -- --ignored"
    )]
    fn timeline_healthy_queues_keep_generation_zero_and_record_no_replacement() {
        let compute = NativeCompute::new().expect("Metal device");
        let timeline = compute.new_timeline_scheduler().expect("timeline");

        for queue in MetalTimelineQueue::ALL {
            assert_eq!(timeline.queue_generation(queue), 0);
            assert_eq!(timeline.completed_value(queue), 0);
        }
        assert!(timeline.take_queue_replacements().is_empty());
        assert!(
            timeline.check_suspect_queues().is_empty(),
            "a healthy queue is never replaced"
        );
        for queue in MetalTimelineQueue::ALL {
            assert_eq!(
                timeline.queue_generation(queue),
                0,
                "probing a healthy queue must not bump its generation"
            );
        }
        super::record_verified(
            "timeline_healthy_queues_keep_generation_zero_and_record_no_replacement",
            super::Verification::Device,
        );
    }
}

// ---------------------------------------------------------------------------
// Verification harness
// ---------------------------------------------------------------------------

/// What actually backed a diagnostic in this build.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum Verification {
    /// Runs against a real Metal device (`gpu-tests` on Apple Silicon).
    Device,
    /// Runs on the CPU against synthetic data in every build.
    Cpu,
    /// Not exercised in this build; the reason says why.
    Skipped(&'static str),
}

impl Verification {
    const fn label(self) -> &'static str {
        match self {
            Self::Device => "device",
            Self::Cpu => "cpu",
            Self::Skipped(_) => "skip",
        }
    }
}

/// How the device-only diagnostics are verified in this build.
fn device_verification() -> Verification {
    if !cfg!(all(target_arch = "aarch64", target_os = "macos")) {
        Verification::Skipped("requires an Apple Silicon Metal device")
    } else if !cfg!(feature = "gpu-tests") {
        Verification::Skipped("requires the gpu-tests feature")
    } else {
        Verification::Device
    }
}

/// The diagnostics that could touch a device, plus their stand-ins, in file
/// order. The pure-module tests are CPU-verified by construction and are
/// summarized by module name in the report.
fn diagnostic_inventory() -> Vec<(&'static str, Verification)> {
    let device = device_verification();
    vec![
        (
            "encoder_status_reads_a_real_successful_command_buffer",
            device,
        ),
        (
            "timeline_healthy_queues_keep_generation_zero_and_record_no_replacement",
            device,
        ),
        (
            "encoder_status_reads_a_real_failed_command_buffer",
            Verification::Skipped("cannot force a failing command buffer deterministically"),
        ),
        (
            "failing_command_buffer_extraction_is_documented_and_cpu_verified",
            Verification::Cpu,
        ),
    ]
}

/// Print what a test actually exercised when it finishes.
fn record_verified(name: &str, verification: Verification) {
    println!("[diagnostics] {name}: verified ({})", verification.label());
}

#[test]
fn verification_report_lists_device_and_cpu_diagnostics() {
    let inventory = diagnostic_inventory();
    let total = inventory.len();
    println!("[diagnostics] verification report (run with --nocapture)");
    let (mut device, mut cpu, mut skipped) = (0, 0, 0);
    for (name, verification) in inventory {
        match verification {
            Verification::Device => {
                device += 1;
                println!("  {:<6} {name}", verification.label());
            }
            Verification::Cpu => {
                cpu += 1;
                println!("  {:<6} {name}", verification.label());
            }
            Verification::Skipped(reason) => {
                skipped += 1;
                println!("  {:<6} {name} ({reason})", verification.label());
            }
        }
    }
    println!(
        "  cpu    pure modules: encoder_status, counter_sampling, log_state, \
         function_constants, pipeline_data_set, timeline"
    );
    println!("  totals: {device} device, {cpu} cpu, {skipped} skipped");
    // Every inventoried diagnostic is accounted for exactly once.
    assert_eq!(device + cpu + skipped, total);
}
