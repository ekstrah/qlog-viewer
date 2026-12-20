# picoquic fixtures

Real output from picoquic's own qlog writer (`loglib/qlog_fns.c`).

- picoquic commit: 777454f789a2c76662d69203f3f17739bfec532c
- Made on: 2026-12-13, with `picoquicdemo` on localhost:
  - server: `picoquicdemo [-M] -L -q <dir> -c certs/cert.pem -k certs/key.pem -p 4443`
  - client: `picoquicdemo [-M] -L -q <dir> localhost 4443 0:/200000`
- `single-path/`: no `-M`. picoquic writes no `path_id`.
- `multipath/`: `-M` on both sides. picoquic writes `path_id` on every event.

Built with `cmake -S . -B build -DPICOQUIC_FETCH_PTLS=Y -Dpicoquic_BUILD_TESTS=OFF -DOPENSSL_ROOT_DIR="$(brew --prefix openssl@3)"` (OpenSSL 3.5.10, macOS arm64).

Known deviation (for M6, not checked in M1): with `-M`, picoquic writes
`path_id` from connection start on every event (`qlog_fns_event_header`, `trace_flow_id` is
set from the local `initial_max_path_id`). multipath-00 §6 says an endpoint MUST
omit `path_id` until it has both sent and received `initial_max_path_id`, that
packet events for non-1-RTT packets MUST omit it, and that connection-wide events
MUST omit it. M6 adds warnings for this.

Known deviation (not detectable from the file): the `reference_time` says
`"clock_type":"system"`, but the epoch (here `1970-01-27T14:36:..Z`) is the
time since boot. `picoquic_current_time` (`picoquic/quicctx.c`) reads
`CLOCK_MONOTONIC` on Linux and macOS, and `qlog_fns_get_iso_time`
(`loglib/qlog_fns.c`) formats that value as if it were Unix time.
main-schema-15 §7.1 says `"system"` represents a clock that uses system
time, whose epoch SHOULD be an RFC 3339 date-time, and that `"monotonic"`
represents a clock that never goes backwards (its epoch MUST be
`"unknown"`). picoquic's clock is the second kind but is labelled as the
first. Relative event times are correct;
absolute times from these files are not.

Known deviation (warned by the loader): the server files log a few events
out of time order (`single-path/server.qlog`: 2 of 518 events, the first at
byte 4017, where `quic:packet_dropped` at 1.328 follows `quic:parameters_set`
at 1.386; `multipath/server.qlog`: 3 of 519). main-schema-15 §7.1 says
events SHOULD be logged in time order. The loader sorts them and raises one
"events are not in time order" warning per trace; the test expects exactly
that warning on the server files and none on the client files.

The files are renamed from picoquic's `<odcid>.client.qlog` / `<odcid>.server.qlog`.

Known deviation (warned by the Packets view): picoquic logs a packet's
`raw.length` as the whole packet, header included, and on a sent packet
without the 16-byte AEAD tag. `qlog_fns_packet_start` (`loglib/qlog_fns.c`)
writes `raw.length` from its `byte_length` argument. For a sent packet,
`qlog_fns_outgoing_packet` passes the plaintext `length` that
`picoquic/sender.c` hands to `picoquic_log_outgoing_packet` before the AEAD
tag is added: the client's first Initial is logged as 1216 bytes and sent in
a 1232-byte datagram (`quic:udp_datagrams_sent`). The server logs the same
packet received as 1232 bytes. quic-events-14 §8.8 says `raw.length` of an
Initial, Handshake or 0-RTT packet is the header's Length field (the packet
number plus the payload), and §1.2 counts the tag in the lengths. With
`payload_length` 1186, the packet number would be 1216 - 1186 - 16 = 14
bytes, so every long-header packet gives one "packet number not 1 to 4
bytes" warning and is drawn without segments. 1-RTT packets log no
`payload_length`, so they have no segments either.

`qlog_frames` (`loglib/qlog_frames.c`) logs PADDING with `frame_type` only,
so PADDING has no size and its bytes are drawn as unaccounted.
