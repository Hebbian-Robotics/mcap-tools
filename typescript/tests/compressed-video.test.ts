import { readFileSync } from "node:fs";
import { McapStreamReader } from "@mcap/core";
import { decompress } from "fzstd";
import {
  ALL_FORMATS,
  BufferSource,
  EncodedPacketSink,
  Input,
} from "mediabunny";
import { expect, test } from "vitest";
import {
  compressedVideoData,
  remuxToMp4,
  type VideoPacket,
} from "../src/compressed-video.js";

// A production MCAP writer captured these H.264 access units at irregular times.
// Ignore application metadata: the decoder only needs the standard video schema.
function videoPackets(): VideoPacket[] {
  const reader = new McapStreamReader({
    decompressHandlers: { zstd: (compressed) => decompress(compressed) },
  });
  reader.append(
    new Uint8Array(
      readFileSync(new URL("fixtures/with-video.mcap", import.meta.url)),
    ),
  );
  const videoSchemas = new Set<number>();
  const videoChannels = new Set<number>();
  const packets: VideoPacket[] = [];
  for (let record = reader.nextRecord(); record; record = reader.nextRecord()) {
    if (record.type === "Schema" && record.name === "foxglove.CompressedVideo")
      videoSchemas.add(record.id);
    if (record.type === "Channel" && videoSchemas.has(record.schemaId))
      videoChannels.add(record.id);
    if (record.type === "Message" && videoChannels.has(record.channelId))
      packets.push({
        logTimeNanoseconds: record.logTime,
        data: compressedVideoData(record.data),
      });
  }
  return packets.slice(0, 3);
}

test("remuxing preserves captured frame intervals and picture size", async () => {
  const mp4 = await remuxToMp4(videoPackets(), 16, 8);
  using input = new Input({
    source: new BufferSource(mp4),
    formats: ALL_FORMATS,
  });
  const track = await input.getPrimaryVideoTrack();
  if (!track) throw new Error("No video track");
  expect([track.codec, track.displayWidth, track.displayHeight]).toEqual([
    "avc",
    16,
    8,
  ]);
  const timestamps: number[] = [];
  const packetTypes: string[] = [];
  for await (const packet of new EncodedPacketSink(track).packets()) {
    timestamps.push(packet.timestamp);
    packetTypes.push(packet.type);
  }
  // Players seek to key frames, so a mislabeled delta frame breaks seeking.
  expect(packetTypes).toEqual(["key", "delta", "delta"]);
  expect(timestamps).toHaveLength(3);
  for (const [index, expected] of [0, 0.066667, 0.175111].entries())
    expect(timestamps[index]).toBeCloseTo(expected, 4);
});

test("an empty clip is refused instead of producing an unusable movie", async () => {
  await expect(remuxToMp4([], 16, 8)).rejects.toThrow("No video packets");
});

test("remux rejects a first packet with parameter sets but no key frame", async () => {
  const packets = videoPackets();
  const [first, second] = packets;
  if (!first || !second) throw new Error("Fixture needs two video packets");
  const parameterSets = Uint8Array.of(
    ...[0, 0, 0, 1, 0x67, 0x42, 0xc0, 0x0a],
    ...[0, 0, 0, 1, 0x68, 0xce],
  );
  first.data = Uint8Array.of(...parameterSets, ...second.data);
  await expect(remuxToMp4(packets, 16, 8)).rejects.toThrow(
    "must be a key frame with SPS and PPS",
  );
});

test.each([
  ["short data", [0x1a, 3, 1], "Truncated video message"],
  ["short bytes", [0x22, 3, 1], "Truncated video message"],
  ["short fixed64", [0x21, 1, 2], "Truncated video message"],
  ["short fixed32", [0x25, 1, 2], "Truncated video message"],
  [
    "overlong length",
    [0x1a, ...Array<number>(10).fill(0xff)],
    "Invalid video message varint",
  ],
  [
    "overflowing uint64",
    [0x20, ...Array<number>(9).fill(0xff), 2],
    "Invalid video message varint",
  ],
  ["field zero", [0, 0], "Invalid video message field"],
  ["data stored as a varint", [0x18, 1], "Video data field is not bytes"],
  ["unclosed group", [0x2b], "Truncated video message group"],
  ["mismatched group end", [0x2b, 0x34], "Mismatched protobuf group"],
] as const)(
  "rejects malformed protobuf after valid video data: %s",
  (_, suffix, error) => {
    // A missing payload must not mask a skipped or malformed trailing field.
    const encoded = Uint8Array.of(0x1a, 1, 42, ...suffix);
    expect(() => compressedVideoData(encoded)).toThrow(error);
  },
);

test("video payload survives unknown uint64 and length-delimited fields", () => {
  const encoded = new Uint8Array([
    0x20,
    ...Array<number>(9).fill(0xff),
    1,
    0x2a,
    2,
    8,
    9,
    0x1a,
    2,
    4,
    5,
  ]);
  expect(compressedVideoData(encoded)).toEqual(new Uint8Array([4, 5]));
});

test("video payload uses the last occurrence of the protobuf data field", () => {
  const encoded = Uint8Array.of(
    0x1a,
    1,
    4,
    0x1a,
    2,
    5,
    6,
    // An unknown group also has a field numbered 3, scoped to the group.
    0x2b,
    0x1a,
    1,
    9,
    0x2c,
  );
  expect(compressedVideoData(encoded)).toEqual(Uint8Array.of(5, 6));
});

test("remux rejects packets whose capture times repeat", async () => {
  const packets = videoPackets();
  const [first, second] = packets;
  if (!first || !second) throw new Error("Fixture needs two video packets");
  second.logTimeNanoseconds = first.logTimeNanoseconds;
  await expect(remuxToMp4(packets, 16, 8)).rejects.toThrow(
    "strictly increasing",
  );
});
