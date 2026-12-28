"""Transcript file processing for session message processing."""

from __future__ import annotations

import asyncio
import json
import logging
import os
from collections.abc import Sequence
from copy import deepcopy
from typing import cast

import aiofiles
import psycopg

from gobby.sessions.message_stats import MessageStats, StatsRecord, latest_assistant_text
from gobby.sessions.observation_tracker import ObservationTracker
from gobby.sessions.processor_quota import collect_live_quota, latch_quota_end
from gobby.sessions.processor_types import ProcessorHost
from gobby.sessions.transcript_interrupt import lifecycle_interrupt_from_lines
from gobby.sessions.transcript_normalization import normalize_transcript_records
from gobby.sessions.transcript_renderer import RenderState, render_incremental
from gobby.sessions.transcripts.base import (
    ParsedGroupEnd,
    ParsedMessage,
    ParsedToolEvent,
    TranscriptParser,
    TranscriptRecord,
    apply_adjustment,
    raw_lines_from_texts,
)
from gobby.sessions.turn_lifecycle import TurnEvidence, TurnLifecycleReducer

logger = logging.getLogger(__name__)

# Upper bound on transcript bytes one processing pass ingests. A catch-up over a
# large transcript then yields its lock between passes instead of holding it for
# the whole file (a 122 MB Claude transcript held one for 15 minutes, #22884).
CATCHUP_CHUNK_BYTES = 8 * 1024 * 1024


def _parser_source(parser: object | None) -> str | None:
    source = getattr(parser, "cli_name", None)
    return source if isinstance(source, str) else None


def _parser_supports_incremental_state(parser: object | None) -> bool:
    return bool(getattr(parser, "supports_incremental_state", False))


def _parse_incremental_records(
    parser: TranscriptParser,
    lines: list[str],
    *,
    start_index: int,
) -> list[TranscriptRecord]:
    if not _parser_supports_incremental_state(parser):
        return parser.parse_lines(lines, start_index=start_index)

    records: list[TranscriptRecord] = []
    for event in parser.iter_parse_events(raw_lines_from_texts(lines), start_index):
        records.extend(event.records)
    for adjustment in parser.finalize():
        apply_adjustment(records, adjustment)
    return records


class ProcessorTranscriptMixin:
    def _filter_session_title_messages(
        self: ProcessorHost,
        messages: list[ParsedMessage],
    ) -> list[ParsedMessage]:
        """Filter provider-native title metadata out of conversation content."""
        return [m for m in messages if m.content_type != "session_title"]

    async def _process_parsed_batch(
        self: ProcessorHost,
        session_id: str,
        records: Sequence[StatsRecord],
        *,
        publish_occupancy: bool = True,
        live_assistant_text: bool = True,
    ) -> MessageStats:
        """Run fallible batch work and roll back processor-local state on failure."""
        messages = [record for record in records if isinstance(record, ParsedMessage)]
        had_stats = session_id in self._stats
        previous_stats = deepcopy(self._stats.get(session_id))
        hydration_was_skipped = session_id in self._stats_hydration_skipped
        had_render_state = session_id in self._render_states
        previous_render_state = deepcopy(self._render_states.get(session_id))
        try:
            await self._persist_usage_events(
                session_id, messages, publish_occupancy=publish_occupancy
            )
            await self._render_and_broadcast_messages(
                session_id,
                [r for r in records if isinstance(r, ParsedMessage | ParsedGroupEnd)],
                record_observations=True,
            )
            stats = cast(
                MessageStats,
                await self._run_db(self._accumulate_stats, session_id, records),
            )
            # A hidden prompt alone is no activity.
            if self.session_manager and not all(isinstance(r, ParsedGroupEnd) for r in records):
                assistant_text = latest_assistant_text(records)
                await self._run_db(self.session_manager.touch, session_id)
                await self._run_db(
                    self.session_manager.update_stats,
                    session_id,
                    message_count=stats.get("message_count", 0),
                    turn_count=stats.get("turn_count", 0),
                    tool_call_count=stats.get("tool_call_count", 0),
                    new_assistant_content=assistant_text if live_assistant_text else None,
                    refreshed_assistant_content=None if live_assistant_text else assistant_text,
                )
            return stats
        except Exception:
            if had_stats:
                assert previous_stats is not None
                self._stats[session_id] = previous_stats
            else:
                self._stats.pop(session_id, None)
            if hydration_was_skipped:
                self._stats_hydration_skipped.add(session_id)
            else:
                self._stats_hydration_skipped.discard(session_id)
            if had_render_state:
                assert previous_render_state is not None
                self._render_states[session_id] = previous_render_state
            else:
                self._render_states.pop(session_id, None)
            raise

    async def _process_session(
        self: ProcessorHost,
        session_id: str,
        transcript_path: str,
        *,
        at_eof: bool = False,
    ) -> bool:
        """Process one bounded pass of a session; False while a catch-up has bytes left."""
        lock = self._processing_locks.setdefault(session_id, asyncio.Lock())
        try:
            async with lock:
                if self._stopped or self._active_sessions.get(session_id) != transcript_path:
                    return True
                pending_completion = session_id in self._pending_turn_completions
                caught_up = await self._process_session_unlocked(
                    session_id,
                    transcript_path,
                    at_eof=at_eof or pending_completion,
                )
                if caught_up and pending_completion:
                    await self._finish_pending_turn(session_id)
                return caught_up
        finally:
            if session_id not in self._active_sessions:
                self.unregister_session(session_id)

    async def _process_session_unlocked(
        self: ProcessorHost,
        session_id: str,
        transcript_path: str,
        *,
        at_eof: bool = False,
    ) -> bool:
        """Process one bounded pass while the session's processing lock is held.

        A pass reads at most ``CATCHUP_CHUNK_BYTES`` so a long catch-up (a missing
        or stale index sidecar) releases the lock between passes. Returns False
        when the pass stopped before the end of the transcript.
        """
        if not await asyncio.to_thread(os.path.exists, transcript_path):
            return True

        if self.communications_manager:
            try:
                await self.communications_manager.retry_transcript_deliveries(session_id)
            except Exception:
                logger.warning(
                    "Transcript delivery recovery failed for %s", session_id, exc_info=True
                )
        if session_id in self._restored_render_sessions and self.communications_manager:
            state = self._render_states.get(session_id)
            message = state.current_message if state else None
            if message is not None and message.role == "assistant":
                try:
                    delivery = await self._run_db(
                        self.communications_manager.get_transcript_delivery, session_id, message.id
                    )
                except Exception:
                    logger.warning(
                        "Transcript delivery lookup failed for %s", session_id, exc_info=True
                    )
                    delivery = None
                if delivery is not None:
                    # Its durable reservation proves completion. Delivery
                    # recovery is independent of ingesting later text.
                    assert state is not None
                    state.current_message = None
                    state.seen_content.clear()
            self._restored_render_sessions.discard(session_id)

        try:
            transcript_stat = await asyncio.to_thread(os.stat, transcript_path)
        except OSError as exc:
            logger.error(
                "Error stating transcript",
                extra={
                    "session_id": session_id,
                    "transcript_path": transcript_path,
                    "error": str(exc),
                },
            )
            return True

        last_offset = self._byte_offsets.get(session_id, 0)
        previous_state = self._transcript_file_state.get(session_id)
        current_state = (
            transcript_stat.st_dev,
            transcript_stat.st_ino,
            transcript_stat.st_mtime_ns,
        )
        transcript_reset = transcript_stat.st_size < last_offset
        if previous_state is not None:
            transcript_reset = transcript_reset or current_state[:2] != previous_state[:2]
            transcript_reset = transcript_reset or current_state[2] < previous_state[2]
        if transcript_reset:
            logger.info(
                "Transcript changed non-incrementally; resetting processor state",
                extra={"session_id": session_id, "transcript_path": transcript_path},
            )
            await self._reset_transcript_state(session_id, transcript_path)
            self._quota_caught_up.discard(session_id)
            last_offset = 0
        self._transcript_file_state[session_id] = current_state
        # A replaced or truncated transcript is history until a caught-up pass reads it again.
        was_caught_up = session_id in self._quota_caught_up
        replay_boundary = self._mirror_start_offsets.get(session_id)

        if transcript_stat.st_size - last_offset > CATCHUP_CHUNK_BYTES:
            # History ingest will take several passes; publish live occupancy from
            # the tail first so the context-pressure guard is never left reading a
            # pre-catch-up value.
            await self._publish_tail_occupancy(session_id, transcript_path)

        last_index = self._message_indices.get(session_id, -1)
        new_lines: list[str] = []
        new_line_offsets: list[int] = []
        valid_offset = last_offset
        reached_eof = False

        try:
            async with aiofiles.open(transcript_path, "rb") as f:
                await f.seek(last_offset)

                while valid_offset - last_offset < CATCHUP_CHUNK_BYTES:
                    line_start = await f.tell()
                    raw_line = await f.readline()
                    if not raw_line:
                        reached_eof = True
                        break

                    if raw_line.endswith(b"\n"):
                        new_lines.append(raw_line.decode("utf-8", errors="replace"))
                        new_line_offsets.append(line_start)
                        valid_offset = await f.tell()
                    elif at_eof:
                        try:
                            await asyncio.to_thread(json.loads, raw_line)
                        except (json.JSONDecodeError, UnicodeDecodeError):
                            # A completion hook can race the provider's final write.
                            # Leave an incomplete JSON record at the cursor for retry.
                            reached_eof = True
                            break
                        new_lines.append(raw_line.decode("utf-8", errors="replace"))
                        new_line_offsets.append(line_start)
                        valid_offset = await f.tell()
                    else:
                        reached_eof = True
                        break
        except (OSError, UnicodeDecodeError) as e:
            logger.error(
                "Error reading transcript",
                extra={
                    "session_id": session_id,
                    "transcript_path": transcript_path,
                    "error": str(e),
                },
            )
            return True
        caught_up = reached_eof or valid_offset >= transcript_stat.st_size

        if not new_lines:
            latch_quota_end(self._quota_caught_up, session_id, caught_up)
            # An idle parent still ingests subagent appends (plan 2.2.5).
            idle_parser = self._parsers.get(session_id)
            if idle_parser is not None:
                await self._persist_ledger_batch(
                    session_id, transcript_path, _parser_source(idle_parser)
                )
            return True

        await self._run_db(self._revive_expired_terminal_session, session_id)
        parser = self._parsers.get(session_id)
        if not parser:
            return True

        parser_state = (
            parser.snapshot_state() if _parser_supports_incremental_state(parser) else None
        )
        try:
            raw_records = await asyncio.to_thread(
                _parse_incremental_records,
                parser,
                new_lines,
                start_index=last_index + 1,
            )
            parser_source = _parser_source(parser)
            parsed_records = await asyncio.to_thread(
                normalize_transcript_records, raw_records, parser_source
            )
            parsed_messages: list[ParsedMessage] = [
                r for r in parsed_records if isinstance(r, ParsedMessage)
            ]

            floor = self._mirror_start_offsets.get(session_id, 0)
            if self.communications_manager:
                attachment_floor = self.communications_manager.transcript_mirror_start_offset(
                    session_id
                )
                if attachment_floor > floor:
                    floor = attachment_floor
                    self._mirror_start_offsets[session_id] = floor
                    self._mirror_eligible_ids.pop(session_id, None)
                    self._mirror_eligible_lines.pop(session_id, None)
            # A rendered turn spans many records and keeps its first record's id, so
            # eligibility is per record: text written after an attachment that
            # landed mid-turn is still mirrored when that turn completes.
            eligible = self._mirror_eligible_lines.setdefault(session_id, set())
            for parsed_message in parsed_messages:
                line = parsed_message.source_line
                offset = (
                    new_line_offsets[line]
                    if line is not None and 0 <= line < len(new_line_offsets)
                    else last_offset
                )
                if parsed_message.role == "assistant" and offset >= floor:
                    eligible.add(parsed_message.index)

            latest_parsed_index = parsed_messages[-1].index if parsed_messages else last_index
            parsed_messages = self._filter_session_title_messages(parsed_messages)
            stats_records: list[StatsRecord] = [
                *(
                    record
                    for record in parsed_records
                    if isinstance(record, ParsedGroupEnd)
                    or (
                        isinstance(record, ParsedMessage) and record.content_type != "session_title"
                    )
                ),
                *(
                    record
                    for record in parsed_records
                    if parser_source == "agy" and isinstance(record, ParsedToolEvent)
                ),
            ]
            # The ledger runs inside the parser rollback, ahead of the stats: a failure
            # here leaves the stats, the offsets, and the parser as they were before the pass.
            await self._persist_ledger_batch(
                session_id,
                transcript_path,
                parser_source,
                lines=new_lines,
                records=parsed_records,
            )
        except Exception:
            if parser_state is not None:
                parser.hydrate_state(parser_state)
            raise

        session_manager = self.session_manager
        if session_manager is not None and await asyncio.to_thread(
            lifecycle_interrupt_from_lines, parser_source, new_lines
        ):

            def reduce_transcript_interrupt() -> None:
                lifecycle = TurnLifecycleReducer(session_manager)
                current = lifecycle.get(session_id)
                lifecycle.end_turn(
                    session_id,
                    "user_interrupted",
                    TurnEvidence(
                        source=f"{parser_source}.transcript",
                        generation=current.generation,
                        provider_turn_key=current.provider_turn_key,
                        cursor=valid_offset,
                    ),
                )

            await self._run_db(reduce_transcript_interrupt)

        appender = self._index_appenders.get(session_id)
        pending_appender = None
        appender_stat: os.stat_result | None = None
        should_persist_appender = False
        if appender is not None:
            try:
                appender_stat = await asyncio.to_thread(os.stat, transcript_path)
                pending_appender = appender.clone()
                await self._run_db(
                    pending_appender.append_positioned_lines,
                    new_lines,
                    new_line_offsets,
                    mtime_ns=appender_stat.st_mtime_ns,
                    size=valid_offset,
                )
                should_persist_appender = valid_offset == appender_stat.st_size
            except (OSError, ValueError, psycopg.Error) as exc:
                logger.debug(
                    "Failed to update transcript index",
                    extra={
                        "session_id": session_id,
                        "transcript_path": transcript_path,
                        "error": str(exc),
                    },
                )

        if was_caught_up and caught_up and parser_source is not None:
            # Each envelope carries its stream cursor, its byte offset in the transcript.
            positioned = list(zip(new_line_offsets, new_lines, strict=True))
            await collect_live_quota(self, session_id, parser_source, positioned)

        if not stats_records:
            if pending_appender is not None:
                self._index_appenders[session_id] = pending_appender
            if latest_parsed_index > last_index:
                self._message_indices[session_id] = latest_parsed_index
            self._byte_offsets[session_id] = valid_offset
            latch_quota_end(self._quota_caught_up, session_id, caught_up)
            if (
                pending_appender is not None
                and appender_stat is not None
                and should_persist_appender
            ):
                await self._persist_appender_snapshot(
                    session_id,
                    transcript_path,
                    pending_appender,
                    appender_stat,
                )
            return caught_up

        try:
            # A pass that stops short of EOF carries historical occupancy; publishing
            # it would walk the live value backwards through past context epochs.
            stats = await self._process_parsed_batch(
                session_id,
                stats_records,
                publish_occupancy=caught_up,
                live_assistant_text=(
                    was_caught_up
                    or (replay_boundary is not None and last_offset >= replay_boundary)
                ),
            )
        except Exception:
            if parser_state is not None:
                parser.hydrate_state(parser_state)
            raise

        if pending_appender is not None:
            pending_appender.index.session_stats = stats
            self._index_appenders[session_id] = pending_appender
            if appender_stat is not None and should_persist_appender:
                await self._persist_appender_snapshot(
                    session_id,
                    transcript_path,
                    pending_appender,
                    appender_stat,
                )

        self._byte_offsets[session_id] = valid_offset
        self._message_indices[session_id] = latest_parsed_index
        latch_quota_end(self._quota_caught_up, session_id, caught_up)

        logger.debug(
            "Processed transcript messages",
            extra={
                "session_id": session_id,
                "transcript_path": transcript_path,
                "message_count": len(parsed_messages),
            },
        )
        return caught_up

    async def _render_and_broadcast_messages(
        self: ProcessorHost,
        session_id: str,
        messages: Sequence[ParsedMessage | ParsedGroupEnd],
        *,
        record_observations: bool = False,
    ) -> None:
        # Mutated in place rather than copied. _process_parsed_batch, the only
        # production caller, already deep-copied this state three lines before
        # calling here and restores it if the batch raises, so a second copy
        # protected nothing the first does not -- and both ran on the event loop
        # (#20859).
        render_state = self._render_states.get(session_id) or RenderState()
        source = next((m.source for m in messages if isinstance(m, ParsedMessage)), None)
        observation_tracker = (
            ObservationTracker(self._observation_store) if record_observations else None
        )
        if observation_tracker is None:
            completed, render_state = render_incremental(
                messages,
                render_state,
                session_id=session_id,
                source=source,
                observation_tracker=None,
            )
        else:
            completed, render_state = await self._run_db(
                render_incremental,
                messages,
                render_state,
                session_id=session_id,
                source=source,
                observation_tracker=observation_tracker,
            )
        for rendered_msg in completed:
            await self._broadcast_rendered_session_message(
                session_id,
                rendered_msg.to_dict(),
                complete=True,
            )
            if rendered_msg.role == "assistant":
                completion = self._pending_turn_completions.pop(session_id, None)
                if completion is not None:
                    completion.flushed = True
        if any(
            isinstance(message, ParsedMessage)
            and message.role == "user"
            and message.content_type not in ("tool_result", "mcp_tool_result")
            for message in messages
        ):
            self._pending_turn_completions.pop(session_id, None)
        if render_state.current_message:
            await self._broadcast_rendered_session_message(
                session_id,
                render_state.current_message.to_dict(),
                complete=False,
            )
        self._render_states[session_id] = render_state
