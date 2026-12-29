import type { IReadable, McapIndexedReader } from "@mcap/core";
import ky, { HTTPError } from "ky";
import { LRUCache } from "lru-cache";

// WHY: An indexed recording can interleave thousands of small chunks with
// their message indexes. Keep nearby reads local across telemetry and video.
const PAGE_BYTES = 4n * 1024n * 1024n;
const MAX_PAGES = 32;
const SPARSE_WINDOW = 8;
const http = ky.create({
  cache: "no-store",
  retry: {
    limit: 2,
    methods: ["head", "get"],
    retryOnTimeout: true,
    maxRetryAfter: 5000,
  },
});

/** A failed remote read is distinct from a malformed or unindexed MCAP. */
export class RemoteFileError extends Error {}

async function remoteRead<T>(
  operation: () => Promise<T>,
  signal?: AbortSignal,
): Promise<T> {
  try {
    return await operation();
  } catch (error) {
    signal?.throwIfAborted();
    if (error instanceof RemoteFileError) throw error;
    const status =
      error instanceof HTTPError ? ` (HTTP ${error.response.status})` : "";
    throw new RemoteFileError(`Could not read the remote file${status}`, {
      cause: error,
    });
  }
}

async function fileSize(url: string): Promise<bigint> {
  const response = await http.head(url);
  const length = response.headers.get("content-length");
  if (length === null || !/^\d+$/.test(length))
    throw new RemoteFileError("Remote file has no valid content length");
  return BigInt(length);
}

async function readRange(
  url: string,
  start: bigint,
  end: bigint,
  size: bigint,
  signal?: AbortSignal,
): Promise<Uint8Array> {
  const response = await http.get(url, {
    signal,
    // Bound malformed responses while allowing HTTP error bodies on tiny reads.
    maxResponseSize: Math.max(Number(PAGE_BYTES), Number(end - start)),
    headers: { Range: `bytes=${start}-${end - 1n}` },
  });
  if (response.status !== 206) {
    await response.body?.cancel();
    throw new RemoteFileError(
      `Could not read the remote byte range: HTTP ${response.status}`,
    );
  }
  const range = response.headers
    .get("content-range")
    ?.match(/^bytes (\d+)-(\d+)\/(\d+|\*)$/i);
  const [, firstByte, lastByte, total] = range ?? [];
  if (
    firstByte === undefined ||
    lastByte === undefined ||
    total === undefined ||
    BigInt(firstByte) !== start ||
    BigInt(lastByte) !== end - 1n ||
    (total !== "*" && BigInt(total) !== size)
  ) {
    await response.body?.cancel();
    throw new RemoteFileError(
      "Remote file response had a mismatched byte range",
    );
  }
  const bytes = new Uint8Array(await response.arrayBuffer());
  if (BigInt(bytes.length) !== end - start)
    throw new RemoteFileError(
      "Remote file response had an incorrect byte range length",
    );
  return bytes;
}

type ChunkRange = { start: bigint; end: bigint; next?: ChunkRange };

class SparseRanges extends Map<bigint, ChunkRange> {}

/**
 * Pass as readOptions to reader.readMessages({ topics, readOptions }) for a
 * forward scan of sparse topics. The MCAP reader still selects and decodes
 * messages. This hint only schedules the underlying HTTP reads.
 */
export function sparseChunkReads(
  reader: Pick<
    McapIndexedReader,
    "channelsById" | "chunkIndexes" | "dataEndOffset"
  >,
  topics: readonly string[],
): SparseRanges {
  const channels = new Set<number>();
  for (const channel of reader.channelsById.values())
    if (topics.includes(channel.topic)) channels.add(channel.id);

  const plan = new SparseRanges();
  let current: ChunkRange | undefined;
  for (const chunk of reader.chunkIndexes) {
    const { chunkStartOffset: start, chunkLength, messageIndexOffsets } = chunk;
    const end = start + chunkLength + chunk.messageIndexLength;
    if (end - start > PAGE_BYTES || end > reader.dataEndOffset) continue;
    let selected = false;
    let firstIndex = end;
    for (const [channel, offset] of messageIndexOffsets) {
      selected ||= channels.has(channel);
      if (offset < firstIndex) firstIndex = offset;
    }
    if (!selected || firstIndex !== start + chunkLength) continue;
    // Adjacent selected chunks can share a request without reading any gaps.
    if (current?.end === start && end - current.start <= PAGE_BYTES) {
      current.end = end;
    } else {
      const next = { start, end };
      if (current) current.next = next;
      current = next;
    }
    plan.set(start, current);
    // The core reader may begin at any selected channel's message index.
    for (const offset of messageIndexOffsets.values())
      plan.set(offset, current);
  }
  return plan;
}

/** Read an immutable remote file. Each reader owns its bounded cache and in-flight requests. */
export function httpRangeReadable(url: string): IReadable {
  let pendingSize: Promise<bigint> | undefined;
  function size() {
    pendingSize ??= remoteRead(() => fileSize(url)).catch((error: unknown) => {
      pendingSize = undefined;
      throw error;
    });
    return pendingSize;
  }
  const pages = new LRUCache<bigint, Uint8Array>({
    max: MAX_PAGES,
    // Eviction must not interrupt a read that is still in use by a player.
    ignoreFetchAbort: true,
    async fetchMethod(start) {
      const length = await size();
      const end = start + PAGE_BYTES < length ? start + PAGE_BYTES : length;
      return remoteRead(() => readRange(url, start, end, length));
    },
  });
  const chunks = new LRUCache<string, Promise<Uint8Array>>({
    max: SPARSE_WINDOW,
  });
  const active = new Set<Promise<Uint8Array>>();

  function cachedPages(start: bigint, end: bigint) {
    return (
      pages.has(start - (start % PAGE_BYTES)) &&
      pages.has(end - 1n - ((end - 1n) % PAGE_BYTES))
    );
  }

  function fetchChunk(range: ChunkRange, fileLength: bigint) {
    const { start, end } = range;
    const key = `${start}-${end}`;
    const cached = chunks.get(key);
    if (cached) return cached;
    const request = remoteRead(() => readRange(url, start, end, fileLength));
    chunks.set(key, request);
    active.add(request);
    // A failed prefetch may have no caller to evict it before the next scan.
    const finished = () => active.delete(request);
    void request.then(finished, () => {
      finished();
      if (chunks.peek(key) === request) chunks.delete(key);
    });
    return request;
  }

  async function readSparse(range: ChunkRange, fileLength: bigint) {
    const key = `${range.start}-${range.end}`;
    // An overlapping scan may have filled every slot with other ranges.
    while (!chunks.has(key) && active.size >= SPARSE_WINDOW)
      await Promise.race(active).catch(() => {});
    const requested = fetchChunk(range, fileLength);
    let ahead = range.next;
    for (let count = 1; count < SPARSE_WINDOW && ahead; count++) {
      if (active.size >= SPARSE_WINDOW) break;
      if (ahead.end <= fileLength && !cachedPages(ahead.start, ahead.end))
        void fetchChunk(ahead, fileLength);
      ahead = ahead.next;
    }
    return requested;
  }

  return {
    size,
    async read(offset, length, options) {
      const signal = options instanceof AbortSignal ? options : undefined;
      signal?.throwIfAborted();
      if (offset < 0n || length < 0n)
        throw new RangeError(
          "A byte range cannot have a negative offset or length",
        );
      if (length === 0n) return new Uint8Array();
      const end = offset + length;
      const fileLength = await size();
      signal?.throwIfAborted();
      if (end > fileLength)
        throw new RangeError("Byte range extends past the end of the file");
      if (length > PAGE_BYTES)
        return remoteRead(
          () => readRange(url, offset, end, fileLength, signal),
          signal,
        );

      const range =
        options instanceof SparseRanges ? options.get(offset) : undefined;
      if (
        range &&
        range.start <= offset &&
        end <= range.end &&
        range.end <= fileLength &&
        !cachedPages(offset, end)
      ) {
        const data = await readSparse(range, fileLength);
        return data.slice(
          Number(offset - range.start),
          Number(end - range.start),
        );
      }

      const bytes = new Uint8Array(Number(length));
      for (
        let start = offset - (offset % PAGE_BYTES);
        start < end;
        start += PAGE_BYTES
      ) {
        // Let shared requests finish, but stop a superseded seek from
        // scheduling additional page loads.
        signal?.throwIfAborted();
        const page = await pages.forceFetch(start);
        signal?.throwIfAborted();
        bytes.set(
          page.subarray(
            Math.max(0, Number(offset - start)),
            Number(end - start),
          ),
          Math.max(0, Number(start - offset)),
        );
      }
      return bytes;
    },
  };
}
