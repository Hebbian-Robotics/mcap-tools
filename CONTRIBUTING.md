# Contributing

Install Rust 1.98+ and uv, then run `uv sync`. Python 3.12 is the minimum;
the extension uses Maturin and PyO3 ABI3 wheels. After Rust changes, rebuild the
local extension with `uv run maturin develop`.

## Validate changes

```sh
cargo install cargo-machete --version 0.10.1 --locked
cargo install cargo-deny --version 0.22.3 --locked
cargo machete --with-metadata --skip-target-dir
cargo deny --manifest-path crates/mcap-tools/Cargo.toml --config crates/mcap-tools/deny.toml --all-features --exclude-dev --locked check bans
cargo fmt
cargo clippy --workspace --all-targets --all-features -- -D warnings
cargo test --all-features --locked
uv run ruff check --fix
uv run ruff format
uv run ty check
uv run lint-imports
uv run pytest
```

Use typed public APIs and descriptive names. Test observable results with real
MCAP readers. The Rust writer owns grouping; upstream MCAP owns serialization.
Keep path output and export sequencing in Rust. Python adapts caller-owned
streams, dynamic schema decoders and PyAV. Keep the package independent of its consumers.

## Browser library

Use Node 26 and the pnpm version pinned in `package.json`. Run `pnpm install`,
then `pnpm format && pnpm check`. The TypeScript library ships source modules for
bundlers; `pnpm pack` checks the package contents. Keep browser utilities free
of consumer-specific topics, schemas and UI dependencies.

Browser checks run once on Linux. Changes limited to browser source or its
configuration skip the native OS/Python matrix; native changes retain existing
platform coverage.

## Update dependencies

Review Rust candidates with `cargo upgrade --dry-run --incompatible --pinned`.
Use `cargo update` and `uv lock --upgrade` to refresh resolutions, then validate
and review lockfile changes. Python resolution retains a three-day release-age
guard. Check `uv.lock` for the versions CI tests and `pyproject.toml` for
the minimum versions allowed by the video extra.

Keep unwinding enabled for the PyO3 boundary. Linker and sccache settings stay
machine-local so portable wheel builds do not require a particular linker.

## CI scope and caching

Documentation-only changes run local link checks. If `crates/framekit/README.md`
changes without a native build, CI also runs its Rust example on Linux
with `cargo test --locked -p framekit --doc`. For native changes, CI builds
one ABI3 wheel on each of Linux, macOS, and Windows using Python 3.12. Each job
installs its wheel into separate Python 3.12 and 3.15 environments for the full
Python suite and smoke-tests the base install on both versions. Rust formatting,
Clippy, dependency checks, and Python static checks run once on Linux. Rust
tests run on each OS while uv prepares the Python 3.15 environment.
Jog runs trusted Linux x64 checks and distribution builds. GitHub hosts
fork checks, ARM builds, macOS, Windows and PyPI publishing. Pushes and pull
requests use Intel macOS. Manual runs can use Apple Silicon.
Dev and test builds omit debug symbols to reduce the build cache size.

Push and pull-request validation builds the wheel with Cargo's dev profile
to avoid release optimization and reuse Rust test dependencies where compiler
flags match. Manual workflow runs always exercise the full matrix with
release-profile wheels.
Superseded pull-request runs are cancelled; main runs finish independently so a
later documentation-only push cannot cancel outstanding code checks. Release
workflows are unaffected.

Rust dependency artifacts are cached by platform, build interpreter, toolchain,
and compiler environment. Each native job shares a uv dependency cache across
its two Python test environments. Only main-branch jobs save these caches.
Each native job builds and tests its wheel even when both caches hit.

## Write documentation

Follow the [Google developer documentation style guide](https://developers.google.com/style/highlights).
Keep the README focused on installation and common tasks. Put detailed buffering,
lifecycle and export rules in [the behavior reference](docs/behavior.md). Use
sentence-case headings and descriptive links to official specifications and APIs.

Check local links with `lychee --offline --include-fragments=anchor-only README.md
CONTRIBUTING.md docs/*.md crates/*/README.md typescript/README.md`.
Remove `--offline` to check external references. Link checking does not
check spelling.

## Release and commit history

See [Python releases](docs/releases.md) for wheel builds and publishing. Squash
fixup commits before merging when useful; preserve revisions used by published
packages and Git-pinned consumers. Contributions use [Apache-2.0](LICENSE).
