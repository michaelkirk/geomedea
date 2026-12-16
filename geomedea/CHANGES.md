## v0.3.0-beta.4 - Dec 15, 2026

- BREAKING: new file format (version 2). Files written by earlier versions can't be read and must be regenerated.
  - Files start with magic bytes and a format version.
  - The spatial index has one leaf per page rather than one per feature.
  - Pages can share a zstd dictionary trained on the file's features. See `Writer::set_dictionary_size`.
- BREAKING: `HttpReader::select_bbox` no longer returns features in file order.
- Fetch index nodes and pages concurrently over HTTP. See `HttpReader::set_max_concurrent_requests`.
- Fix: HTTP reads failed when a page's zstd header arrived in pieces.
- BREAKING: changed the internals of how Feature properties are encoded to save a little space.
  - <https://github.com/michaelkirk/geomedea/pull/7>
- Add geomedea read support for WebAssembly.
  - <https://github.com/michaelkirk/geomedea/pull/6>
  - You can use this crate in your rust wasm project, or to use geomedea from javascript, see the geomedea-wasm crate.
  - Introduce a `writer` feature (enabled by default).
  - Switch to a new wasm compatible decompression library for reading.

## v0.2.0 - Jan 8, 2024

- Breaking: rename `FeatureIterator.next` -> `try_next` to avoid overlap with well known `Iterator` trait.
- Misc: fix some clippy lints
- Fix: off by one error in debug assert

## v0.1.1 - Dec 6, 2023

- Fix documentation link

## v0.1.0 - Dec 6, 2023

- Initial release
