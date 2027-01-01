# Contributing

Install uv and a Rust toolchain that meets the [workspace minimum](Cargo.toml).
Run `uv sync` to install the Python package and development tools. After Rust
changes, rebuild the local extension with `uv run maturin develop`.

## Validate changes

```sh
cargo install cargo-machete cargo-deny --locked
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

Use the Node version in [.nvmrc](.nvmrc) and pnpm version in [package.json](package.json).
Run `pnpm install`, then `pnpm format && pnpm check`. Use `pnpm pack` to inspect
the TypeScript modules shipped to bundlers. Keep browser utilities free
of consumer-specific topics, schemas and UI dependencies.

## Update dependencies

Review Rust candidates with `cargo upgrade --dry-run --incompatible --pinned`.
Use `cargo update` and `uv lock --upgrade` to refresh resolutions, then validate
and review lockfile changes. Python resolution retains a three-day release-age
guard. Check `uv.lock` for the versions CI tests and `pyproject.toml` for
the minimum versions allowed by the video extra.

Keep unwinding enabled for the PyO3 boundary. Linker and sccache settings stay
machine-local so portable wheel builds do not require a particular linker.

## CI

The [validation workflow](.github/workflows/ci.yml) selects checks by changed
path. Run it manually to exercise the full matrix with release builds.
For a local base-install check, run `python scripts/smoke_wheel.py` in a fresh
environment containing only the built wheel and its required dependencies.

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
