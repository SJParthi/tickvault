# The packed raw recording (TVPACK1)

> **Status (2026-12-24, owner Quote 68 step 4):** the reader is in place; the
> writer (`crates/storage/src/raw_frame_pack.rs`) is switched OFF
> (`[raw_frame_archive] pack_segments = false`), so no stored file is packed
> yet. It goes on only after the conditions in the "Switch" row of Quote 68
> step 4 (daily-universe rule file) are recorded. The reader must be able to
> read these bytes for as long as one packed file exists.
> **Who needs this:** any program other than tickvault that reads
> `s3://tv-<env>-cold/raw-frames/`. Running `gunzip` alone is not enough for a
> file uploaded with the switch on.

## 1. The easy way

```
tv-raw-unpack <in.wal.gz> <out.wal>
```

It takes an old or a new file, writes the exact recorded bytes to a new file,
and prints their length and SHA-256. Both must equal the object's `raw-len`
and `raw-sha256` metadata.

Where to get the tool:

- **Build it (any machine, the owner's Mac included)**, from a checkout of
  tickvault with the Rust version its `rust-toolchain.toml` names:

  ```
  cargo build --release --locked -p tickvault-app --bin tv-raw-unpack
  ```

  The program is then `target/release/tv-raw-unpack`.
- **Ready made, for Linux ARM64 only:** every release stores it at
  `s3://tv-prod-cold/deploys/<commit>/tv-raw-unpack`. The deploy does not
  install it on the server.

Limit: the Brutex read-only role can read `raw-frames/` but not `deploys/`, and
the ready-made file does not run on a Mac, so Brutex needs the built one, or a
reader written from this document, before the switch goes on.

## 2. How to tell the two forms apart

The key and the suffix did not change: `raw-frames/<IST date>/<segment>.wal.gz`.
Gunzip the object and look at the first bytes:

| First bytes | What it is |
|---|---|
| `TVW` (or nothing: an empty segment) | The recording itself, as before |
| `TVPACK1\n` (hex `54 56 50 41 43 4b 31 0a`) | A packed recording, laid out as below |

Packed objects also carry the S3 metadata `packing = tvpack1`. Old objects are
never rewritten.

## 3. Layout

All numbers are little-endian. After the 8-byte mark come blocks, then one end
mark.

| Tag | Block | Content |
|---|---|---|
| `0` | End | `u64` total recorded bytes. Nothing may follow |
| `1` | Records | A run of whole records (section 4) |
| `2` | Kept bytes | `u32` n, n bytes exactly as recorded, `u32` CRC-32 of them |

A block holds 1 to 20,971,550 recorded bytes (16 MiB plus the longest record).
A reader refuses a larger claim before it allocates.

CRC-32 is the IEEE one (reflected, polynomial `EDB88320`), as in gzip and in
the WAL.

## 4. A records block

Only version 4 WAL records whose own CRC matched when they were packed are
stored this way. Such a record is: `TVW4`, type (1), sequence (8), receipt time
(8), endpoint (1), frame length (4), the frame, CRC-32 of everything after
`TVW4`.

1. `u32` recorded bytes in the block, `u32` n records.
2. 22 columns of n bytes: type; endpoint; the 4 bytes of the frame length; the
   8 bytes of the sequence difference; the 8 bytes of the receipt difference.
   A difference is to the previous record of the FILE (0 before the first),
   wrapping, then folded so that small steps either way are small numbers:
   `(d << 1) ^ (all ones if d is negative else 0)`.
3. `u32` m, then m packet lengths of one byte. Walking the frames in order, each
   length takes that many bytes of the frame; a `0` means the rest of this frame
   is in the kept bytes of step 4. No other length is below 8.
4. `u32` k, then k kept frame bytes.
5. For each packet length L from 8 to 255 that occurs, with c packets of it, in
   order of appearance:
   - 8 columns of c bytes: the packet's first 8 bytes, unchanged;
   - the rest of the packet is split into 2-byte pieces (the last may be 1
     byte). One bit per piece says whether it changed: `ceil(pieces / 8)`
     columns of c bytes, lowest bit first;
   - for each piece, the first bytes of the packets where it changed, then their
     second bytes.
6. `u32` check: the CRC-32 of the n record CRCs, each as 4 bytes, in order. (Not
   of the records: a CRC-32 over bytes followed by their own CRC-32 is the same
   whatever the bytes are, so it would accept a wrong record.)

"Changed" means changed against the last packet of the FILE that had the same 8
first bytes; the stored piece is the XOR of the two. The first such packet is
compared with zeros. Bytes past the end of a shorter earlier packet are zero, or
what a longer one left there. At most 65,536 different first-8-byte values are
remembered; a packet with a further one is stored as it is and not remembered.

A record's magic and CRC are not stored: they are written back when unpacking.

## 5. Rules

- A reader has the recording only after it reached the end mark, checked the
  total and saw that nothing follows. Any mismatch on the way is an error.
- The packer may change; what it writes must stay inside this layout. A layout
  change needs a new mark (`TVPACK2`), and this reader stays.
- `golden_packed_file_still_unpacks` holds one packed file of every kind of
  content and fails the build if it no longer reads back.
