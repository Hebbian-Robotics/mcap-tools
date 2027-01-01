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
import { readVideoWindow, type VideoMessages } from "../src/video-window.js";

function capturedVideoMessages() {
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
        data: record.data,
      });
  }
  const [first, second, third] = packets;
  if (!first || !second || !third) throw Error("Fixture needs three frames");
  return [first, second, third] as const;
}

const capturedMessages = capturedVideoMessages();
function videoPacket(message: VideoPacket) {
  return { ...message, data: compressedVideoData(message.data) };
}

const firstPacket = videoPacket(capturedMessages[0]);
const capturedPackets = [
  firstPacket,
  videoPacket(capturedMessages[1]),
  videoPacket(capturedMessages[2]),
];

async function inspectMp4(mp4: Uint8Array) {
  using input = new Input({
    source: new BufferSource(mp4),
    formats: ALL_FORMATS,
  });
  const track = await input.getPrimaryVideoTrack();
  if (!track) throw new Error("No video track");
  const timestamps: number[] = [];
  const packetTypes: string[] = [];
  for await (const packet of new EncodedPacketSink(track).packets()) {
    timestamps.push(packet.timestamp);
    packetTypes.push(packet.type);
  }
  return {
    codec: track.codec,
    displayWidth: track.displayWidth,
    displayHeight: track.displayHeight,
    timestamps,
    packetTypes,
  };
}

test("remuxing preserves capture times, picture size and seek points", async () => {
  const nextKeyframe = {
    ...firstPacket,
    logTimeNanoseconds: firstPacket.logTimeNanoseconds + 250_000_000n,
  };
  const mp4 = await inspectMp4(
    await remuxToMp4([...capturedPackets, nextKeyframe], 16, 8),
  );
  expect([mp4.codec, mp4.displayWidth, mp4.displayHeight]).toEqual([
    "avc",
    16,
    8,
  ]);
  expect(mp4.packetTypes).toEqual(["key", "delta", "delta", "key"]);
  for (const [index, expected] of [0, 0.066667, 0.175111, 0.25].entries())
    expect(mp4.timestamps[index]).toBeCloseTo(expected, 4);
});

test("an empty clip is refused instead of producing an unusable movie", async () => {
  await expect(remuxToMp4([], 16, 8)).rejects.toThrow("No video packets");
});

const sequenceParameters = Buffer.from(
  "000000016764000aacb4ff2e02200000030060000014d1e244d4",
  "hex",
);
const pictureParameters = Buffer.from("0000000168ef0fcb", "hex");
const idrPicture = Buffer.from(
  "0000000165888404bfe4ff05e0fef43b53c58fff",
  "hex",
);
const deltaPicture = Buffer.from("00000001419a262097fffee0", "hex");

test.each([
  ["IDR", Buffer.concat([sequenceParameters, pictureParameters, deltaPicture])],
  ["SPS", Buffer.concat([pictureParameters, idrPicture])],
  ["PPS", Buffer.concat([sequenceParameters, idrPicture])],
] as const)("remux rejects a first packet missing %s", async (_, data) => {
  await expect(
    remuxToMp4([{ logTimeNanoseconds: 0n, data }], 16, 8),
  ).rejects.toThrow("must be a key frame with SPS and PPS");
});

test.each([
  [0, 8],
  [16, 0],
])("remux rejects invalid picture dimensions %#", async (width, height) => {
  await expect(remuxToMp4(capturedPackets, width, height)).rejects.toThrow(
    RangeError,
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
    const encoded = Uint8Array.of(0x1a, 1, 42, ...suffix);
    expect(() => compressedVideoData(encoded)).toThrow(error);
  },
);

test("last top-level video field wins across unknown protobuf fields", () => {
  const unknownUint64 = [0x20, ...Array<number>(9).fill(0xff), 1];
  const unknownBytes = [0x2a, 2, 8, 9];
  const nestedVideo = [0x2b, 0x1a, 1, 9, 0x2c];
  const encoded = Uint8Array.of(
    ...[0x1a, 1, 4],
    ...unknownUint64,
    ...unknownBytes,
    ...[0x1a, 2, 5, 6],
    ...nestedVideo,
  );
  expect(compressedVideoData(encoded)).toEqual(Uint8Array.of(5, 6));
});

test("remux rejects packets whose capture times repeat", async () => {
  await expect(remuxToMp4([firstPacket, firstPacket], 16, 8)).rejects.toThrow(
    "strictly increasing",
  );
});

test("seeking restores the preceding independent frame for each camera without including the next window", async () => {
  const [first, delta] = capturedMessages;
  const second = 1_000_000_000n;
  const messages: VideoMessages = async function* (
    topics,
    startingAt,
    endingBefore,
  ) {
    for (const [topic, time, packet] of [
      ["left", 0n, first],
      ["left", 2n, delta],
      ["right", 3n, first],
      ["left", 4n, delta],
      ["right", 5n, delta],
      ["left", 6n, first],
      ["damaged", 4n, delta],
    ] as const) {
      const logTime = time * second;
      if (
        !topics.includes(topic) ||
        logTime < startingAt ||
        logTime >= endingBefore
      )
        continue;
      yield { topic, logTime, data: packet.data };
    }
  };
  const result = await readVideoWindow(
    messages,
    ["left", "right", "damaged"].map((topic) => ({
      id: topic,
      topic,
      startNanoseconds: 0n,
      endNanoseconds: 10n * second,
      width: 16,
      height: 8,
    })),
    4n * second,
    6n * second,
  );
  const left = result.get("left"),
    right = result.get("right");
  if (!left || left instanceof Error || !right || right instanceof Error)
    throw Error("Missing camera window");
  expect(left.startNanoseconds).toBe(0n);
  expect(right.startNanoseconds).toBe(3n * second);
  expect((await inspectMp4(left.bytes)).timestamps).toEqual([0, 2, 4]);
  expect((await inspectMp4(right.bytes)).timestamps).toEqual([0, 2]);
  expect(result.get("damaged")).toBeInstanceOf(Error);
});

test("a held image remains seekable until its display end across windows", async () => {
  const [image] = capturedMessages;
  const second = 1_000_000_000n;
  const messages: VideoMessages = async function* (_topics, start, end) {
    if (start <= 0n && end > 0n)
      yield { topic: "still", logTime: 0n, data: image.data };
  };
  const track = {
    topic: "still",
    id: "still",
    startNanoseconds: 0n,
    endNanoseconds: 0n,
    displayUntilNanoseconds: 7n * second,
    width: 16,
    height: 8,
  };
  for (const [start, expectedDuration] of [
    [0n, 5],
    [5n, 7],
  ] as const) {
    const windows = await readVideoWindow(
      messages,
      [track],
      start * second,
      (start + 5n) * second,
    );
    const video = windows.get("still");
    if (!video || video instanceof Error) throw Error("Missing still");
    using input = new Input({
      source: new BufferSource(video.bytes),
      formats: ALL_FORMATS,
    });
    expect(await input.computeDuration()).toBeCloseTo(expectedDuration, 5);
  }
});
