# Browser playback

Small TypeScript modules for browser applications reading recorded robot data.
No React, RUA, LiveKit or native extension is required.

Install from a pinned Git revision (the npm registry is not used):

```sh
pnpm add '@hebbian/mcap-tools@github:Hebbian-Robotics/mcap-tools#<commit>'
```

The package exports TypeScript source for bundlers that support it, such as
Vite. It is separate from the Python and Rust distributions in this repository.

```ts
import { McapIndexedReader } from "@mcap/core";
import { httpRangeReadable } from "@hebbian/mcap-tools/http-range-readable";

const reader = await McapIndexedReader.Initialize({
  readable: httpRangeReadable("/recordings/example.mcap"),
});
```

The server must support HEAD with Content-Length and respond to byte-range
requests with HTTP 206 Partial Content.
Cross-origin servers must allow the requests and expose Content-Length and
Content-Range through CORS. Supply decompression handlers to the MCAP reader
for compressed files.

Use one reader per immutable file and share it across timeline and video
reads. It fetches nearby data in 4 MiB ranges, shares in-flight requests and
keeps the 32 most recently used ranges in memory. Larger individual reads
bypass this cache. Returned bytes are safe to modify.

The reader retries transient HTTP failures up to twice. If a request still
fails or the server returns an invalid range, it throws `RemoteFileError`.
Allow the user to retry. A failed download is insufficient evidence that the
recording lacks an index.

`compressedVideoData` extracts the data field from a
[Foxglove CompressedVideo](https://docs.foxglove.dev/docs/visualization/message-schemas/compressed-video)
protobuf message. `remuxToMp4(packets, width, height)` packages ordered Annex B
H.264 access units without re-encoding. The first packet must be a keyframe with
SPS/PPS; each packet carries its capture time as Unix nanoseconds. Split clips
when picture size changes, and pass packets with strictly increasing capture
times. Remuxing uses [Mediabunny](https://mediabunny.dev/).

`RecordingClock` coordinates `SyncedClip` objects against one Unix-seconds
clock. It pauses time while active clips load, lets failed clips stop blocking
playback and seeks through clips at high playback rates. Call `destroy()` when
unmounting to cancel its animation loop. It uses browser video elements and
animation frames; applications own clip loading and rendering.

Topic interpretation, recording metadata, robot telemetry and UI belong to the
consumer. These modules do not define an application recording format. MCAP
reading uses the official [TypeScript library](https://mcap.dev/docs/typescript/).

Browser utilities and their tests are MIT licensed; see [LICENSE-MIT](../LICENSE-MIT).
