# Draft example fixtures

Each file holds JSON examples copied verbatim from one of the targeted drafts.
JSON has no comments, so this index records where each example comes from.

Completions, the same for every file:

- Examples that print an event or a trace on its own are wrapped in the smallest
  valid `QlogFile`: `file_schema`, `serialization_format`, a `traces` array, and
  `event_schemas` naming the schemas the events use.
- `{ ... }` elisions in the draft text become `{}`.
- `//` comments in the draft text are dropped (JSON has no comments); see
  `main15-truncated-hex.qlog`.

Nothing else is changed: field names, values, key order and spacing follow the
draft text.

| File | Source |
|---|---|
| `main15-qlogfile.qlog` | main-schema-15 Figures 4, 6, 8 and 15 (QlogFile, Trace, TraceError, Event) |
| `main15-qlogfileseq.sqlog` | main-schema-15 Figure 10 (QlogFileSeq, JSON Text Sequences) |
| `main15-time-epoch.qlog` | main-schema-15 Figure 18 (relative_to_epoch) |
| `main15-time-previous.qlog` | main-schema-15 Figure 19 (relative_to_previous_event) |
| `main15-time-monotonic.qlog` | main-schema-15 Figure 20 (monotonic clock) |
| `main15-group-id.qlog` | main-schema-15 Figure 23 (group_id) |
| `main15-common-fields-repeated.qlog` | main-schema-15 Figure 25, first part (fields repeated per event) |
| `main15-common-fields-extracted.qlog` | main-schema-15 Figure 25, second part (fields in common_fields) |
| `main15-event-schemas-vantage-points.qlog` | main-schema-15 Figures 27 and 13 (event_schemas, vantage points) |
| `main15-extended-data.qlog` | main-schema-15 Figure 30 (extension data) |
| `quic14-frames-parsed.qlog` | quic-events-14 §5.14 (frames_parsed) |
| `h3-14-headers-frame.qlog` | h3-events-14 Figure 17 (HEADERS frame) |
| `mp00-path-events.qlog` | multipath-00 §5.4 (path events) |
| `mp00-parameters.qlog` | multipath-00 §7.1 (parameters_set) |
| `mp00-path-ack.qlog` | multipath-00 §8.6 (PATH_ACK frame) |
| `mp00-correlation.qlog` | multipath-00 §6.1 (client and server traces) |
| `main15-truncated-hex.qlog` | main-schema-15 Figure 42 (truncated hexstrings): its four objects, in order, are the `data` of four events named `example:truncated_hexstring`; the figure's `//` comments are dropped |
