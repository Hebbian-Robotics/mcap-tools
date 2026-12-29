# Browser playback

Small TypeScript modules for browser applications reading recorded robot data.
No React, RUA, LiveKit or native extension is required.

Install the browser package from a pinned Git revision. The example imports
the MCAP reader directly, so include `@mcap/core` in your dependencies.

```sh
pnpm add '@hebbian/mcap-tools@github:Hebbian-Robotics/mcap-tools#<commit>' '@mcap/core@^2.4.0'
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

For a forward scan of small telemetry chunks interleaved with video, pass
`readOptions: sparseChunkReads(reader, topics)` to `reader.readMessages`
with the same `topics` list. Import `sparseChunkReads` from
`@hebbian/mcap-tools/http-range-readable`. The reader uses the chunk and
message indexes to combine adjacent ranges and overlap up to eight requests.
It caches up to eight such ranges of at most 4 MiB each in addition to the page
cache. This trades more requests for less data transferred. Use ordinary reads
for sequential video or short time ranges.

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

For long clips, use `readVideoWindow` from
`@hebbian/mcap-tools/video-window`. Supply a message iterator that accepts
topics, an inclusive start and an exclusive end in nanoseconds, and returns
the topic, log time and protobuf bytes of each message. Give each segment
a unique ID, a topic, its first and last frame times (both inclusive) and
its dimensions. If the last image stays visible after capture, set
`displayUntilNanoseconds` to its exclusive display end. Request all cameras
for the same interval together so the reader can share chunk decompression.
If the previous two seconds contain no usable keyframe, the search extends
back toward the segment start.
Each segment has a 64 MiB limit on messages before the requested start. A
segment that exceeds this limit returns an error.

Each successful result includes an MP4 and its first frame time. For a
`SyncedClip`, set `startTime` to the visible start in Unix seconds and
`durationSeconds` to the visible duration. For example, if a five-second
window starts one second after the MP4's first frame, set `prerollSeconds`
to 1 and `durationSeconds` to 5.

A bad segment returns an error for its ID.
A source read failure rejects the whole window. Abort obsolete reads on seek.
The supplied signal is checked between messages and segments. Pass the
iterator's fourth argument, the signal, as `readOptions` to stop scheduling
HTTP pages after cancellation. Cancellation stops uncached range downloads
larger than 4 MiB. Existing shared page downloads may finish.

`RecordingClock` coordinates `SyncedClip` objects against one Unix-seconds
clock. It pauses time while active clips load, lets failed clips stop blocking
playback and seeks through clips at high playback rates. Use `setClips()` to
replace the buffered clips while keeping time and playback speed. Call `destroy()` when
unmounting to cancel its animation loop. It uses browser video elements and
animation frames; applications own clip loading and rendering.

Topic interpretation, recording metadata, robot telemetry and UI belong to the
consumer. These modules do not define an application recording format. MCAP
reading uses the official [TypeScript library](https://mcap.dev/docs/typescript/).

Browser utilities and their tests are MIT licensed; see [LICENSE-MIT](../LICENSE-MIT).
