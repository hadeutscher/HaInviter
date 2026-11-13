# Dependency and build compatibility

## Release tracks

Rust is pinned in `rust-toolchain.toml` and the Docker builder; update both
from the [official stable channel manifest](https://static.rust-lang.org/dist/channel-rust-stable.toml).
The builder and runtime use Debian trixie together so the server's glibc
requirements match its runtime. The Dockerfile frontend follows its stable major.

Cargo requirements select stable direct dependencies; `Cargo.lock` records the
resolved client, server and development-helper graphs. Cargo's registry policy
requires packages to have been published for at least three days; releases newer
than that remain deferred until they qualify. Refresh the lockfile with
`cargo update`, then validate with `--locked`. Some stable Dioxus packages require
prerelease `const-serialize` packages transitively; these are upstream constraints,
not independently selected prerelease tracks.

Dioxus and its CLI must stay on compatible releases. Check
[crates.io](https://crates.io/) and the
[Dioxus releases](https://github.com/DioxusLabs/dioxus/releases).
The CLI is downloaded for each native build architecture. Do not override the
client/server feature sets or target in `dx bundle`: it infers them from Cargo's
`web` and `server` features, and explicit overrides replace that inference.
The bundle build uses the committed lockfile. The WASM release profile preserves
custom sections for wasm-bindgen: stripping them before its processing removes
the binding metadata on current LLVM toolchains. Dioxus optimizes the processed
module afterward. Native release binaries retain symbol stripping.

PostgreSQL images and the embedded development database follow the existing
major track. The helper uses upstream's major-version requirement, allowing
maintenance updates without selecting a new major for a persistent data directory.
A database-major change requires a separate backup and migration procedure.
The embedded helper retains Zonky binaries and rustls; production does not build it.

GitHub Actions use upstream stable major tags on GitHub-hosted Ubuntu runners.
Check each action's official releases and migration notes when changing majors.
Artifact upload/download actions must support the same artifact format. The
publication workflow builds natively for each supported architecture, then merges
the digests into the existing `master` and `latest` tags.

## Router compiler compatibility

The `Routable` derive emits nested error-enum constructors inside `map_err` for
route segments whose error type is uninhabited. Rust's unreachable-code analysis
reports the outer constructor call even though application routing is valid.
The lint exception is scoped to the route module, leaving strict warning
checks enabled elsewhere. Recheck it when upgrading the compiler or Dioxus.
The relevant upstream generator is
[`segment.rs`](https://github.com/DioxusLabs/dioxus/blob/v0.7.10/packages/router-macro/src/segment.rs).

## Validation

Run formatting, strict Clippy with `server,dev-db`, a WASM check with `web`, and
server tests against a dedicated scratch PostgreSQL database. Set
`HAINVITER_REQUIRE_DB=1` so database failures cannot silently skip the end-to-end
test. Run `dx bundle --release --locked --debug-symbols=false` to validate the
production client/server bundle. CI publishes only on its existing push/tag or
manual triggers; no deployment is part of this workflow.
