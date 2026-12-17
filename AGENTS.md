# AGENTS.md

This file provides guidance to AI agents, e.g. Claude Code (claude.ai/code) when working with code in this repository.

## What is this?

ErsatzTV (next) is a Rust rewrite of ErsatzTV — a self-hosted IPTV server that transcodes and streams media as live TV
channels over HTTP/HLS. It intentionally excludes library management and scheduling; it consumes pre-defined playout
JSON files and handles transcoding/streaming.

Any scheduler that can write the playout and channel JSON can drive this project; the legacy C# ErsatzTV project
(github.com/ErsatzTV/legacy) is the primary integrator to date and mirrors several data models here. Other
integrators exist, so the JSON schemas in `schema/` are the public contract — not the Rust types. See "Cross-repo
coupling" below.

## Build & Development Commands

```bash
# Build
cargo build --workspace --all-features

# Run the IPTV server
cargo run --bin ersatztv -- <path/to/lineup.json>

# Scaffold a new lineup with N channels (creates lineup.json, hls/, channels/<N>/{channel.json,playout/})
cargo run --bin ersatztv -- add-lineup <path/to/lineup.json> --channels <N>

# Add a channel to an existing lineup
cargo run --bin ersatztv -- add-channel <path/to/lineup.json> --number <X>

# Run a single channel worker (usually spawned by the server)
cargo run --bin ersatztv-channel -- run <path/to/channel.json> --output-folder <dir> --number <N>

# Debug channel config and FFmpeg capabilities
cargo run --bin ersatztv-channel -- debug <path/to/channel.json>

# Print the channel binary's contract and supported config values as JSON (schema/describe.json)
cargo run --bin ersatztv-channel -- describe

# Also probe this machine's accels (fills runtime_capability); configs are optional and may be partial
cargo run --bin ersatztv-channel -- describe --probe [<path/to/channel.json> ...] [--ffmpeg <path/to/ffmpeg>]

# Probe hardware acceleration capabilities directly (one subcommand per accel)
cargo run --bin probe_capabilities -- <amf|cuda|qsv|rkmpp|vaapi|video-toolbox|vulkan|opencl>

# Generate test playout from video files (explicit output folder)
cargo run --bin ersatztv-playout-generator -- --content-folder <dir> --output-folder <dir>

# Generate test playout for a channel in a lineup (resolves the playout folder from channel.json)
cargo run --bin ersatztv-playout-generator -- --content-folder <dir> --lineup <path/to/lineup.json> --channel <N>

# Regenerate JSON schemas from Rust types (see "Generated vs hand-maintained files")
cargo run --bin gen-channel-config-schema > schema/channel_config.json
cargo run --bin gen-lineup-config-schema > schema/lineup_config.json
cargo run --bin gen-describe-schema > schema/describe.json

# Lint (CI also sets RUSTFLAGS=-Dwarnings, so warnings fail the build)
RUSTFLAGS=-Dwarnings cargo clippy --locked --workspace --all-features --all-targets -- -D clippy::all

# RustSec advisory check (CI runs this; config in deny.toml)
cargo deny --locked check advisories

# Format
cargo fmt --all

# Format check
cargo fmt --all -- --check

# There are 2 styles of tests in the repository currently, unit and lightweight integration
# Lightweight integration tests are disabled by default because they require local ffmpeg
# binaries.

# Running the tests:
cargo test

# Run all integration tests explicitly (always --test-threads 1; see caveats below)
cargo test --package ffpipeline -- --ignored --test-threads 1

# Run just software or one hardware suite
cargo test --package ffpipeline --test software -- --ignored --test-threads 1
cargo test --package ffpipeline --test qsv -- --ignored --test-threads 1   # also: amf, cuda, rkmpp, vaapi, videotoolbox

# Point integration tests at a specific ffmpeg build
ETV_TEST_FFMPEG=/path/to/ffmpeg ETV_TEST_FFPROBE=/path/to/ffprobe cargo test --package ffpipeline -- --ignored --test-threads 1

# Override FFmpeg behavior capabilities for integration tests (`all`, `conservative`/`none`, or comma-separated names)
ETV_TEST_FFMPEG_CAPABILITIES=conservative cargo test --package ffpipeline --test qsv -- --ignored --test-threads 1

# Linux only: signal/orphan tests for the channel binary (ffmpeg must not outlive it); same env vars
cargo test --package ersatztv-channel --test signals -- --ignored

# VAAPI suite: override the render node / driver (defaults: /dev/dri/renderD128, auto-detect iHD/i965/radeonsi)
ETV_TEST_VAAPI_DEVICE=/dev/dri/renderD129 ETV_TEST_VAAPI_DRIVER=iHD cargo test --package ffpipeline --test vaapi -- --ignored --test-threads 1

# Vulkan suite: pick the device by index or name substring, like `vulkan_device` (default: same auto-selection as an unset `vulkan_device`)
ETV_TEST_VULKAN_DEVICE=1 cargo test --package ffpipeline --test vulkan -- --ignored --test-threads 1

# Run integration tests against the exact ffmpeg build CI/docker users get (test-runtime target in docker/Dockerfile).
# Args: [suite ...] [filter ...] [-- libtest-args]; pass the GPU through as you would for the app image.
docker build --target test-runtime -t next-test -f docker/Dockerfile .
docker run --rm next-test software                # one suite
docker run --rm --device /dev/dri next-test qsv tonemap  # one suite, tests matching "tonemap"
```

CI runs unit tests on every platform and a single software integration test (`codec_copy`) in the docker test image.
It does **not** run the integration suites; those are the contributor's responsibility.

### Integration test caveats

- Run integration tests with `--test-threads 1`. Hardware suites are unstable when tests share a GPU concurrently,
  and each test spawns a real ffmpeg process, so parallel runs also contend for encoders and skew timing-sensitive
  assertions. A failure seen only under parallel execution is not a bug report.
- Hardware suites (`tests/{amf,cuda,qsv,rkmpp,vaapi,videotoolbox}.rs`) fail when the ffmpeg build lacks the hwaccel,
  the device cannot be opened, or capability probing reports nothing, so only run the suites for hardware you have.
  Each test asserts decode, fallback, and encode usage independently of production selection (`assert_accel_usage` in
  `tests/common/mod.rs`), deriving expectations from device capabilities and `FfmpegInfo` capabilities rather than
  calling `make_decoder`/`codec_for_format`. A device that genuinely lacks a feature or an intentional conservative
  fallback passes on the expected software path, while an unintended regression to software fails.
- Both pinned ErsatzTV-ffmpeg (`github.com/ErsatzTV/ErsatzTV-ffmpeg`) and stock FFmpeg `n9.1` run the software and
  hardware suites (using `ffmpeg`/`ffprobe` on `PATH` or `ETV_TEST_FFMPEG`/`ETV_TEST_FFPROBE`). `FfmpegInfo` reads
  behavior capabilities from `ffmpeg -hide_banner -etv_capabilities` (patch 0053) with an explicit compatibility bridge
  for `9.1-2`; stock builds and pre-0053 develop builds lack the report and default to `conservative`, applying
  conservative fallbacks for missing patches. `ETV_TEST_FFMPEG_CAPABILITIES` overrides those capabilities in tests
  (`all`, `conservative`/`none`, or comma-separated capability names; unknown names fail), which exercises selection
  but does not reproduce stock FFmpeg runtime bugs. `ETV_TEST_DISABLED_FILTERS=<comma list>` hides filters from
  `FfmpegInfo` for ad-hoc fallback testing; a fallback worth keeping belongs in a test that sets
  `TestOutputParams::disabled_filters` instead (e.g. `pad_opencl` in `tests/vaapi.rs`), which also asserts the hidden
  filter is absent from the pipeline.
- Every suite, software included, runs the same shared tests: the `shared_tests!` macro in
  `tests/common/shared.rs` defines them once and each suite file only supplies its accel probe. Accel-specific
  tests go in the suite file below the macro call, and only when they cover something the shared tests cannot (a
  fallback that needs a hidden filter, an accel-only decision). An accel that can't do something natively still
  runs the shared test and must pass through its fallback, so don't drop matrix values for one accel.
- Test inputs live in `crates/ffpipeline/tests/fixtures/` and are referenced by name in the `#[values(...)]` lists in
  `tests/common/shared.rs`. A new fixture is not tested until it is added to those lists.

## Architecture

### Process Model

The server (`ersatztv`) spawns a separate `ersatztv-channel` subprocess per active channel. Processes communicate via
file-based signaling (`.ready` and `.heartbeat` files) — no IPC. The main server monitors these files with tokio watch
channels.

### Crate Structure

- **`ersatztv`** — Axum HTTP server. Serves M3U/M3U8 playlists, manages channel process lifecycle via
  `ChannelSession::spawn()`. Routes: `/channels.m3u`, `/channel/{N}.m3u8`, `/session/{channel}/{file}`. Owns the
  `lineup.json` model and the `templates/channel.json` used by `add-lineup`/`add-channel` scaffolding.
- **`ersatztv-channel`** — Per-channel worker. Reads playout JSON, builds FFmpeg pipelines, generates HLS segments. Has
  a 4-state machine (`SeekAndWorkAhead` → `ZeroAndWorkAhead` → `SeekAndRealtime` → `ZeroAndRealtime`) for buffering
  strategy. Owns the `channel.json` model (`config.rs`), the fallback renderer (`fallback.rs`), the graphics-canvas
  local proxy (`local_proxy.rs`), and `probe_hint_to_result()` which turns playout probe hints into `ProbeResult`s.
- **`ffpipeline`** — FFmpeg pipeline builder. Probes source media (`probe.rs`), detects ffmpeg build features
  (`ffmpeg_info.rs`), selects hardware acceleration, constructs filter chains, generates ffmpeg command-line args.
  Key trait: `HwAccel` (`src/accel/`) with implementations for AMF, CUDA, QSV, RKMPP, VAAPI, VideoToolbox, Vulkan.
  Capability detection per accel lives in `src/capabilities/<accel>/` (CUDA's is `nvidia/`) with a `stub.rs` for
  unsupported platforms.
- **`ersatztv-playout`** — Playout JSON data models (serde), including `ProbeHint`. Schema at `schema/playout.json`
  is hand-maintained — keep it in sync when editing the Rust types.
- **`ersatztv-core`** — Shared utilities: heartbeat/ready file management, timing constants, JSON config merging,
  schema versioning (`VersionedSchema`).
- **`ersatztv-playout-generator`** — Dev tool for generating playout JSON from video folders or syncing from legacy DB.
  Not a supported feature; exists so `ProbeHint` generation has a reference implementation and for local testing.
- **`libamf-sys`, `libcl-sys`, `libd3d11-sys`, `libmpp-sys`, `libnvidia-sys`, `libva-sys`, `libvpl-sys`,
  `libvt-sys`, `libvulkan-sys`** — FFI bindings for hardware acceleration capability detection. Platform-specific with
  stub fallbacks.

### Configuration Tiers

1. **`lineup.json`** — Server bind address, port, output folder, list of channels (each referencing a channel config)
2. **`channel.json`** — Playout folder, FFmpeg paths, normalization settings (video codec/resolution/bitrate, audio codec/bitrate, hardware acceleration)
3. **Playout JSON files** — Named `{start}_{finish}.json` with ISO 8601 timestamps. Loaded on-demand based on current time.

### Key Design Decisions

- Hardware acceleration is auto-detected at runtime via FFI capability probing, with graceful fallback
- HLS segments are 4 seconds; keyframe interval is 2 seconds
- The server is stateless — all state lives in config files and the filesystem (HLS segments, signal files)
- Playout files can be updated on disk without restarting the server
- Playout items may carry a `probe_hint` so the channel can skip `ffprobe` before playback. Any field that
  `ProbeResult` needs must therefore also exist in the hint, or hinted items silently behave differently from probed
  ones.

## Generated vs hand-maintained files

| File | Source of truth | How to update |
|---|---|---|
| `schema/channel_config.json` | `crates/ersatztv-channel/src/config.rs` (schemars) | `cargo run --bin gen-channel-config-schema > schema/channel_config.json` |
| `schema/lineup_config.json` | `crates/ersatztv/src/config.rs` (schemars) | `cargo run --bin gen-lineup-config-schema > schema/lineup_config.json` |
| `schema/describe.json` | `crates/ersatztv-channel/src/describe.rs` (schemars) | `cargo run --bin gen-describe-schema > schema/describe.json`; `tests/describe.rs` fails when it is stale |
| `schema/playout.json` | hand-maintained | edit by hand alongside `crates/ersatztv-playout/src/playout.rs` |
| `crates/ersatztv/src/templates/channel.json` | symlink to `examples/channel.json` | edit the example; `sed -i` on the link replaces it with a copy |
| `examples/channel.json`, `examples/lineup.json`, `examples/playout/playout.json` | hand-maintained | update when the corresponding model changes; each must carry the current schema version and validate against its schema. `example_loads_at_current_version` tests load each one and check the version |

Never hand-edit a generated schema. If the generated output differs from the committed file for reasons unrelated to
your change, regenerate anyway and note it in the PR.

## Change checklists

These are the file sets that historically get touched together. Missing one usually compiles and passes tests, then
fails in production. Work through the whole list for your change type.

### Adding or changing a probe field (e.g. a new color/HDR/DV property)

1. `crates/ffpipeline/src/probe.rs` — add to `ProbeResultVideoStream` / `ProbeResultAudioStream` /
   `ProbeResultColorParams` and parse it from `ffprobe` output.
2. `crates/ersatztv-playout/src/playout.rs` — add the matching field to `VideoHint` / `AudioHint` / `SubtitleHint`.
   Use `Option<T>` + `#[serde(skip_serializing_if = "Option::is_none")]` so older playout files still load.
3. `schema/playout.json` — add the property (hand-maintained), and bump `SUPPORTED_SCHEMA.compatible` in
   `playout.rs`, `$id`, and the `version` in `examples/playout/playout.json` (see "Schema versioning").
4. `crates/ersatztv-channel/src/channel_session.rs` — map the hint field in `probe_hint_to_result()`. If you skip
   this, hinted items lose the field and the pipeline takes a different path than for probed items.
5. `crates/ersatztv-playout-generator/src/generate.rs` — populate the hint from `ProbeResult` so generated playouts
   serve as the reference for what integrators should emit.
6. Consumers: wherever the field changes pipeline decisions (`pipeline.rs`, `filter_chain.rs`, `src/accel/*.rs`).
7. `crates/ffpipeline/tests/common/mod.rs` — extend the output assertions if the field affects output
   (e.g. `assert_sdr_output` verifies tonemapping actually happened rather than silently no-op'ing).
8. Cross-repo: the legacy converter must emit the new field (see "Cross-repo coupling").

### Adding a channel config option (`channel.json`)

1. `crates/ersatztv-channel/src/config.rs` — add the field with a `///` doc comment (it becomes the schema
   description) and a serde default so existing configs load. Bump `SUPPORTED_SCHEMA` (see "Schema versioning").
2. Regenerate `schema/channel_config.json` (see above). Commit the regenerated file.
3. `examples/channel.json` (also the scaffolding template) — bump `version`; add the field if it is something a
   user would reasonably set.
4. Thread the value from config into `ffpipeline` (`OutputSettings` / `VideoFilterOptions` / `InputSettings`) and
   into `channel_session.rs`.
5. Cross-repo: legacy's generated `ChannelConfig.cs` must be regenerated (see "Cross-repo coupling").

### Adding a lineup config option (`lineup.json`)

Same shape as channel config: edit the lineup model in `crates/ersatztv/src/config.rs` and bump its
`SUPPORTED_SCHEMA`, regenerate `schema/lineup_config.json`, update `examples/lineup.json` including its `version`.

### Adding a playout item source kind, graphics layer kind, or other playout model change

1. `crates/ersatztv-playout/src/playout.rs` — the enum/struct change.
2. `schema/playout.json` — mirror it by hand, including `$id`; bump `SUPPORTED_SCHEMA`.
3. `crates/ersatztv-channel/src/channel_session.rs` — handle the new variant (`match` arms are exhaustive; the
   compiler will find most of these).
4. `examples/playout/playout.json` — bump `version`; show the change if it is user-facing.
5. Cross-repo: legacy `Core/Next/Playout.cs` and `PlayoutItemConverter.cs`.

### Adding a hardware capability to an existing accel (e.g. "this GPU can tonemap")

1. `crates/lib<accel>-sys/src/lib.rs` — FFI surface, if the driver API is needed.
2. `crates/ffpipeline/src/capabilities/<accel>/{mod.rs, <backend>.rs, stub.rs}` — detect it; **the stub must
   report the capability as absent** so non-native platforms still compile and fall back.
3. `crates/ffpipeline/src/accel/<accel>.rs` — use the capability when building the pipeline.
4. `crates/ffpipeline/src/bin/probe_capabilities.rs` — print it, so users can report what their hardware detects.
5. `crates/ffpipeline/tests/common/shared.rs` (or `tests/<accel>.rs` if the path is accel-only) — a test case that
   exercises the new path; note in the PR whether you ran it on real hardware. If the capability changes
   decoder/encoder selection, `assert_accel_usage` in `tests/common/mod.rs` must still agree with the accel's
   `can_decode`/`can_encode`.

### Adding a new hardware accelerator

Everything in the previous checklist, plus:

1. New `crates/lib<accel>-sys` crate; add to workspace `Cargo.toml` and `ffpipeline/Cargo.toml`.
2. `crates/ffpipeline/src/capabilities/mod.rs` and `src/accel/mod.rs` — register the module.
   The capabilities module's `HAS_PROBE` uses the same `cfg` as its real backend; `describe --probe` lists the accel
   only where it is `true` (`crates/ersatztv-channel/src/runtime_capability.rs`).
3. `crates/ffpipeline/src/hw_accel.rs` — `HardwareAccel` enum variant.
4. `crates/ffpipeline/src/ffmpeg_info.rs` — `KnownHardwareAccel` / `KnownDecoders` / `KnownVideoFilter` entries for
   the ffmpeg hwaccel, decoder and filter names to probe for.
5. `crates/ffpipeline/src/error.rs` — accel-specific error variants.
6. `crates/ersatztv-channel/src/config.rs` — the config-side `HardwareAccel` enum (separate from ffpipeline's) and its
   `to_pipeline()` arm; regenerate `schema/channel_config.json`.
7. New `crates/ffpipeline/tests/<accel>.rs` with a capability probe passed to `hardware_accel` and a
   `shared_tests!` call, like the existing suites.
8. This file — add the accel to the crate list above and the test command list.

### Adding codec/format support to an accel (e.g. "AMF can now hw-decode mpeg2")

1. `crates/ffpipeline/src/ffmpeg_info.rs` — decoder/filter names to detect in the ffmpeg build.
2. `crates/ffpipeline/src/accel/<accel>.rs` — decoder selection and any pix_fmt / hwupload changes.
3. `crates/ffpipeline/src/capabilities/<accel>/` if it depends on hardware generation.
4. `crates/ffpipeline/tests/fixtures/` — a fixture in that codec if none exists, added to the relevant `#[values]`
   lists in `tests/common/shared.rs`.

### Schema versioning

All three JSON contracts are versioned the same way. Each declares `SUPPORTED_SCHEMA { breaking, compatible }` and a
`SCHEMA: VersionedSchema` (`ersatztv-core`) with its URI prefix:

| Contract | Declared in | Version URI |
|---|---|---|
| playout | `crates/ersatztv-playout/src/playout.rs` | `https://ersatztv.org/playout/version/0.<breaking>.<compatible>` |
| channel config | `crates/ersatztv-channel/src/config.rs` | `https://ersatztv.org/channel/version/0.<breaking>.<compatible>` |
| lineup config | `crates/ersatztv/src/config.rs` | `https://ersatztv.org/lineup/version/0.<breaking>.<compatible>` |

Loading fails if the file's `breaking` differs or its `compatible` is newer than what this build supports.

Rule: **any change to a schema bumps `compatible`**, including optional additive fields. Renames, removals, or
semantic changes to existing fields bump `breaking` and reset `compatible` to 0.

Exception: a change that only touches annotations (`description`, `title`, `examples`, or a `default` that records
existing behavior) does not bump. In Rust that means editing `///` doc comments on schema types. Regenerate the schema
and commit it, but leave `SUPPORTED_SCHEMA`, `$id` and the example `version`s alone.

Every property and every enum value needs a description: a `///` comment on the field or variant, or in
`schema/playout.json` a `description` (for a plain `enum`, one on the enum that covers its values).
`crates/ersatztv-core/tests/schema_descriptions.rs` fails otherwise. The docs site generates its reference from these
descriptions, so write them for users.

Differences between the contracts:

- Playout files must carry `version`. Channel and lineup configs may omit it: a missing version reads as 0.0.0, so
  configs written before versioning load until the first breaking bump, then fail with a clear error.
- Channel config checks each source (base and every overlay) before `deep_merge`, and the error names the source.
  An unversioned overlay must fail on a breaking bump, not merge with a changed meaning.
- `$id` is generated from `SCHEMA.uri()` for channel and lineup (regenerate after a bump); `schema/playout.json` is
  edited by hand.

Integrators emit the version they were built against, so a bump requires a matching change in every integrator
(legacy included) before they can be deployed against this build. A breaking channel bump also breaks user-written
overlays; the release notes must tell users to update them.

A schema bump also sets the release version (see "Changelog"): a `breaking` bump makes the next release breaking,
and a `compatible` bump makes it at least a feature release.

## Cross-repo coupling

Changes to the JSON contract affect every integrator. The legacy repo (github.com/ErsatzTV/legacy) is the one the
maintainer keeps in lockstep and is listed here as the concrete example; the docs site (github.com/ErsatzTV/ErsatzTV.org)
is how other integrators learn about the change. **Contributors are not expected to make those changes** — the
maintainer handles the legacy side. Your job is to call it out explicitly in the PR description so it isn't missed:

| Change in next | Legacy file(s) affected |
|---|---|
| `ProbeHint` / `VideoHint` / `AudioHint` / `SubtitleHint` field | `ErsatzTV.Core/Next/Playout.cs`, `ErsatzTV.Infrastructure/Scheduling/PlayoutItemConverter.cs`, possibly `ErsatzTV.Core/Domain/MediaItem/MediaStream.cs` + a migration if the value isn't already stored |
| Any other `playout.rs` model change | `ErsatzTV.Core/Next/Playout.cs`, `PlayoutItemConverter.cs` |
| Playout `SUPPORTED_SCHEMA` bump | `PlayoutItemConverter.PlayoutVersion` in `ErsatzTV.Infrastructure/Scheduling/PlayoutItemConverter.cs` (and whatever other integrators write) |
| Channel config `SUPPORTED_SCHEMA` bump | the channel config version written by `ErsatzTV.Application/Streaming/ChannelConfigConverter.cs`; on a breaking bump, the user-written overlays (`default.json`, `{number}.json` in the next channel config overlays folder, loaded by `NextSessionWorker.cs`) need a release note |
| Lineup config `SUPPORTED_SCHEMA` bump | none in legacy (it never writes `lineup.json`); `ErsatzTV.org/docs-next/` for standalone users |
| `channel.json` field | `ErsatzTV.Core/Next/Config/ChannelConfig.cs` (regenerated from `schema/channel_config.json`; see below) |
| User-visible config or behavior | `ErsatzTV.org/docs-next/` |
| `describe` output (`describe.rs`) | none in legacy yet; `ErsatzTV.org/docs-next/`. Adding a field is compatible; removing, renaming or changing one bumps `DESCRIBE_VERSION` and is `### Breaking` |
| Dynamic source callback (`crates/ersatztv-channel/src/dynamic.rs`) | legacy's fallback filler resolver (`GetFallbackPlayoutJson` in `ErsatzTV/Controllers/InternalController.cs`) and every other resolver, e.g. Tunarr's. Bump the playout schema per "Dynamic source callback" below |

### Dynamic source callback

The request a channel sends to resolve a `dynamic` source and the response it accepts are part of the playout
schema: they are documented in the `DynamicSource` description in `schema/playout.json` and pinned by
`crates/ersatztv-channel/tests/dynamic_contract.rs`. There is no separate callback version; resolvers read the
channel's version from the `x-etv-playout-schema` header or from `describe`. When that test fails, update the
description and bump the playout schema:

- **breaking**: removing or renaming a header, changing a header value's format or meaning, refusing a response that
  loads today, or changing the `start`/`finish` rewrite, the retry rules or how the returned `id` is used;
- **compatible**: a new header, or accepting a response that is refused today.

Changing the playout model changes the response too: `deny_unknown_fields` on `PlayoutItem` would be breaking for
resolvers as well as for playout files.

### Regenerating legacy's C# models

`ChannelConfig.cs` and `Playout.cs` are generated with quicktype. Run from the legacy repo root, with next checked
out beside it as `../next`:

```bash
npx quicktype -s schema ../next/schema/channel_config.json -o ErsatzTV.Core/Next/Config/ChannelConfig.cs \
  --lang cs --namespace "ErsatzTV.Core.Next.Config" --array-type list
npx quicktype -s schema ../next/schema/playout.json -o ErsatzTV.Core/Next/Playout.cs \
  --lang cs --namespace "ErsatzTV.Core.Next" --array-type list
```

quicktype drops some hand edits. Review the diff and restore them:

- `DefaultIgnoreCondition = JsonIgnoreCondition.WhenWritingNull` in `Converter.Settings` (both files);
- `public static class Converter` in `Playout.cs` (quicktype emits `internal`);
- the whitespace-only line quicktype emits before `DateOnlyConverter` (both files).

quicktype names a C# enum after the property that uses it whenever that property has a description or default
next to its `$ref` (e.g. `AudioMode` for the shared `StreamMode`). Give such enums `#[schemars(title = "...")]` in
`config.rs` so the generated names stay stable.

## Changelog

`CHANGELOG.md` follows Keep a Changelog. Add user-visible changes under `## [Unreleased]`, in one of `### Breaking`,
`### Added`, `### Changed`, `### Fixed` or `### Removed`. Write for standalone users and integrators, in this
project's terms (`channel.json` fields, CLI flags, schema versions), not legacy's UI terms. Internal refactors, CI and
test-only changes don't get an entry.

Releases are semver, and before 1.0 the minor version marks breaking changes (`0.B.C`, like the schema versions).
The next version is computed, never chosen by hand (`.github/scripts/next-version.sh`):

- breaking: `[Unreleased]` has `### Breaking`, or a schema `breaking` changed since the last release;
- feature: `[Unreleased]` has `### Added`, or a schema `compatible` changed;
- otherwise a fix.

Use `### Breaking` for anything that can break a consumer of the previous release: a schema `breaking` bump, a
removed or renamed CLI flag or subcommand, a removed or changed HTTP route or HLS output contract, or a changed
default that silently changes output. Name the schema version and link the migration notes in
`ErsatzTV.org/docs-next/`. A newer required ErsatzTV-ffmpeg is not breaking; release notes list the ffmpeg build
automatically.

## Pull request conventions

- PR titles are conventional commits (`feat:`, `fix:`, `refactor:`, `build:`, `docs:`, `test:`, `ci:`, `chore:`,
  optionally scoped like `feat(pipeline):`); PRs are squash-merged and the title becomes the commit message.
- Before opening: `cargo fmt --all`, the clippy command above with `RUSTFLAGS=-Dwarnings`, `cargo test`,
  and `cargo test --package ffpipeline --test software -- --ignored --test-threads 1`. CI builds on Windows, Linux
  (glibc + musl x64, glibc arm64) and macOS (x64 + arm64), so platform-specific code needs a stub path for the
  others.
- User-visible changes add a `CHANGELOG.md` entry (see "Changelog").
- In the PR description, state: which integration suites you ran and on what hardware/ffmpeg build, and any
  cross-repo follow-ups from the table above.
- Keep comments minimal; explain non-obvious *why*, not *what*.
