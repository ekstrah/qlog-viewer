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

## Running

```
cargo run --release -p qlog-viewer -- [FILE ...]
```

You can also open files with the Open… button or by dropping them on the window.

## Building on Linux

Install the headers that winit and wgpu need:

```
sudo apt-get install libxcb-render0-dev libxcb-shape0-dev libxcb-xfixes0-dev \
  libxkbcommon-dev libwayland-dev libx11-dev
```

## License

MIT. See [LICENSE](LICENSE).
