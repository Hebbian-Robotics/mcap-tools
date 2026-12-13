import type { IReadable } from "@mcap/core";
import ky, { HTTPError } from "ky";
import { LRUCache } from "lru-cache";

// WHY: An indexed recording can interleave thousands of small chunks with
// their message indexes. Keep nearby reads local across telemetry and video.
const PAGE_BYTES = 4n * 1024n * 1024n;
const MAX_PAGES = 32;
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

async function remoteRead<T>(operation: () => Promise<T>): Promise<T> {
  try {
    return await operation();
  } catch (error) {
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
): Promise<Uint8Array> {
  const response = await http.get(url, {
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
      // biome-ignore lint/complexity/useMathMinMax: Math.min cannot represent bigint file offsets.
      const end = start + PAGE_BYTES < length ? start + PAGE_BYTES : length;
      return remoteRead(() => readRange(url, start, end, length));
    },
  });
  return {
    size,
    async read(offset, length) {
      if (offset < 0n || length < 0n)
        throw new RangeError(
          "A byte range cannot have a negative offset or length",
        );
      if (length === 0n) return new Uint8Array();
      const end = offset + length;
      const fileLength = await size();
      if (end > fileLength)
        throw new RangeError("Byte range extends past the end of the file");
      if (length > PAGE_BYTES)
        return remoteRead(() => readRange(url, offset, end, fileLength));

      const bytes = new Uint8Array(Number(length));
      for (
        let start = offset - (offset % PAGE_BYTES);
        start < end;
        start += PAGE_BYTES
      ) {
        const page = await pages.forceFetch(start);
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
