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

const MAX_PREROLL_MIB = 64;
const MAX_PREROLL_BYTES = MAX_PREROLL_MIB * 1024 * 1024;
const INITIAL_LOOKBACK_NANOSECONDS = 2_000_000_000n;

type Track = {
  segment: VideoSegment;
  packets: VideoPacket[];
  prerollBytes: number;
  error?: Error;
};

function asError(error: unknown) {
  return error instanceof Error ? error : new Error(String(error));
}

function keyframeAtOrBefore(target: bigint) {
  return (packet: VideoPacket) =>
    packet.logTimeNanoseconds <= target && isRandomAccessPacket(packet.data);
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
        throw new Error(
          `Video keyframe search exceeded ${MAX_PREROLL_MIB} MiB`,
        );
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
  const tracks = new Map<string, Track>();
  for (const segment of segments) {
    if (
      segment.startNanoseconds >= endingBefore ||
      (segment.displayUntilNanoseconds ?? segment.endNanoseconds + 1n) <=
        startingAt
    )
      continue;
    if (tracks.has(segment.id)) throw new Error("Duplicate video segment ID");
    tracks.set(segment.id, { segment, packets: [], prerollBytes: 0 });
  }
  let missing = [...tracks.values()];
  let end = endingBefore;
  let lookback = INITIAL_LOOKBACK_NANOSECONDS;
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
      return !track.packets.some(keyframeAtOrBefore(startingAt));
    });
    end = start;
    lookback *= 2n;
  }
  const windows = new Map<string, VideoWindow | Error>();
  for (const { segment, packets, error } of tracks.values()) {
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
      const first = packets.findLastIndex(keyframeAtOrBefore(target));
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
