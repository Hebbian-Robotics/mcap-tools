import { once } from "node:events";
import { createServer } from "node:http";
import { setTimeout } from "node:timers/promises";
import {
  type ChunkIndex,
  type IReadable,
  McapIndexedReader,
  McapWriter,
  TempBuffer,
} from "@mcap/core";
import { expect, test } from "vitest";
import {
  httpRangeReadable,
  RemoteFileError,
  sparseChunkReads,
} from "../src/http-range-readable.js";

type RangeResponse =
  | "partial"
  | "full"
  | "short"
  | "misaligned"
  | "unverified"
  | "resized"
  | 403
  | 503;

async function withRecording(
  content: Uint8Array,
  serve: (
    requestNumber: number,
    range: string,
  ) => RangeResponse | Promise<RangeResponse>,
  run: (readable: IReadable) => Promise<void>,
) {
  let requests = 0;
  const server = createServer(async (request, response) => {
    if (request.method === "HEAD") {
      response.writeHead(200, { "content-length": content.length }).end();
      return;
    }
    const responseKind = await serve(++requests, request.headers.range ?? "");
    if (typeof responseKind === "number") {
      response.writeHead(responseKind).end();
      return;
    }
    const range = request.headers.range?.match(/^bytes=(\d+)-(\d+)$/);
    if (responseKind !== "full" && range) {
      const start = Number(range[1]) + Number(responseKind === "misaligned");
      const end = Number(range[2]) + Number(responseKind === "misaligned");
      if (responseKind !== "unverified")
        response.setHeader(
          "content-range",
          `bytes ${start}-${end}/${content.length + Number(responseKind === "resized")}`,
        );
      response
        .writeHead(206)
        .end(content.subarray(start, end + Number(responseKind !== "short")));
    } else response.end(content);
  });
  server.listen(0, "127.0.0.1");
  await once(server, "listening");
  try {
    const address = server.address();
    if (!address || typeof address === "string")
      throw new Error("No listening port");
    await run(
      httpRangeReadable(`http://127.0.0.1:${address.port}/recording.mcap`),
    );
  } finally {
    server.closeAllConnections();
    await new Promise<void>((resolve, reject) =>
      server.close((error) => (error ? reject(error) : resolve())),
    );
  }
}

test.each([
  ["full", "HTTP 200"],
  ["short", "incorrect byte range length"],
  ["misaligned", "mismatched byte range"],
  ["unverified", "mismatched byte range"],
  ["resized", "mismatched byte range"],
] as const)(
  "rejects a %s response to a byte range request",
  async (responseKind, error) => {
    await withRecording(
      Buffer.from("recording bytes"),
      () => responseKind,
      async (readable) => {
        await expect(readable.read(3n, 6n)).rejects.toThrow(error);
      },
    );
  },
);

test("a transient outage during concurrent indexed playback retries once for all readers", async () => {
  const recording = new TempBuffer();
  const writer = new McapWriter({ writable: recording, chunkSize: 1 });
  await writer.start();
  const channelId = await writer.registerChannel({
    topic: "/samples",
    schemaId: 0,
    messageEncoding: "binary",
    metadata: new Map(),
  });
  const samples = Array.from({ length: 100 }, (_, index) => index);
  for (const sequence of samples) {
    const logTime = BigInt(sequence);
    await writer.addMessage({
      channelId,
      sequence,
      logTime,
      publishTime: logTime,
      data: Uint8Array.of(sequence),
    });
  }
  await writer.end();
  let requests = 0;
  await withRecording(
    recording.get(),
    (request) => {
      requests = request;
      return request === 1 ? 503 : "partial";
    },
    async (readable) => {
      async function play() {
        const reader = await McapIndexedReader.Initialize({ readable });
        const values = [];
        for await (const message of reader.readMessages())
          values.push(message.data[0]);
        return values;
      }
      expect(await Promise.all([play(), play()])).toEqual([samples, samples]);
      expect(requests).toBe(2);
    },
  );
});

test("reads across a page boundary are exact and cannot mutate later reads", async () => {
  const boundary = 4 * 1024 * 1024;
  const content = new Uint8Array(boundary + 5);
  content.set([1, 2, 3, 4, 5, 6, 7], boundary - 2);
  await withRecording(
    content,
    () => "partial",
    async (readable) => {
      const first = await readable.read(BigInt(boundary - 2), 7n);
      expect([...first]).toEqual([1, 2, 3, 4, 5, 6, 7]);
      first.fill(0);
      expect([...(await readable.read(BigInt(boundary - 1), 4n))]).toEqual([
        2, 3, 4, 5,
      ]);
      await expect(readable.read(BigInt(boundary), 6n)).rejects.toThrow(
        RangeError,
      );
    },
  );
});

test("a read larger than a cached page returns every requested byte", async () => {
  const content = Uint8Array.from(
    { length: 4 * 1024 * 1024 + 9 },
    (_, index) => index % 251,
  );
  await withRecording(
    content,
    () => "partial",
    async (readable) => {
      const length = content.length - 4;
      const bytes = await readable.read(3n, BigInt(length));
      expect(Buffer.compare(bytes, content.subarray(3, 3 + length))).toBe(0);
    },
  );
});

test("cancelling an uncached range during download preserves the cancellation reason", async () => {
  const content = new Uint8Array(4 * 1024 * 1024 + 1);
  const seek = new AbortController();
  await withRecording(
    content,
    () => {
      seek.abort();
      return "partial";
    },
    async (readable) => {
      await expect(
        readable
          .read(0n, BigInt(content.length), seek.signal)
          .then((bytes) => bytes.length),
      ).rejects.toMatchObject({ name: "AbortError" });
    },
  );
});

test("denied reads fail immediately and leave the reader usable after access is restored", async () => {
  await withRecording(
    Buffer.from("recording bytes"),
    (request) => (request === 1 ? 403 : "partial"),
    async (readable) => {
      await expect(readable.read(3n, 6n)).rejects.toThrow(RemoteFileError);
      expect(new TextDecoder().decode(await readable.read(3n, 6n))).toBe(
        "ording",
      );
    },
  );
});

function chunkRange({
  chunkStartOffset: start,
  chunkLength,
  messageIndexLength,
}: ChunkIndex) {
  return `bytes=${start}-${start + chunkLength + messageIndexLength - 1n}`;
}

async function interleavedRecording() {
  const recording = new TempBuffer();
  const writer = new McapWriter({ writable: recording, chunkSize: 1 });
  await writer.start();
  const register = (topic: string) =>
    writer.registerChannel({
      topic,
      schemaId: 0,
      messageEncoding: "binary",
      metadata: new Map(),
    });
  const samples = await register("/samples");
  const video = await register("/video");
  const append = (channelId: number, sequence: number, data: Uint8Array) =>
    writer.addMessage({
      channelId,
      sequence,
      logTime: BigInt(sequence),
      publishTime: BigInt(sequence),
      data,
    });
  // Only the two outer samples share pages with the header and summary.
  await append(samples, 0, Uint8Array.of(0));
  const padding = new Uint8Array(4 * 1024 * 1024);
  await append(video, 0, padding);
  for (let sequence = 1; sequence <= 20; sequence++) {
    await append(samples, sequence, Uint8Array.of(sequence));
    await append(video, sequence, Uint8Array.of(100 + sequence));
  }
  await append(video, 21, padding);
  await append(samples, 21, Uint8Array.of(21));
  await writer.end();
  return { content: recording.get(), samples };
}

test("a sparse scan overlaps bounded requests for only the selected chunks and their indexes", async () => {
  const { content, samples } = await interleavedRecording();
  const fetched: string[] = [];
  let active = 0;
  let peak = 0;
  await withRecording(
    content,
    async (_, range): Promise<RangeResponse> => {
      fetched.push(range);
      peak = Math.max(peak, ++active);
      await setTimeout(10);
      active--;
      return "partial";
    },
    async (readable) => {
      const reader = await McapIndexedReader.Initialize({ readable });
      fetched.length = 0;
      const topics = ["/samples"];
      const values = [];
      for await (const message of reader.readMessages({
        topics,
        readOptions: sparseChunkReads(reader, topics),
      }))
        values.push(message.data[0]);
      expect(values).toEqual(Array.from({ length: 22 }, (_, i) => i));
      expect(peak).toBeGreaterThan(1);
      expect(peak).toBeLessThanOrEqual(8);
      const expected = reader.chunkIndexes
        .filter((chunk) => chunk.messageIndexOffsets.has(samples))
        .slice(1, -1)
        .map(chunkRange);
      expect(fetched.sort()).toEqual(expected.sort());

      const video = reader.readMessages({
        topics: ["/video"],
        startingAt: 10n,
        endingBefore: 11n,
      });
      const frames = [];
      for await (const message of video) frames.push(message.data[0]);
      expect(frames).toEqual([110]);
    },
  );
});

test("a retried scan recovers from both requested and speculative access failures", async () => {
  const { content, samples } = await interleavedRecording();
  let allowed: string | undefined;
  await withRecording(
    content,
    async (_, range): Promise<RangeResponse> => {
      // A slow first response lets the speculative requests fail before the
      // reader needs them.
      if (range === allowed) await setTimeout(50);
      else if (allowed) return 403;
      return "partial";
    },
    async (readable) => {
      const reader = await McapIndexedReader.Initialize({ readable });
      const first = reader.chunkIndexes.find(
        (chunk) =>
          chunk.messageIndexOffsets.has(samples) &&
          chunk.messageStartTime === 1n,
      );
      if (!first) throw new Error("Missing first sample");
      allowed = chunkRange(first);
      const topics = ["/samples"];
      const readOptions = sparseChunkReads(reader, topics);
      const stream = reader.readMessages({
        topics,
        readOptions,
        startingAt: 1n,
      });
      expect((await stream.next()).value).toMatchObject({ sequence: 1 });
      await expect(stream.next()).rejects.toThrow(RemoteFileError);
      allowed = undefined;
      const retry = reader.readMessages({
        topics,
        readOptions,
        startingAt: 2n,
      });
      expect((await retry.next()).value).toMatchObject({ sequence: 2 });
      expect((await retry.next()).value).toMatchObject({ sequence: 3 });
    },
  );
});
