wire-protocol
=============

Records for ``crates/wire-protocol``: the Postcard frames between nodes,
gateway and fleet server, and the line-delimited hex framing of the UART field
link.

Written by an agent (Claude) on 2026-12-29 from the crate's code, its doc
comments and its tests. **No person has reviewed these records yet**: every
record says ``reviewed_by: none`` until someone does and changes it. They
describe what the code is meant to do today; they are not a safety or
security claim.

Requirements
------------

.. req:: Every frame starts with its wire version
   :id: WP-REQ-001
   :status: draft
   :reviewed_by: none
   :source: crates/wire-protocol/src/lib.rs (encode, version_of)
   :tests: lib::tests::golden_telemetry_packet_preserves_source_record_and_signed_value, lib::tests::golden_v2_ack_packet_layout

   ``encode`` writes version 1 as the first byte of ``Telemetry``,
   ``DesiredConfig`` and ``AppliedConfig`` frames, and version 2 as the first
   byte of ``Ack`` frames.

.. req:: Telemetry keeps its source node, record ID and signed value
   :id: WP-REQ-002
   :status: draft
   :reviewed_by: none
   :source: crates/wire-protocol/src/lib.rs (Reading)
   :tests: lib::tests::golden_telemetry_packet_preserves_source_record_and_signed_value, lib::uart::tests::golden_telemetry_line_round_trips

   Encoding and then decoding a ``Telemetry`` message returns the same
   originating node ID, record ID and signed temperature in hundredths of a
   degree, and the bytes match the recorded golden frame and golden UART line.

.. req:: A desired configuration is never read as an applied one
   :id: WP-REQ-003
   :status: draft
   :reviewed_by: none
   :source: crates/wire-protocol/src/lib.rs (Message), src/uart.rs (KindMismatch)
   :tests: lib::tests::desired_config_and_node_confirmation_are_not_interchangeable, lib::uart::tests::golden_config_and_applied_lines_round_trip, lib::uart::tests::rejects_kind_variant_mismatch

   ``DesiredConfig`` and ``AppliedConfig`` are distinct variants on the wire. A
   UART line whose kind (``CONFIG`` or ``APPLIED``) does not match the decoded
   variant is rejected.

.. req:: Decoders reject unknown versions and malformed frames
   :id: WP-REQ-004
   :status: draft
   :reviewed_by: none
   :source: crates/wire-protocol/src/lib.rs (decode_prefix, decode, decode_v2)
   :tests: lib::tests::rejects_unknown_versions_malformed_config_and_extra_bytes, lib::tests::decode_prefix_rejects_empty_truncated_v2_and_v1_framed_ack_frames, lib::tests::rejects_truncated_oversized_and_v1_framed_ack_payloads

   Empty input, unknown versions, truncated or malformed bodies (including a
   zero where a non-zero value is required) return an error. The version-1 decoders reject
   version-2 frames and the ``Ack`` variant; ``decode_v2`` rejects version-1
   frames.

.. req:: Extra bytes are never silently dropped
   :id: WP-REQ-005
   :status: draft
   :reviewed_by: none
   :source: crates/wire-protocol/src/lib.rs (decode, decode_v2, decode_prefix), src/uart.rs
   :tests: lib::tests::rejects_unknown_versions_malformed_config_and_extra_bytes, lib::tests::rejects_truncated_oversized_and_v1_framed_ack_payloads, lib::tests::decode_prefix_returns_trailing_bytes_for_the_caller_to_reject, lib::uart::tests::rejects_payloads_with_trailing_bytes, lib::uart::tests::rejects_more_than_one_message_per_line

   ``decode``, ``decode_v2`` and ``decode_uart_line`` reject bytes after one
   message. ``decode_prefix`` returns the remaining bytes to the caller.

.. req:: Batched payloads split into their frames
   :id: WP-REQ-006
   :status: draft
   :reviewed_by: none
   :source: crates/wire-protocol/src/lib.rs (decode_prefix)
   :tests: lib::tests::decode_prefix_splits_one_two_and_sixteen_concatenated_frames

   ``decode_prefix`` splits one, two and sixteen concatenated version-1 frames
   in order, without allocating.

.. req:: An acknowledgement carries at most 16 record IDs
   :id: WP-REQ-007
   :status: draft
   :reviewed_by: none
   :source: crates/wire-protocol/src/lib.rs (AckRecords, MAX_ACK_RECORDS)
   :tests: lib::tests::ack_round_trips_with_zero_one_multiple_and_max_records, lib::tests::golden_v2_ack_packet_layout, lib::tests::rejects_truncated_oversized_and_v1_framed_ack_payloads, lib::uart::tests::sixteen_record_ack_line_round_trips_with_lowercase_hex

   ``Ack`` round-trips with 0, 1, several and 16 record IDs. Adding a 17th ID
   fails, and decoding a list longer than 16 is rejected.

.. req:: UART lines follow the field-link format
   :id: WP-REQ-008
   :status: draft
   :reviewed_by: none
   :source: crates/wire-protocol/src/uart.rs (decode_uart_line)
   :tests: lib::uart::tests::rejects_lines_missing_crlf, lib::uart::tests::rejects_unknown_and_mis_cased_kinds, lib::uart::tests::rejects_odd_length_and_non_hex_payloads, lib::uart::tests::accepts_uppercase_hex_digits

   A line is ``<KIND> <hex payload>\r\n`` with an exact uppercase kind. Hex
   digits may be either case. Lines without ``\r\n``, with an unknown or
   mis-cased kind, or with an odd-length or non-hex payload are rejected.

.. req:: UART lines are at most 600 bytes
   :id: WP-REQ-009
   :status: draft
   :reviewed_by: none
   :source: crates/wire-protocol/src/uart.rs (MAX_UART_LINE_BYTES)
   :tests: lib::uart::tests::enforces_max_uart_line_bytes, lib::uart::tests::encode_requires_room_for_the_whole_line

   Decoding rejects lines over 600 bytes, and encoding fails instead of
   writing a partial line when the buffer is too small.

.. req:: No decoder panics on any input
   :id: WP-REQ-010
   :status: draft
   :reviewed_by: none
   :source: crates/wire-protocol/tests/robustness.rs
   :tests: robustness::random_bytes_never_panic_any_decoder, robustness::mutated_valid_frames_never_panic_any_decoder, robustness::mutated_uart_lines_never_panic

   ``decode``, ``decode_v2``, ``decode_prefix`` and ``decode_uart_line`` return
   a value or an error for random and mutated input, and never panic.

.. req:: The crate builds for the node microcontroller without std
   :id: WP-REQ-011
   :status: draft
   :reviewed_by: none
   :source: crates/wire-protocol/src/lib.rs (#![no_std])
   :tests: build::no_std_thumbv7m

   The crate is ``no_std`` and builds for ``thumbv7m-none-eabi``, the
   Cortex-M3 target of the STM32F103RB node firmware.

Hazards
-------

What could go wrong in the system if this crate misbehaved, and which records
handle it. Severity is not rated yet: that needs a system-level hazard
analysis by a person.

.. hazard:: Hostile or corrupted bytes crash the gateway's decoder
   :id: WP-HAZ-001
   :status: draft
   :reviewed_by: none
   :mitigated_by: WP-REQ-010, WP-REQ-004, WP-REQ-009

   A panic while decoding UART or Zenoh input would stop the gateway, and
   readings from every node behind it would stop until it restarts.

.. hazard:: The server believes a node applied a configuration it never applied
   :id: WP-HAZ-002
   :status: draft
   :reviewed_by: none
   :mitigated_by: WP-REQ-003

   If a desired configuration were decoded as an applied one, the fleet server
   would show the wrong reporting settings for a node.

.. hazard:: Readings are lost or duplicated in batches
   :id: WP-HAZ-003
   :status: draft
   :reviewed_by: none
   :mitigated_by: WP-REQ-005, WP-REQ-006

   If extra or concatenated bytes were dropped or merged, records could go
   missing or be counted twice.

.. hazard:: A reading arrives with the wrong value or the wrong source
   :id: WP-HAZ-004
   :status: draft
   :reviewed_by: none
   :mitigated_by: WP-REQ-001, WP-REQ-002

   An encoding fault could change a temperature (for example its sign) or the
   node it is credited to. Encoding faults are covered by the golden frames;
   transmission faults are not (see WP-LIM-001).

.. hazard:: Acknowledgements overflow fixed buffers or are dropped
   :id: WP-HAZ-005
   :status: draft
   :reviewed_by: none
   :mitigated_by: WP-REQ-007, WP-REQ-009

   An ack list or line longer than the fixed buffers could drop
   acknowledgements, so the gateway would resend or lose spooled records.

.. hazard:: An older decoder misreads a newer frame
   :id: WP-HAZ-006
   :status: draft
   :reviewed_by: none
   :mitigated_by: WP-REQ-004

   A version-1 decoder that accepted a version-2 frame could misinterpret it.

Known limits
------------

.. limit:: Frames have no checksum or authentication
   :id: WP-LIM-001
   :status: draft
   :reviewed_by: none

   Neither the Postcard frames nor the UART lines carry a CRC or a signature.
   A bit error that still leaves valid hex and a valid message is not
   detected by this crate. Integrity depends on the link below it (TCP under
   Zenoh) or on future work for the UART link.

.. limit:: Records were written by an agent and not reviewed by a person
   :id: WP-LIM-002
   :status: draft
   :reviewed_by: none

   The requirements, hazards and limits on this page were derived from the
   code on 2026-12-29. Requirements describe present behaviour; they were not
   set from a system specification. Hazard severity is not rated.

.. limit:: Tests run on the host, not on the microcontroller
   :id: WP-LIM-003
   :status: draft
   :reviewed_by: none

   Tests run on the build machine. For the firmware target the crate is only
   built, not run. Coverage is host line coverage from LLVM; branch and MC/DC
   coverage are not available on stable Rust.

.. limit:: Robustness tests are fixed-seed random inputs
   :id: WP-LIM-004
   :status: draft
   :reviewed_by: none

   The robustness tests use 20,000 fixed-seed random and mutated inputs per
   decoder. They are not coverage-guided fuzzing.

.. limit:: Compiler and tools are not qualified
   :id: WP-LIM-005
   :status: draft
   :reviewed_by: none

   The pack is built with the standard Rust toolchain from
   ``rust-toolchain.toml`` and free tools, none of them qualified for safety
   use. The pack collects evidence; it does not certify the crate.
