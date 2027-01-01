from collections.abc import Mapping
from enum import StrEnum
from pathlib import Path
from typing import IO, NewType, Self

from ._native import DEFAULT_CHUNK_SIZE_BYTES, DEFAULT_LIBRARY_IDENTIFIER, NativeWriter

SchemaId = NewType("SchemaId", int)
ChannelId = NewType("ChannelId", int)
NO_SCHEMA_ID = SchemaId(0)


class CompressionType(StrEnum):
    ZSTD = "zstd"
    NONE = "none"


def _positive_chunk_size(parameter: str, size: int) -> int:
    if size < 1:
        raise ValueError(f"{parameter} must be >= 1, got {size}")
    return size


class GroupedMcapWriter(NativeWriter):
    """Write MCAP channels with independently buffered groups."""

    def __new__(
        cls,
        output: Path | str | IO[bytes],
        *,
        chunk_size: int | Mapping[str, int] = DEFAULT_CHUNK_SIZE_BYTES,
        default_chunk_size: int = DEFAULT_CHUNK_SIZE_BYTES,
        compression: CompressionType | str = CompressionType.ZSTD,
        library: str | None = None,
    ) -> Self:
        """Configure one chunk target for every group or targets by group name.

        Groups omitted from a mapping use ``default_chunk_size``.
        """
        if isinstance(chunk_size, int):
            chunk_size_by_group = {}
            default_chunk_size = _positive_chunk_size("chunk_size", chunk_size)
        else:
            chunk_size_by_group = dict(chunk_size)
            for group, size in chunk_size_by_group.items():
                _positive_chunk_size(f"chunk size for group {group!r}", size)
            default_chunk_size = _positive_chunk_size("default_chunk_size", default_chunk_size)
        return super().__new__(
            cls,
            str(output) if isinstance(output, Path) else output,
            default_chunk_size,
            chunk_size_by_group,
            compression,
            library if library is not None else DEFAULT_LIBRARY_IDENTIFIER,
        )
