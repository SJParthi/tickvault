# Runbook — Feed messages that cannot be read

**When to open this page:** a feed message was unreadable, was skipped, or
carried an exchange number we do not know. Nothing here sends a Telegram
message. The numbers are on the server's own `/metrics` page (port 9091), and
some also write a log line.

**What we still have:** the raw bytes. Every message goes to the frame log
(`data/ws_wal/`) before anyone tries to read it, and each day's log is copied to
the storage bucket under `raw-frames/<date>/`. A message we could not read today
can be read again later, once we know its shape.

## What each number means

| Number | Plain meaning | Lost from the database? |
|---|---|---|
| `tv_dhan_feed_drain_frames_total{outcome="unparseable"}` | A message had a part we could not read | Yes, that part (and what follows it, see the bytes below) |
| `tv_dhan_feed_drain_frames_total{outcome="truncated"}` | A message ended in the middle of a part, or was too long | Yes, the end of it |
| `tv_dhan_feed_abandoned_bytes_total` | How many bytes we gave up on, in both cases above | Yes. A Quote is 50 bytes, a Full packet 162 |
| `tv_dhan_feed_unknown_packet_skipped_total` | A part of an unknown kind was stepped over; everything after it was read | Only that one part |
| `tv_dhan_feed_drain_frames_total{outcome="length_mismatch"}` | The length Dhan wrote in the message is not the length we expect | No |
| `tv_dhan_feed_tick_unknown_segment_total` | A price carried an exchange number we do not know | No. It is saved with the segment `UNKNOWN` |
| `tv_dhan_wal_refolded_total{outcome="unparseable"}` / `{outcome="unknown_skipped"}` | The same two things, seen while a restart read the frame log again | As above |
| `tv_dhan_wal_refold_abandoned_bytes_total` | Bytes given up on during such a restart | As above |

A single 1 on any line is one odd message. A number that keeps growing means
the broker changed something: go to "Ask the broker".

## Find the log lines

Both lines are errors, in the hourly `errors.jsonl` files on the server and in
the CloudWatch log group `/tickvault/prod/app`.

| Search for | Code | What the line tells you |
|---|---|---|
| `tick_unknown_segment` | `STORAGE-GAP-01` | `segment_code` (the number we do not know), `security_id`, `frame_seq`, and `origin`: `live`, or `replay` after a restart. Written at the 1st, 2nd, 4th, 8th... such price |
| `replay_unparseable` | `WS-SPILL-04` | How many messages stopped early and how many bytes were lost, one line per re-read |

An unreadable message during the live session writes no log line, on purpose: a
storm of them would flood the log. Read the counters for those.

CloudWatch Logs Insights:

```
fields @timestamp, code, source, segment_code, security_id, frame_seq, abandoned_bytes
| filter source = "tick_unknown_segment" or source = "replay_unparseable"
| sort @timestamp desc | limit 50
```

Rows saved with an exchange number we do not know:

```sql
SELECT ts, security_id, segment, ltp, capture_seq FROM ticks
WHERE ts IN today() AND segment = 'UNKNOWN' LIMIT 50;
```

## Find the raw message

1. Take `frame_seq` from the log line, or `capture_seq` from the row. Both are
   the same kind of number: nanoseconds since 1970 (UTC), so it also tells you
   the second the message arrived.
2. The frame log files are named by the same kind of number. The message is in
   the newest file whose name is not above it: today in `data/ws_wal/` (or its
   `archive/` folder) on the server, older days in the bucket under
   `raw-frames/<date>/`. If it is not there, look in the file just before or
   after: messages can cross by up to a second.
3. **Copy** the file off the server and read the copy. Never move, rename or
   delete anything in that folder.

## Ask the broker

Write to Dhan when the same thing keeps happening on two trading days, or at
once when it is more than a few messages a minute. Follow
`docs/dhan-support/README.md`. Give them the exact time in IST, the security id,
the unknown number (message kind or exchange number), and the first 16 bytes of
the message as hex. Ask what the new kind means and how long it is.

Until they answer, change nothing: the feed keeps reading everything it knows,
and the raw bytes are kept.
