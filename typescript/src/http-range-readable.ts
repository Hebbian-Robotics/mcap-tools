import type { IReadable } from "@mcap/core";

async function fileSize(url: string): Promise<bigint> {
  const response = await fetch(url, { method: "HEAD", cache: "no-store" });
  const length = response.headers.get("content-length");
  if (!response.ok || length === null || !/^\d+$/.test(length))
    throw new Error(`Could not size the remote file: ${response.status}`);
  return BigInt(length);
}

/** Read byte ranges of a remotely served file, so only needed chunks travel. */
export function httpRangeReadable(url: string): IReadable {
  let size: Promise<bigint> | undefined;
  return {
    size: () => {
      size ??= fileSize(url).catch((error: unknown) => {
        size = undefined;
        throw error;
      });
      return size;
    },
    async read(offset, length) {
      if (offset < 0n || length < 0n)
        throw new RangeError(
          "A byte range cannot have a negative offset or length",
        );
      if (length === 0n) return new Uint8Array();
      const end = offset + length;
      const response = await fetch(url, {
        headers: { Range: `bytes=${offset}-${end - 1n}` },
        cache: "no-store",
      });
      if (response.status !== 206) {
        await response.body?.cancel();
        throw new Error(
          `Could not read the remote byte range: HTTP ${response.status}`,
        );
      }
      const contentRange = response.headers.get("content-range");
      const range = contentRange?.match(/^bytes (\d+)-(\d+)\/(\d+|\*)$/i);
      const [, firstByte, lastByte, total] = range ?? [];
      const matchesRange =
        firstByte !== undefined &&
        lastByte !== undefined &&
        total !== undefined &&
        BigInt(firstByte) === offset &&
        BigInt(lastByte) === end - 1n &&
        (total === "*" || BigInt(total) >= end);
      if (!matchesRange) {
        await response.body?.cancel();
        throw new Error("Remote file response had a mismatched byte range");
      }
      const bytes = new Uint8Array(await response.arrayBuffer());
      if (BigInt(bytes.length) !== length)
        throw new Error(
          "Remote file response had an incorrect byte range length",
        );
      return bytes;
    },
  };
}
