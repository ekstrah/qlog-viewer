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

## Building on Linux

Install the headers that winit and wgpu need:

```
sudo apt-get install libxcb-render0-dev libxcb-shape0-dev libxcb-xfixes0-dev \
  libxkbcommon-dev libwayland-dev libx11-dev
```

## License

MIT. See [LICENSE](LICENSE).
