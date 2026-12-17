# Regression fixtures

The expected behavior comes from the decoded runner and tool comparisons at `6946bfe6`. The older frontend, component and per-file fixtures retain their own revision fields. CI reads these files directly. The verification commands in [the development guide](../../docs/development.md#regression-fixtures) need only the current toolchain.

- `cli/commands.json.gz` pairs each argument list with the exit status, stdout and stderr. The harness resolves temporary paths, platform error messages and the current version. `cli/probes.json` contains three encoded module digests and six probe outcomes.
- `conformance/reports.json.gz` keys reports by profile and WAST SHA-256. `originals.json` and `report-cases.txt` contain the inputs. The portable fields exclude binary identity, source manifest, tool name, engine revision and replay path. The current build supplies those values.
- `conformance/encodings.json.gz` records source inputs or positions in the generated WAT cases, diagnostics and the SHA-256 of any output binary. `compose.json` records the status and digests of both streams and the resulting file, including the sentinel on failure.
- `runtime/modules.json.gz` contains shared Wasm inputs. Each runtime group stores extra input files as base64 and the test program, arguments and stdout and stderr digests for every invocation. A null digest means the Goose program checks its own assertions and exit status. The direct host cases record the streams and file effects themselves. Timing assertions compare field types and arithmetic relationships.
- `aot/traces.json.gz` contains Wasm guests, calls and expected results from the 62 recorded ABI sequences. The test compiles the guest and the C driver locally. The trace contains no native executables.

Read a compressed file with `gzip -dc FILE | python3 -B -m json.tool`. To update a case, establish the expected behavior independently, document the reason for the change and run the affected group. Use a zero gzip modification time for reproducible fixtures. Keep corpus digests and assertion counts tied to the input revision.
