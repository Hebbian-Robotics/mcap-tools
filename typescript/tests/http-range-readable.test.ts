import { once } from "node:events";
import { createServer } from "node:http";
import {
  type IReadable,
  McapIndexedReader,
  McapWriter,
  TempBuffer,
} from "@mcap/core";
import { expect, test } from "vitest";
import {
  httpRangeReadable,
  RemoteFileError,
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
  serve: (requestNumber: number) => RangeResponse,
  run: (readable: IReadable) => Promise<void>,
  contentLength: string | null = String(content.length),
) {
  let requests = 0;
  const server = createServer((request, response) => {
    if (request.method === "HEAD") {
      if (contentLength !== null)
        response.setHeader("content-length", contentLength);
      response.writeHead(200).end();
      return;
    }
    const responseKind = serve(++requests);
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

test.each([null, "not-a-length"])(
  "rejects a HEAD response without a usable content length",
  async (contentLength) => {
    await withRecording(
      Buffer.from("recording bytes"),
      () => "partial",
      async (readable) => {
        await expect(readable.read(0n, 1n)).rejects.toThrow(RemoteFileError);
      },
      contentLength,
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

test("a persistent outage exhausts both retries before failing", async () => {
  let requests = 0;
  await withRecording(
    Buffer.from("recording bytes"),
    () => {
      requests += 1;
      return 503;
    },
    async (readable) => {
      await expect(readable.read(3n, 6n)).rejects.toThrow(RemoteFileError);
      expect(requests).toBe(3);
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
