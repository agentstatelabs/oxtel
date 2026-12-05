# OpAMP protocol definitions

These `.proto` files are the Open Agent Management Protocol (OpAMP) definitions from
[open-telemetry/opamp-spec](https://github.com/open-telemetry/opamp-spec),
release **v0.20.0**, unmodified. They are licensed under the Apache License 2.0
(see [LICENSE](LICENSE)); copyright the OpenTelemetry Authors.

The Rust types in `../src/proto/gen/` are generated from them. To regenerate after
changing the pinned release:

```bash
cargo run -p xtask -- gen-proto
```
