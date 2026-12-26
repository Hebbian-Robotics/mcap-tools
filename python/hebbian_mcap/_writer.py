"""Grouped MCAP writer backed by the shared Rust implementation."""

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


class GroupedMcapWriter(NativeWriter):
    """MCAP writer with per-group chunk streams.

    Usage::

        with GroupedMcapWriter(path) as writer:
            schema_id = writer.register_schema(name, encoding, data)
            channel_id = writer.register_channel(
                topic, message_encoding, schema_id, group="cameras"
            )
            writer.write_message(channel_id, log_time, data, publish_time)
            writer.add_metadata("episode/v1", {...})
    """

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
        chunk_size_by_group = {} if isinstance(chunk_size, int) else dict(chunk_size)
        for group_name, group_chunk_size in chunk_size_by_group.items():
            if group_chunk_size < 1:
                raise ValueError(
                    f"chunk size for group {group_name!r} must be >= 1, got {group_chunk_size}"
                )
        resolved_default_chunk_size = (
            chunk_size if isinstance(chunk_size, int) else default_chunk_size
        )
        if resolved_default_chunk_size < 1:
            parameter_name = "chunk_size" if isinstance(chunk_size, int) else "default_chunk_size"
            raise ValueError(f"{parameter_name} must be >= 1, got {resolved_default_chunk_size}")
        return super().__new__(
            cls,
            str(output) if isinstance(output, Path) else output,
            resolved_default_chunk_size,
            chunk_size_by_group,
            compression,
            library if library is not None else DEFAULT_LIBRARY_IDENTIFIER,
        )
