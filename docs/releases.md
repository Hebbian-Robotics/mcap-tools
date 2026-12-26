# Publish Python releases

The `publish.yml` workflow builds ABI3 wheels for CPython 3.12+: Linux
(glibc 2.17+, x86_64/aarch64), macOS (x86_64/aarch64) and Windows (x86_64).
The Intel macOS wheel is cross-compiled; native macOS tests run on ARM.

## Configure publishing

Use PyPI's [trusted publisher setup](https://docs.pypi.org/trusted-publishers/adding-a-publisher)
with these repository-specific values:

| Field | Value |
| --- | --- |
| Project | `hebbian-mcap` |
| Owner | `Hebbian-Robotics` |
| Repository | `mcap-tools` |
| Workflow | `publish.yml` |
| GitHub environment | `pypi` |

Create the matching GitHub environment. If its `PYPI_API_TOKEN` secret is set,
the workflow uses that token instead of trusted publishing and disables OIDC
attestations. Never commit publishing credentials.

## Build and publish

1. Run the workflow manually with publishing disabled to inspect artifacts.
2. To publish, select its `publish` input or push a `v<package-version>` tag.
   All wheel and source builds must succeed first.
3. Verify a clean consumer install:

   ```sh
   uv pip install --only-binary :all: hebbian-mcap
   ```

Consumers can then update their package versions or Git source pins.

## FFmpeg distribution decision

Keep PyAV in the optional video extra. [PyAV provides FFmpeg wheels](https://github.com/PyAV-Org/PyAV)
for Linux, macOS and Windows. The base wheel needs no video libraries. Before
changing the backend, run the same capture fixtures on each platform and verify
the lossless RGB encoder, JPEG and PNG decoding, irregular packet timestamps,
unchanged H.264 payloads and decoder pixel limits.

- [ffmpeg-next](https://crates.io/crates/ffmpeg-next) is widely used but
  describes its maintenance focus as compatibility with FFmpeg releases.
- [rsmpeg](https://github.com/larksuite/rsmpeg) supports static and dynamic
  linking. Either would require a plan to provide compatible FFmpeg libraries
  for each wheel target and keep the base installation independent.
- The current image export path uses `libx264rgb`. The [FFmpeg license notes](https://www.ffmpeg.org/doxygen/trunk/md_LICENSE.html)
  list libx264 among libraries that require a GPL-enabled FFmpeg build. Review
  the exact build and redistribution requirements before bundling binaries.

Revisit direct bindings if measurements show the codec adapter is a bottleneck,
or a Rust-only application needs to produce MP4 without Python.
