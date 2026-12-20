# qlog-viewer

A desktop viewer for [qlog](https://datatracker.ietf.org/wg/quic/documents/) files,
for Windows, Linux and macOS.

## Supported drafts

qlog-viewer reads only files written to these draft revisions:

| Draft | Revision |
|---|---|
| draft-ietf-quic-qlog-main-schema | draft-ietf-quic-qlog-main-schema-15 |
| draft-ietf-quic-qlog-quic-events | draft-ietf-quic-qlog-quic-events-14 |
| draft-ietf-quic-qlog-h3-events | draft-ietf-quic-qlog-h3-events-14 |
| draft-huitema-quic-qlog-multipath | draft-huitema-quic-qlog-multipath-00 |

Where a file does not follow these drafts, the viewer shows a warning that names
the rule. It does not guess what the writer meant.

## Supported formats

| Format | `file_schema` | Media type |
|---|---|---|
| JSON (`QlogFile`) | `urn:ietf:params:qlog:file:contained` | `application/qlog+json` |
| JSON Text Sequences (`QlogFileSeq`) | `urn:ietf:params:qlog:file:sequential` | `application/qlog+json-seq` |

The format comes from the file's content, not its extension. Files from qlog 0.3
and 0.4 (`qlog_version`) are not supported.

## Download

Prebuilt binaries are on the [Releases](https://github.com/ekstrah/qlog-viewer/releases) page:

| Platform | Archive |
|---|---|
| Linux x86_64 | `qlog-viewer-<version>-x86_64-unknown-linux-gnu.tar.gz` |
| Windows x86_64 | `qlog-viewer-<version>-x86_64-pc-windows-msvc.zip` |
| macOS Apple Silicon | `qlog-viewer-<version>-aarch64-apple-darwin.tar.gz` |
| macOS Intel | `qlog-viewer-<version>-x86_64-apple-darwin.tar.gz` |

Each archive has a `.sha256` file next to it. The binaries are not signed. On
macOS, clear the download quarantine once before the first start:

```
xattr -dr com.apple.quarantine qlog-viewer
```

## Running

```
cargo run --release -p qlog-viewer -- [FILE ...]
```

You can also open files with the Open… button or by dropping them on the window.

## Views

- **Events**: every event of the selected trace or group, with name, time-range
  and `path_id` filters. Clicking an event shows its JSON.
- **Congestion**: one group (one connection) seen from the logging endpoint:
  bytes sent, acked and lost; congestion window, bytes in flight and ssthresh;
  RTT. The three plots share their time axis. Click a marker to see its event.
  The view opens from 0 to just past the last packet sent, received or acked.
  Drag with the left button to draw a box and zoom into it, or hold Shift to
  move the view instead. The scroll wheel, Ctrl/Cmd+wheel and trackpad pinch
  zoom around the pointer, and a double-click resets. The view stays on the
  data: you cannot pan or zoom out past it.
  **Export PNG…** and **Export SVG…** save the view as it is on screen; the
  light theme (top bar) suits figures for paper.
- **Sequence**: one group as a sequence diagram, time running down, the
  client on the left and the server on the right (from `vantage_point`; pick
  the side when the trace does not say). On its own the group is one-sided:
  sends leave its lane and receives enter it, dashed because the other end's
  time is unknown. **Merge with** another group, from the same file or
  another, to match each packet sent with its receive by packet number space,
  `path_id` and packet number; pairs with the same `group_id` and opposite
  vantage points are suggested. A packet never received ends with ✕ (red if
  the sender declared it lost), a receive without a send is dashed from the
  sender, and duplicate receives are orange. The server clock is moved onto
  the client's by an offset θ: the `reference_time` epochs when the matched
  packets allow them, otherwise the middle of the range they allow (or its
  one bound, when packets matched in one direction only); the line
  above the diagram says which, and **Manual offset** nudges it. Other events
  can be ticks on their lane: **Ticks** (with **All** and **None**) turns
  them on by name (none at first; the names stay on for the session).
  Dropped packets are dots and buffered packets squares. Hover an arrow,
  tick, marker or bar to read what it is, its times and the one-way delay;
  click an arrow to see both ends' JSON.
  When packets are under 2 points apart, each lane shows density bars
  instead; zoom in to see arrows. Navigation and export work as in the
  Congestion view, on the time axis.
- **Multiplexing**: one group in one direction, **sent** or **received** (the
  toggle above the view, shared with Packetization). Every STREAM frame lies on
  a strip whose x axis is the cumulative STREAM data bytes, in its stream's
  colour; a frame that carries bytes of its stream already seen in this
  direction is a retransmission and is drawn darker. If any STREAM frame has
  no `raw.length`, the strip counts frames instead of bytes, with a warning.
  Under the strip, a waterfall has one row per stream, in the order the
  streams start, from the stream's first frame to its last; it scrolls with
  its scroll bar. Hover a frame to read its stream, offset, length, packet
  number and time, or a row to read the stream's span, frames, bytes and
  retransmitted bytes. Click a frame to select its event: the detail panel
  shows its JSON, with **Show in event list**.
- **Packetization**: the same group and direction, on an x axis of bytes on
  the wire, in up to three rows. **packets**: each packet in its packet
  type's colour, split into its header (darker), payload and 16-byte AEAD
  tag (lighter) when its logged lengths allow. The `raw.length` of an
  Initial, Handshake or 0-RTT packet counts only the bytes from its packet
  number on, so the darker part is the packet number, and a small triangle
  in its corner marks that the rest of the long header is not in the log.
  Packets with no length are left out, with a warning. **frames**: the
  frames inside each packet, in logged order from the start of its payload,
  STREAM data in its stream's colour; grey bytes are bytes no logged size
  accounts for, such as the headers of STREAM, CRYPTO and DATAGRAM frames.
  **HTTP/3**, shown when the group has `http3:frame_created` (sent) or
  `http3:frame_parsed` (received): HTTP/3 frames of request and control
  streams, drawn over the STREAM bytes that first carried them. Hover
  anything to read its exact byte range and what it is; click it to select
  its event, as in Multiplexing.
  In both views, when a row has more bars in view than 2-point columns, it
  is drawn in columns instead, each in the colour of the stream or type with
  most of its bytes. Hover a column to read its byte range, how many bars it
  holds and that stream or type, then the bar at its middle, which a click
  selects; zoom in to see each bar. Navigation and export work as in the
  Congestion view, on the byte axis.

## Building on Linux

Install the headers that winit and wgpu need:

```
sudo apt-get install libxcb-render0-dev libxcb-shape0-dev libxcb-xfixes0-dev \
  libxkbcommon-dev libwayland-dev libx11-dev
```

## License

MIT. See [LICENSE](LICENSE).
