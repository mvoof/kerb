# AGENTS.md

This file describes the commands and conventions for working in this repository.

## Workflow

- Use the relevant [Matt Pocock engineering skill](https://github.com/mattpocock/skills)
  when it is available. For task-specific workflows, check `.agents/skills/`
  when present and read the matching `SKILL.md` and its references.
- Work on a branch. Commit after verification and passing hooks. Use
  Conventional Commits for commit messages and PR titles, with an optional scope.
  Push when the user requests publication.
- Update `CHANGELOG.md` once per branch before opening the PR. Add user-facing
  changes under `## [Unreleased]` in Added, Changed, Removed, or Fixed. Describe
  an unreleased feature in its final form. Use Fixed for bugs in shipped versions.
  At release, date the version heading and open a fresh `## [Unreleased]` above it.

## Commands

```bash
# Check the crate
cargo check --all-features

# Check entire workspace (includes examples, codegen)
cargo check --workspace --all-features

# Run all tests
cargo test --workspace --all-features

# Run tests for a specific target
cargo test --test error_tests
cargo test -p iracing_type_gen

# Run a single test
cargo test -p iracing_type_gen --test iracing_type_gen_tests camel_to_snake_compound

# Regenerate IracingFrame from the variable catalogue (run cargo fmt after).
# With iRacing running, the live session is merged into the catalogue first.
cargo run --manifest-path tools/iracing_type_gen/Cargo.toml -- \
  tools/iracing_type_gen/iracing_vars.toml \
  src/iracing/types.rs

# Run benchmarks
cargo bench

# Run examples
cargo run -p kerb-examples --example facade_iracing
cargo run -p kerb-examples --example facade_ac_evo
cargo run -p kerb-examples --example facade_lmu
cargo run -p kerb-examples --example session_diagnostics
```

## Architecture

**Single crate** with feature flags, like `tokio`:

- `kerb` is the only crate users depend on. Core types/traits are always available. Each feature flag (`iracing`, `ac-evo`, `lmu`) conditionally compiles the corresponding simulator module.
- `tools/iracing_type_gen` and `examples` are workspace members for development only (not published).

### Project layout

```
src/
├── lib.rs          # root: core re-exports + feature-gated mod declarations
├── connection.rs   # SimType, ReadResult<F>, Connection, SimConnection facade
├── error.rs        # SimError
├── types.rs        # TelemetryValue, VarType, VarMeta
├── utils.rs        # decode_cp1252, HasSnapshot, save_session, save_telemetry_snapshot, save_var_list_snapshot
├── serializer.rs   # snapshot map building (internal)
├── sim_string.rs   # SimString<N>, SimStringU16<N> — fixed-size SHM string buffers
├── shm.rs          # SharedMemRegion (internal, used by ac-evo and lmu)
├── iracing/        # feature = "iracing"
│   ├── mod.rs
│   ├── broadcast.rs    # remote control: pit, chat, camera, replay (write-only)
│   ├── connection.rs   # IRsdkConnection, session YAML decoding
│   ├── session.rs      # IracingSession (parsed YAML)
│   ├── structs.rs      # irsdk_header, irsdk_varHeader
│   └── types.rs        # GENERATED — IracingOffsets + IracingFrame (~330 fields)
├── ac_evo/         # feature = "ac-evo"
│   ├── mod.rs
│   ├── connection.rs   # AcEvoConnection, AcEvoFrame
│   ├── structs.rs
│   └── snapshot.rs
└── lmu/            # feature = "lmu"
    ├── mod.rs
    ├── connection.rs   # LmuConnection, LmuFrame
    ├── native.rs       # LMU_Data reader and synchronization
    ├── layout.rs       # LMU_Data ABI
    ├── frame.rs        # Native data to LmuFrame conversion
    └── snapshot.rs
```

### Core abstractions

- `HasSnapshot` (`utils.rs`) — `snapshot() -> HashMap<String, TelemetryValue>`. The save utilities (`save_telemetry_snapshot`, `save_var_list_snapshot`) take any `impl HasSnapshot`, so they work identically for all simulators.
- `ReadResult<F>` (`connection.rs`) — unified read outcome: `Frame(f)`, `NotReady`, `Disconnected`. Every connection's `read_frame(timeout_ms)` returns it.
- `SimConnection::connect()` / `connect_to(SimType)` — facade that probes enabled sims and returns the `Connection` enum for whichever is running.

### Feature flags

Default features: `iracing`, `ac-evo`, `lmu` — that is, all of them.

| Feature | Module | Connection type | Mechanism |
|---|---|---|---|
| `iracing` | `kerb::iracing` | `IRsdkConnection` | Windows Shared Memory `Local\IRSDKMemMapFileName` + event sync |
| `ac-evo` | `kerb::ac_evo` | `AcEvoConnection` | Windows Shared Memory `Local\acevo_pmf_*` |
| `lmu` | `kerb::lmu` | `LmuConnection` | Built-in Windows shared memory `LMU_Data` |

### iRacing typed API (codegen)

`src/iracing/types.rs` is **generated** — do not edit by hand. Source of truth is
`tools/iracing_type_gen/iracing_vars.toml`; the generator lives beside it. Commit
the catalogue and the regenerated `types.rs` together, and run `cargo fmt` after —
the generator emits unformatted Rust.

`IracingOffsets` holds one `Option<IracingOffset>` per variable, resolved by name
at connect time, and `IracingFrame` is the owned struct of ~330 public fields
filled from one SHM read. Both are plain data — no accessor methods, no lifetime.
Dynamic access to anything outside the generated set goes through
`IRsdkConnection::read_variable(name)` and `telemetry_snapshot()`.

The catalogue is the **union over every car ever seen**, because iRacing declares
in each session only the variables the current car has. Running the generator in
a car without a hybrid would otherwise drop every `Energy*` field; running it in
a GTP car would drop `dcThrottleShape`. So a run merges the session into the
catalogue and never removes from it — retiring a variable is a manual edit.

There is no canonical list to generate from in the first place: the official SDK
(`irsdk_defines.h`) contains no variable names at all, only the runtime layout
(`irsdk_varHeader[numVars]`) that describes them. Completeness can only be
accumulated, one car at a time.

Two consequences to keep apart when a field looks wrong:

- **Present in the catalogue, absent from this car.** `resolve()` leaves the
  offset `None` and `from_raw` fills the default, so the field reads `0.0` /
  `false` / empty `Vec`. Indistinguishable from a real zero — check
  `var_list_snapshot()` before calling it a bug.
- **Published by the sim, absent from the catalogue.** No field exists at all,
  even though the bytes are in shared memory, because no generator run has seen
  a car that declares it. Reach it with `telemetry_snapshot()`, and add the car
  to the catalogue if it is worth a typed field.

### AC Evo / LMU structs

The AC Evo and LMU modules map fixed `#[repr(C, packed)]` structs directly onto shared memory via `std::ptr::read_unaligned`. Large arrays prevent `#[derive(Default)]` — use `unsafe { std::mem::zeroed() }`. Always copy packed-struct fields to local variables before using them in expressions to avoid E0793 (unaligned reference).

### Shared memory helper (`shm.rs`)

`SharedMemRegion` wraps `OpenFileMappingW` / `MapViewOfFile` into a safe RAII type. Used internally by the `ac-evo` and `lmu` modules.

### Encoding

Sims write fixed single-byte encodings that **do not depend on the reader's Windows locale**. Use `kerb::decode_cp1252` wherever raw bytes from shared memory become a `String`; do not use `String::from_utf8*`, and do not reintroduce `GetACP()` — decoding by system code page corrupts Latin text with diacritics on non-Western installs and was removed deliberately.

cp1252 rather than strict iso-8859-1: the two differ only in `0x80–0x9F`, where iso-8859-1 has C1 control codes and the sims write the printable punctuation cp1252 defines there (curly quotes, dashes, ellipsis).

#### iRacing session YAML — two encodings

The session string is the one place with a second code path. `irsdkUTF8SessionStr` in the user's `app.ini` selects it: `0` (default) is iso-8859-1, `1` is UTF-8.

`session_yaml()` picks the branch by sniffing the `Encoding: UTF8` marker the sim writes into the YAML header (`session_yaml_is_utf8`, `iracing/connection.rs`). Do **not** switch this back to reading the `irsdkUTF8SessionStr` telemetry variable: that variable lives in the telemetry buffer and reads as absent until the first tick, so the session string would misdecode on every call made before then. The marker travels with the bytes being decoded and needs no telemetry. The search is deliberately bounded to the header region so a driver name containing the literal string cannot flip the encoding.

Under the default (`0`), iRacing substitutes every non-Latin character *before* writing to shared memory. Cyrillic and CJK driver names are therefore already destroyed when we receive them and no decoding can recover them — the sim's own UI renders them correctly because it draws from internal Unicode data the SDK never exposes. The only fix is the user setting `irsdkUTF8SessionStr=1`; this is documented in the README, so route such bug reports there rather than attempting a decoding workaround.

## Commit rules

- No `Co-Authored-By` lines
- Do not commit `docs/` (plans and specs live there, untracked)
