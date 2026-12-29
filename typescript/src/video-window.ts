import {
  compressedVideoData,
  isRandomAccessPacket,
  remuxToMp4,
  type VideoPacket,
} from "./compressed-video.js";

/** A continuous H.264 segment. Both capture timestamps are inclusive. */
export interface VideoSegment {
  id: string;
  topic: string;
  startNanoseconds: bigint;
  endNanoseconds: bigint;
  /** Exclusive end of a held image, when it outlasts the last captured packet. */
  displayUntilNanoseconds?: bigint;
  width: number;
  height: number;
}

export interface VideoWindow {
  /** First decodable frame, possibly before the requested time. */
  startNanoseconds: bigint;
  bytes: Uint8Array<ArrayBuffer>;
}

export type VideoMessages = (
  topics: string[],
  startingAt: bigint,
  endingBefore: bigint,
  signal?: AbortSignal,
) => AsyncIterable<{ topic: string; logTime: bigint; data: Uint8Array }>;

// A damaged stream without an independent frame must not retain the whole
// recording when the user seeks near the end.
const MAX_PREROLL_BYTES = 64 * 1024 * 1024;
type Track = {
  segment: VideoSegment;
  packets: VideoPacket[];
  prerollBytes: number;
  error?: Error;
};

function asError(error: unknown) {
  return error instanceof Error ? error : new Error(String(error));
}

function addPacket(
  track: Track,
  message: { logTime: bigint; data: Uint8Array },
  startingAt: bigint,
) {
  const { segment } = track;
  if (
    track.error ||
    message.logTime < segment.startNanoseconds ||
    message.logTime > segment.endNanoseconds
  )
    return;
  try {
    if (message.logTime < startingAt) {
      track.prerollBytes += message.data.byteLength;
      if (track.prerollBytes > MAX_PREROLL_BYTES)
        throw new Error("Video keyframe search exceeded 64 MiB");
    }
    track.packets.push({
      logTimeNanoseconds: message.logTime,
      data: compressedVideoData(message.data),
    });
  } catch (error) {
    track.error = asError(error);
    track.packets.length = 0;
  }
}

/**
 * Read all overlapping cameras together so the indexed reader can reuse shared
 * chunks. A bad packet only invalidates its segment. I/O errors fail the read.
 */
export async function readVideoWindow(
  messages: VideoMessages,
  segments: readonly VideoSegment[],
  startingAt: bigint,
  endingBefore: bigint,
  signal?: AbortSignal,
): Promise<Map<string, VideoWindow | Error>> {
  signal?.throwIfAborted();
  if (startingAt >= endingBefore)
    throw new RangeError("A video window must have positive duration");
  const tracks: Track[] = [];
  const ids = new Set<string>();
  for (const segment of segments) {
    if (
      segment.startNanoseconds >= endingBefore ||
      (segment.displayUntilNanoseconds ?? segment.endNanoseconds + 1n) <=
        startingAt
    )
      continue;
    if (ids.has(segment.id)) throw new Error("Duplicate video segment ID");
    ids.add(segment.id);
    tracks.push({ segment, packets: [], prerollBytes: 0 });
  }
  let missing = tracks;
  let end = endingBefore;
  // Most cameras insert a keyframe every second. For slow or interrupted
  // streams, extend the search without re-reading any message interval.
  let lookback = 2_000_000_000n;
  while (missing.length) {
    const byTopic = new Map<string, Track[]>();
    let earliest = startingAt;
    for (const track of missing) {
      const { topic, startNanoseconds } = track.segment;
      if (startNanoseconds < earliest) earliest = startNanoseconds;
      const group = byTopic.get(topic) ?? [];
      group.push(track);
      byTopic.set(topic, group);
    }
    let start = startingAt - lookback;
    if (start < earliest) start = earliest;
    for await (const message of messages(
      [...byTopic.keys()],
      start,
      end,
      signal,
    )) {
      signal?.throwIfAborted();
      for (const track of byTopic.get(message.topic) ?? []) {
        addPacket(track, message, startingAt);
      }
      if (missing.every((track) => track.error)) break;
    }
    signal?.throwIfAborted();
    missing = missing.filter((track) => {
      if (track.error || track.segment.startNanoseconds >= start) return false;
      return !track.packets.some(
        (packet) =>
          packet.logTimeNanoseconds <= startingAt &&
          isRandomAccessPacket(packet.data),
      );
    });
    end = start;
    lookback *= 2n;
  }
  const windows = new Map<string, VideoWindow | Error>();
  for (const { segment, packets, error } of tracks) {
    signal?.throwIfAborted();
    try {
      if (error) throw error;
      packets.sort((first, second) =>
        Number(first.logTimeNanoseconds - second.logTimeNanoseconds),
      );
      const target =
        segment.startNanoseconds > startingAt
          ? segment.startNanoseconds
          : startingAt;
      const first = packets.findLastIndex(
        (packet) =>
          packet.logTimeNanoseconds <= target &&
          isRandomAccessPacket(packet.data),
      );
      const keyframe = packets[first];
      if (!keyframe)
        throw new Error(
          "No independently decodable video frame at the requested time",
        );
      let displayEnd = segment.displayUntilNanoseconds;
      if ((displayEnd ?? segment.endNanoseconds) >= endingBefore)
        displayEnd = endingBefore;
      const bytes = await remuxToMp4(
        packets.slice(first),
        segment.width,
        segment.height,
        displayEnd,
      );
      windows.set(segment.id, {
        startNanoseconds: keyframe.logTimeNanoseconds,
        bytes,
      });
    } catch (error) {
      windows.set(segment.id, asError(error));
    }
  }
  signal?.throwIfAborted();
  return windows;
}
