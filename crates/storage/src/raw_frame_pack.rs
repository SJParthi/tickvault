//! A reversible packer for raw WAL segments, in front of the gzip the
//! uploader already writes (owner Quote 68 step 4, 2026-12-24; byte layout:
//! `docs/architecture/raw-frame-pack-format.md`).
//!
//! # What it does
//!
//! Gzip looks back 32 KiB, so it never sees that a contract's packet is almost
//! its previous packet. [`Packer`] removes that repetition first: each frame is
//! walked packet by packet, each packet is XORed with the previous packet that
//! had the same 8-byte header, and only the 2-byte pieces that changed are
//! kept, grouped so that alike bytes sit together. Record headers are kept as
//! columns, with the sequence and the receipt time as differences. The output
//! then goes through the same gzip as before, under the same S3 name.
//!
//! [`RawReader`] gives the recorded bytes back from either form: a packed file
//! starts with [`MAGIC`], a plain one with a WAL record. It has no switch and
//! must stay for as long as one packed file exists.
//!
//! # Why a wrong guess can never lose a byte
//!
//! Only a record that starts with `TVW4` and whose own CRC matches is taken
//! apart, and it is put back with a CRC computed over the rebuilt bytes, which
//! is the CRC it had. Everything else (a torn tail, a damaged stretch, an older
//! record version, a packet whose length field makes no sense) is kept byte for
//! byte. The packet walk reads the length stamped in the packet itself, not a
//! table of Dhan types, so a packet type nobody has seen yet costs size only.
//!
//! Every block carries a check of its recorded bytes, tested BEFORE they are
//! handed out, so a wrong decoder years from now is an error, not wrong data.
//! For kept bytes it is their CRC-32. For records it is the CRC-32 of the
//! list of the records' own CRCs, never of the records themselves: a rebuilt
//! record ends in a CRC that fits whatever was rebuilt, and a CRC-32 run over
//! bytes followed by their own CRC-32 does not depend on those bytes at all,
//! so it would have passed any wrong record (found by the damage test here,
//! 2026-12-24). A cut or damaged file is an error too: a caller must read to the end
//! (`Ok(0)`), which is only given after the total length was checked and
//! nothing followed it.
//!
//! # Complexity
//!
//! Cold path only, on a blocking thread, never the frame drain: O(bytes) with
//! one hash probe per packet. Not O(1) and not claimed. Memory, per side:
//! block buffers of at most about 21 MiB each (three of them on the reader)
//! and [`MAX_HISTORY`] packets of 256 bytes (16 MiB).

// O(1) EXEMPT: begin — cold upload and offline readers, O(bytes) by nature.
use std::collections::HashMap;
use std::io::{Error, ErrorKind, Read, Result, Write};

use flate2::Crc;

use crate::ws_frame_spill::WAL_RESYNC_MAX_FRAME_BYTES;

/// The first eight bytes of a packed file, after gunzip.
pub const MAGIC: [u8; 8] = *b"TVPACK1\n";

/// Most distinct packet headers remembered. Past it a packet with a new
/// header is stored without a difference: more bytes, never wrong ones.
const MAX_HISTORY: usize = 65_536;

/// End of file: the total number of recorded bytes (u64) and nothing after.
const TAG_END: u8 = 0;
/// A run of whole, CRC-valid `TVW4` records.
const TAG_RECORDS: u8 = 1;
/// Bytes kept exactly as recorded.
const TAG_LITERAL: u8 = 2;

/// The only record version taken apart (what the writer has written since
/// 2026-09-02).
const RECORD_MAGIC: &[u8; 4] = b"TVW4";
/// magic(4) type(1) sequence(8) receipt(8) endpoint(1) length(4).
const RECORD_HEADER_BYTES: usize = 26;
/// Header plus the CRC-32 at the end.
const RECORD_OVERHEAD_BYTES: usize = RECORD_HEADER_BYTES + 4;
/// Header columns per record: type, endpoint, length(4), sequence difference
/// (8) and receipt difference (8).
const HEAD_COLUMNS: usize = 22;

/// The packet header a packet is matched on, stored unchanged.
const PACKET_HEADER_BYTES: usize = 8;
/// Longest packet the walk takes apart (its length fits one byte).
const MAX_PACKET_BYTES: usize = 255;

/// Recorded bytes after which a records block is closed.
const BLOCK_BYTES: usize = 16 * 1024 * 1024;
/// Longest record the packer looks for; a longer one is kept as it is.
const MAX_RECORD_BYTES: usize = RECORD_OVERHEAD_BYTES + WAL_RESYNC_MAX_FRAME_BYTES;
/// Most recorded bytes one block may hold: the reader refuses a larger claim
/// before it allocates. Part of the format, so it may only ever grow.
const MAX_BLOCK_RAW_BYTES: usize = BLOCK_BYTES + MAX_RECORD_BYTES;
/// Used-up bytes at the front of the packer's buffer before they are dropped.
const COMPACT_BYTES: usize = 4 * 1024 * 1024;

fn invalid(what: &str) -> Error {
    Error::new(ErrorKind::InvalidData, format!("packed recording: {what}"))
}

/// A short read inside a packed file means the file was cut.
fn cut(e: Error) -> Error {
    if e.kind() == ErrorKind::UnexpectedEof {
        invalid("the file is cut")
    } else {
        e
    }
}

fn crc32(bytes: &[u8]) -> u32 {
    let mut crc = Crc::new();
    crc.update(bytes);
    crc.sum()
}

fn u32_at(bytes: &[u8], at: usize) -> Option<u32> {
    let b = bytes.get(at..at.checked_add(4)?)?;
    Some(u32::from_le_bytes(b.try_into().ok()?))
}

fn u64_at(bytes: &[u8], at: usize) -> Option<u64> {
    let b = bytes.get(at..at.checked_add(8)?)?;
    Some(u64::from_le_bytes(b.try_into().ok()?))
}

/// The wrapping difference `now - before`, small in size for a small step in
/// either direction (zigzag).
fn difference(now: u64, before: u64) -> u64 {
    let d = now.wrapping_sub(before);
    // The sign bit spread over the word: all ones for a step back.
    let sign = 0u64.wrapping_sub(d >> 63);
    (d << 1) ^ sign
}

/// The inverse of [`difference`].
fn add_difference(before: u64, z: u64) -> u64 {
    let sign = 0u64.wrapping_sub(z & 1);
    before.wrapping_add((z >> 1) ^ sign)
}

/// The length of the packet at the start of `rest`, read from the packet's own
/// length field (bytes 1..3 on every feed packet, bytes 0..2 on the swapped
/// header), or 0 when neither reads as a packet that fits.
fn packet_len(rest: &[u8]) -> usize {
    for at in [1usize, 0] {
        if let Some(&[lo, hi]) = rest.get(at..at + 2) {
            let len = usize::from(u16::from_le_bytes([lo, hi]));
            if (PACKET_HEADER_BYTES..=MAX_PACKET_BYTES).contains(&len) && len <= rest.len() {
                return len;
            }
        }
    }
    0
}

/// The size of the whole, CRC-valid `TVW4` record at the start of `rest`.
fn record_len(rest: &[u8], max_record: usize) -> Option<usize> {
    if !rest.starts_with(RECORD_MAGIC) {
        return None;
    }
    let frame = usize::try_from(u32_at(rest, RECORD_HEADER_BYTES - 4)?).ok()?;
    let end = RECORD_HEADER_BYTES.checked_add(frame)?;
    let total = end.checked_add(4)?;
    if total > max_record {
        return None;
    }
    let stored = u32_at(rest, end)?;
    (crc32(rest.get(4..end)?) == stored).then_some(total)
}

/// Two-byte pieces after the header of a packet of `len` bytes.
const fn pieces(len: usize) -> usize {
    (len - PACKET_HEADER_BYTES).div_ceil(2)
}

/// The last packet seen for each 8-byte packet header. The packer and the
/// reader update it with the same packets in the same order.
#[derive(Default)]
struct History {
    // APPROVED: keyed on the whole packet header (type, length, segment AND id), not a bare security_id
    index: HashMap<u64, u32>,
    packets: Vec<[u8; MAX_PACKET_BYTES + 1]>,
}

impl History {
    /// The remembered packet for `header` (all zero the first time), or
    /// `None` once [`MAX_HISTORY`] other headers are held.
    fn slot(&mut self, header: u64) -> Option<&mut [u8; MAX_PACKET_BYTES + 1]> {
        let at = match self.index.get(&header) {
            Some(at) => usize::try_from(*at).ok()?,
            None => {
                let at = self.packets.len();
                if at >= MAX_HISTORY {
                    return None;
                }
                self.index.insert(header, u32::try_from(at).ok()?);
                self.packets.push([0; MAX_PACKET_BYTES + 1]);
                at
            }
        };
        self.packets.get_mut(at)
    }
}

/// What [`Packer::finish`] packed.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct PackSummary {
    /// Recorded bytes taken in.
    pub raw_bytes: u64,
    /// How many of them were kept as they are, outside a records block. On a
    /// healthy segment this is 0, or the torn tail of the last record.
    pub literal_bytes: u64,
}

/// How the packer cuts its blocks. Production uses [`Limits::PRODUCTION`];
/// the tests use small ones to reach every boundary with small files.
#[derive(Debug, Clone, Copy)]
struct Limits {
    block: usize,
    max_record: usize,
}

impl Limits {
    const PRODUCTION: Self = Self {
        block: BLOCK_BYTES,
        max_record: MAX_RECORD_BYTES,
    };
}

/// Packs the recorded bytes written to it into `out`. The output depends on
/// the bytes only, never on how the writes were split. [`Packer::finish`] must
/// be called: without it the file has no end and no reader accepts it.
pub struct Packer<W: Write> {
    out: W,
    limits: Limits,
    /// Bytes not packed yet are `buf[pos..]`.
    buf: Vec<u8>,
    pos: usize,
    begun: bool,
    summary: PackSummary,
    history: History,
    last_seq: u64,
    last_receipt: u64,
    heads: Vec<Vec<u8>>,
    /// One length byte per packet; 0 means "the rest of this frame is in
    /// `kept`".
    lens: Vec<u8>,
    kept: Vec<u8>,
    /// The records' own CRCs, in order.
    crcs: Crc,
    /// XORed packets, one table per packet length.
    rows: Vec<Vec<u8>>,
    masks: Vec<u8>,
    plane: Vec<u8>,
}

impl<W: Write> Packer<W> {
    /// A packer writing to `out`.
    pub fn new(out: W) -> Self {
        Self::with_limits(out, Limits::PRODUCTION)
    }

    fn with_limits(out: W, limits: Limits) -> Self {
        Self {
            out,
            limits,
            buf: Vec::new(),
            pos: 0,
            begun: false,
            summary: PackSummary::default(),
            history: History::default(),
            last_seq: 0,
            last_receipt: 0,
            heads: vec![Vec::new(); HEAD_COLUMNS],
            lens: Vec::new(),
            kept: Vec::new(),
            crcs: Crc::new(),
            rows: vec![Vec::new(); MAX_PACKET_BYTES + 1],
            masks: Vec::new(),
            plane: Vec::new(),
        }
    }

    /// Packs what is left, writes the end mark and gives `out` back.
    ///
    /// # Errors
    /// `out` refused a write.
    pub fn finish(mut self) -> Result<(W, PackSummary)> {
        self.pack_blocks(true)?;
        self.out.write_all(&[TAG_END])?;
        self.out.write_all(&self.summary.raw_bytes.to_le_bytes())?;
        Ok((self.out, self.summary))
    }

    /// Writes every block that can be cut now. Before the end of the input a
    /// block is cut only once a whole block AND the longest record that may
    /// start inside it are here, so where it ends cannot depend on how much
    /// arrived so far.
    fn pack_blocks(&mut self, at_end: bool) -> Result<()> {
        if !self.begun {
            self.out.write_all(&MAGIC)?;
            self.begun = true;
        }
        let whole = self.limits.block + self.limits.max_record;
        loop {
            let waiting = self.buf.len() - self.pos;
            if waiting == 0 || (!at_end && waiting < whole) {
                return Ok(());
            }
            let records_end = self.take_records()?;
            let end = if records_end > self.pos {
                self.write_records_block(records_end)?;
                records_end
            } else {
                let end = self.literal_end();
                self.write_literal_block(end)?;
                end
            };
            self.pos = end;
            if self.pos >= COMPACT_BYTES {
                self.buf.drain(..self.pos);
                self.pos = 0;
            }
        }
    }

    /// Takes apart the whole records at `pos`, up to one block, into the
    /// column buffers. Returns where they end (`pos` when there is none).
    fn take_records(&mut self) -> Result<usize> {
        for column in self.heads.iter_mut().chain(&mut self.rows) {
            column.clear();
        }
        self.lens.clear();
        self.kept.clear();
        self.crcs.reset();
        let mut at = self.pos;
        while at < self.buf.len() && at - self.pos < self.limits.block {
            let Some(len) = record_len(&self.buf[at..], self.limits.max_record) else {
                break;
            };
            self.take_record(at, at + len)
                .ok_or_else(|| invalid("a checked record did not split"))?;
            at += len;
        }
        Ok(at)
    }

    /// Splits the record at `buf[from..to]`, already checked by
    /// [`record_len`]. `None` cannot happen for such a record.
    fn take_record(&mut self, from: usize, to: usize) -> Option<()> {
        let record = self.buf.get(from..to)?;
        let seq = u64_at(record, 5)?;
        let receipt = u64_at(record, 13)?;
        let mut head = [0u8; HEAD_COLUMNS];
        head[0] = *record.get(4)?;
        head[1] = *record.get(21)?;
        head[2..6].copy_from_slice(record.get(22..RECORD_HEADER_BYTES)?);
        head[6..14].copy_from_slice(&difference(seq, self.last_seq).to_le_bytes());
        head[14..].copy_from_slice(&difference(receipt, self.last_receipt).to_le_bytes());
        self.last_seq = seq;
        self.last_receipt = receipt;
        for (column, byte) in self.heads.iter_mut().zip(head) {
            column.push(byte);
        }
        let (body, crc) = record.split_at_checked(record.len().checked_sub(4)?)?;
        self.crcs.update(crc);
        let mut rest = body.get(RECORD_HEADER_BYTES..)?;
        while !rest.is_empty() {
            let len = packet_len(rest);
            self.lens.push(u8::try_from(len).ok()?);
            if len == 0 {
                self.kept.extend_from_slice(rest);
                break;
            }
            let (packet, after) = rest.split_at(len);
            let rows = self.rows.get_mut(len)?;
            let row_at = rows.len();
            rows.extend_from_slice(packet);
            if let Some(before) = self.history.slot(u64_at(packet, 0)?) {
                let row = rows.get_mut(row_at + PACKET_HEADER_BYTES..)?;
                let before = before.get_mut(PACKET_HEADER_BYTES..len)?;
                for (byte, old) in row.iter_mut().zip(before) {
                    let now = *byte;
                    *byte ^= *old;
                    *old = now;
                }
            }
            rest = after;
        }
        Some(())
    }

    fn write_u32(&mut self, n: usize) -> Result<()> {
        let n = u32::try_from(n).map_err(|_| invalid("a block is too long"))?;
        self.out.write_all(&n.to_le_bytes())
    }

    /// Writes the records of `buf[pos..end]` from the column buffers.
    fn write_records_block(&mut self, end: usize) -> Result<()> {
        let raw = end - self.pos;
        self.out.write_all(&[TAG_RECORDS])?;
        self.write_u32(raw)?;
        self.write_u32(self.heads[0].len())?;
        for column in &self.heads {
            self.out.write_all(column)?;
        }
        self.write_u32(self.lens.len())?;
        self.out.write_all(&self.lens)?;
        self.write_u32(self.kept.len())?;
        self.out.write_all(&self.kept)?;
        for len in PACKET_HEADER_BYTES..=MAX_PACKET_BYTES {
            self.write_rows(len)?;
        }
        self.out.write_all(&self.crcs.sum().to_le_bytes())?;
        self.summary.raw_bytes += raw as u64;
        Ok(())
    }

    /// Writes every packet of `len` bytes: the eight header bytes as columns,
    /// then one bit per two-byte piece saying whether it changed, then only
    /// the changed pieces, first bytes apart from second bytes.
    fn write_rows(&mut self, len: usize) -> Result<()> {
        let rows = &self.rows[len];
        let count = rows.len() / len;
        if count == 0 {
            return Ok(());
        }
        for i in 0..PACKET_HEADER_BYTES {
            self.plane.clear();
            self.plane.extend(rows.iter().skip(i).step_by(len));
            self.out.write_all(&self.plane)?;
        }
        let pieces = pieces(len);
        self.masks.clear();
        self.masks.resize(pieces.div_ceil(8) * count, 0);
        for (j, row) in rows.chunks_exact(len).enumerate() {
            for (x, piece) in row[PACKET_HEADER_BYTES..].chunks(2).enumerate() {
                if piece.iter().any(|b| *b != 0) {
                    self.masks[(x / 8) * count + j] |= 1 << (x % 8);
                }
            }
        }
        self.out.write_all(&self.masks)?;
        for i in PACKET_HEADER_BYTES..len {
            let x = (i - PACKET_HEADER_BYTES) / 2;
            let bit = 1u8 << (x % 8);
            let changed = &self.masks[(x / 8) * count..(x / 8 + 1) * count];
            self.plane.clear();
            self.plane.extend(
                rows.iter()
                    .skip(i)
                    .step_by(len)
                    .zip(changed)
                    .filter(|(_, mask)| **mask & bit != 0)
                    .map(|(byte, _)| *byte),
            );
            self.out.write_all(&self.plane)?;
        }
        Ok(())
    }

    /// Where the bytes at `pos`, which start no whole record, stop: at the next
    /// whole record, or after one block. The bytes checksummed while looking
    /// are bounded, so a file made of false record starts stays O(bytes); past
    /// the bound the rest of the block is kept without looking.
    fn literal_end(&self) -> usize {
        let end = (self.pos + self.limits.block).min(self.buf.len());
        let mut budget = 4 * (self.limits.block + self.limits.max_record);
        let mut at = self.pos + 1;
        while at < end {
            let Some(step) = self.buf[at..end].iter().position(|b| *b == RECORD_MAGIC[0]) else {
                return end;
            };
            at += step;
            let rest = &self.buf[at..];
            if rest.starts_with(RECORD_MAGIC) {
                if record_len(rest, self.limits.max_record).is_some() {
                    return at;
                }
                let claimed = u32_at(rest, RECORD_HEADER_BYTES - 4)
                    .and_then(|n| usize::try_from(n).ok())
                    .filter(|n| *n <= self.limits.max_record)
                    .unwrap_or(0);
                if claimed > budget {
                    return end;
                }
                budget -= claimed;
            }
            at += 1;
        }
        end
    }

    fn write_literal_block(&mut self, end: usize) -> Result<()> {
        let raw = end - self.pos;
        self.out.write_all(&[TAG_LITERAL])?;
        self.write_u32(raw)?;
        let bytes = &self.buf[self.pos..end];
        self.out.write_all(bytes)?;
        self.out.write_all(&crc32(bytes).to_le_bytes())?;
        self.summary.raw_bytes += raw as u64;
        self.summary.literal_bytes += raw as u64;
        Ok(())
    }
}

impl<W: Write> Write for Packer<W> {
    fn write(&mut self, bytes: &[u8]) -> Result<usize> {
        self.buf.extend_from_slice(bytes);
        self.pack_blocks(false)?;
        Ok(bytes.len())
    }

    /// Hands on what is already packed. A block still being filled stays here
    /// until it is whole or [`Packer::finish`] is called.
    fn flush(&mut self) -> Result<()> {
        self.out.flush()
    }
}

/// Where a [`RawReader`] is in its input.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ReadState {
    /// Nothing read yet.
    Start,
    /// Not packed: the input is the recording.
    Plain,
    /// Between two blocks of a packed file.
    Packed,
    /// A packed file read to its end, everything checked.
    Done,
    /// A packed file that did not check: every further read is an error.
    Failed,
}

/// Reads a recording back, packed or plain (give it the gunzipped stream).
/// Bytes of a packed file are handed out one checked block at a time; the
/// recording is complete only when a read returned `Ok(0)`.
pub struct RawReader<R: Read> {
    input: R,
    state: ReadState,
    /// Recorded bytes ready to hand out are `out[pos..]`.
    out: Vec<u8>,
    pos: usize,
    raw_bytes: u64,
    history: History,
    last_seq: u64,
    last_receipt: u64,
    heads: Vec<u8>,
    lens: Vec<u8>,
    kept: Vec<u8>,
    rows: Vec<u8>,
    masks: Vec<u8>,
    plane: Vec<u8>,
}

impl<R: Read> RawReader<R> {
    /// A reader over `input`, the gunzipped file.
    pub fn new(input: R) -> Self {
        Self {
            input,
            state: ReadState::Start,
            out: Vec::new(),
            pos: 0,
            raw_bytes: 0,
            history: History::default(),
            last_seq: 0,
            last_receipt: 0,
            heads: Vec::new(),
            lens: Vec::new(),
            kept: Vec::new(),
            rows: Vec::new(),
            masks: Vec::new(),
            plane: Vec::new(),
        }
    }

    /// Reads the first bytes and decides which form this is. A plain recording
    /// keeps them as its first bytes.
    fn detect(&mut self) -> Result<()> {
        let mut first = [0u8; MAGIC.len()];
        let mut have = 0usize;
        while have < first.len() {
            match self.input.read(&mut first[have..]) {
                Ok(0) => break,
                Ok(n) => have += n,
                Err(e) if e.kind() == ErrorKind::Interrupted => {}
                Err(e) => return Err(e),
            }
        }
        let first = &first[..have];
        if first == MAGIC {
            self.state = ReadState::Packed;
        } else if have > 2 && MAGIC.starts_with(first) {
            // Three to seven bytes of the mark: a packed file cut inside it (a
            // torn WAL starts "TV" and then differs).
            return Err(invalid("the file is cut"));
        } else {
            self.out.extend_from_slice(first);
            self.state = ReadState::Plain;
        }
        Ok(())
    }

    fn read_u32(&mut self) -> Result<u32> {
        let mut b = [0u8; 4];
        self.input.read_exact(&mut b).map_err(cut)?;
        Ok(u32::from_le_bytes(b))
    }

    /// A length field, refused when it is over `cap` (before any allocation).
    fn read_len(&mut self, cap: usize) -> Result<usize> {
        usize::try_from(self.read_u32()?)
            .ok()
            .filter(|n| *n <= cap)
            .ok_or_else(|| invalid("a length is out of range"))
    }

    /// Decodes the next block into `out`, or checks the end of the file.
    fn next_block(&mut self) -> Result<()> {
        self.out.clear();
        self.pos = 0;
        let mut tag = [0u8; 1];
        self.input.read_exact(&mut tag).map_err(cut)?;
        let check = match tag[0] {
            TAG_END => return self.check_end(),
            TAG_RECORDS => self.read_records_block()?,
            TAG_LITERAL => {
                let raw = self.read_len(MAX_BLOCK_RAW_BYTES)?;
                fill(&mut self.input, &mut self.out, raw)?;
                crc32(&self.out)
            }
            _ => return Err(invalid("an unknown block")),
        };
        if self.out.is_empty() {
            return Err(invalid("an empty block"));
        }
        if self.read_u32()? != check {
            return Err(invalid("a block does not match its checksum"));
        }
        self.raw_bytes += self.out.len() as u64;
        Ok(())
    }

    fn check_end(&mut self) -> Result<()> {
        let mut total = [0u8; 8];
        self.input.read_exact(&mut total).map_err(cut)?;
        if u64::from_le_bytes(total) != self.raw_bytes {
            return Err(invalid("the total length does not match"));
        }
        // Reading past the end also makes a gzip input check its own trailer.
        // `read`, not `read_exact`: only `Ok(0)` is a clean end. A gzip cut in
        // its trailer answers with an unexpected-end ERROR here.
        let mut extra = [0u8; 1];
        loop {
            match self.input.read(&mut extra) {
                Ok(0) => {
                    self.state = ReadState::Done;
                    return Ok(());
                }
                Ok(_) => return Err(invalid("bytes follow the end")),
                Err(e) if e.kind() == ErrorKind::Interrupted => {}
                Err(e) => return Err(cut(e)),
            }
        }
    }

    /// Rebuilds a records block into `out` and returns its check value.
    fn read_records_block(&mut self) -> Result<u32> {
        let raw = self.read_len(MAX_BLOCK_RAW_BYTES)?;
        let records = self.read_len(raw / RECORD_OVERHEAD_BYTES)?;
        // Every frame byte of the block is a packet byte or a kept byte.
        let frame_bytes = raw - records * RECORD_OVERHEAD_BYTES;
        fill(&mut self.input, &mut self.heads, records * HEAD_COLUMNS)?;
        let packets = self.read_len(frame_bytes)?;
        fill(&mut self.input, &mut self.lens, packets)?;
        let kept = self.read_len(frame_bytes)?;
        fill(&mut self.input, &mut self.kept, kept)?;

        let mut counts = [0usize; MAX_PACKET_BYTES + 1];
        for len in &self.lens {
            counts[usize::from(*len)] += 1;
        }
        if counts[1..PACKET_HEADER_BYTES].iter().any(|n| *n != 0) {
            return Err(invalid("a packet is shorter than its header"));
        }
        // Where each packet length's rows start in `rows`.
        let mut next_row = [0usize; MAX_PACKET_BYTES + 1];
        let mut row_bytes = 0usize;
        for (len, count) in counts.iter().enumerate() {
            next_row[len] = row_bytes;
            row_bytes += len * count;
        }
        if row_bytes + kept != frame_bytes {
            return Err(invalid("the packets do not fill the block"));
        }
        self.rows.clear();
        self.rows.resize(row_bytes, 0);
        for len in PACKET_HEADER_BYTES..=MAX_PACKET_BYTES {
            if counts[len] != 0 {
                self.read_rows(len, next_row[len], counts[len])?;
            }
        }
        self.join_records(raw, records, next_row)
            .ok_or_else(|| invalid("the records do not fill the block"))
    }

    /// The inverse of [`Packer::write_rows`], into `rows[from..]`.
    fn read_rows(&mut self, len: usize, from: usize, count: usize) -> Result<()> {
        let rows = &mut self.rows[from..from + len * count];
        for i in 0..PACKET_HEADER_BYTES {
            fill(&mut self.input, &mut self.plane, count)?;
            for (byte, read) in rows.iter_mut().skip(i).step_by(len).zip(&self.plane) {
                *byte = *read;
            }
        }
        let pieces = pieces(len);
        fill(&mut self.input, &mut self.masks, pieces.div_ceil(8) * count)?;
        // Bits past the last piece mean nothing, so a set one is damage.
        let used = pieces % 8;
        if used != 0
            && self.masks[(pieces / 8) * count..]
                .iter()
                .any(|m| m >> used != 0)
        {
            return Err(invalid("a change mask is out of range"));
        }
        for i in PACKET_HEADER_BYTES..len {
            let x = (i - PACKET_HEADER_BYTES) / 2;
            let bit = 1u8 << (x % 8);
            let masks = &self.masks[(x / 8) * count..(x / 8 + 1) * count];
            let changed = masks.iter().filter(|m| **m & bit != 0).count();
            fill(&mut self.input, &mut self.plane, changed)?;
            let slots = rows
                .iter_mut()
                .skip(i)
                .step_by(len)
                .zip(masks)
                .filter(|(_, mask)| **mask & bit != 0);
            for ((byte, _), read) in slots.zip(&self.plane) {
                *byte = *read;
            }
        }
        Ok(())
    }

    /// Puts the records back together into `out` and returns the CRC-32 of
    /// their CRCs. `None` when the lengths do not add up.
    fn join_records(
        &mut self,
        raw: usize,
        records: usize,
        mut next_row: [usize; MAX_PACKET_BYTES + 1],
    ) -> Option<u32> {
        self.out.reserve(raw);
        let mut crcs = Crc::new();
        let mut lens = self.lens.iter();
        let mut kept = self.kept.as_slice();
        for j in 0..records {
            let mut head = [0u8; HEAD_COLUMNS];
            for (byte, column) in head.iter_mut().zip(self.heads.chunks_exact(records)) {
                *byte = *column.get(j)?;
            }
            self.last_seq = add_difference(self.last_seq, u64_at(&head, 6)?);
            self.last_receipt = add_difference(self.last_receipt, u64_at(&head, 14)?);
            let frame = usize::try_from(u32_at(&head, 2)?).ok()?;
            let start = self.out.len();
            if frame > raw.checked_sub(start + RECORD_OVERHEAD_BYTES)? {
                return None;
            }
            self.out.extend_from_slice(RECORD_MAGIC);
            self.out.push(head[0]);
            self.out.extend_from_slice(&self.last_seq.to_le_bytes());
            self.out.extend_from_slice(&self.last_receipt.to_le_bytes());
            self.out.push(head[1]);
            self.out.extend_from_slice(&head[2..6]);
            let mut left = frame;
            while left > 0 {
                let len = usize::from(*lens.next()?);
                if len == 0 {
                    let (now, after) = kept.split_at_checked(left)?;
                    self.out.extend_from_slice(now);
                    kept = after;
                    break;
                }
                left = left.checked_sub(len)?;
                let row_at = *next_row.get(len)?;
                next_row[len] = row_at + len;
                let packet_at = self.out.len();
                self.out
                    .extend_from_slice(self.rows.get(row_at..row_at + len)?);
                let packet = self.out.get_mut(packet_at..)?;
                if let Some(before) = self.history.slot(u64_at(packet, 0)?) {
                    let before = before.get_mut(PACKET_HEADER_BYTES..len)?;
                    let changed = packet.get_mut(PACKET_HEADER_BYTES..)?;
                    for (byte, old) in changed.iter_mut().zip(before) {
                        *byte ^= *old;
                        *old = *byte;
                    }
                }
            }
            let crc = crc32(self.out.get(start + 4..)?).to_le_bytes();
            self.out.extend_from_slice(&crc);
            crcs.update(&crc);
        }
        (self.out.len() == raw && lens.next().is_none() && kept.is_empty()).then(|| crcs.sum())
    }
}

/// Fills `into` with exactly `len` bytes of `input`.
fn fill<R: Read>(input: &mut R, into: &mut Vec<u8>, len: usize) -> Result<()> {
    into.clear();
    into.resize(len, 0);
    input.read_exact(into).map_err(cut)
}

impl<R: Read> Read for RawReader<R> {
    fn read(&mut self, into: &mut [u8]) -> Result<usize> {
        if into.is_empty() {
            return Ok(0);
        }
        loop {
            if self.pos < self.out.len() {
                let n = into.len().min(self.out.len() - self.pos);
                into[..n].copy_from_slice(&self.out[self.pos..self.pos + n]);
                self.pos += n;
                return Ok(n);
            }
            let step = match self.state {
                ReadState::Start => self.detect(),
                ReadState::Plain => return self.input.read(into),
                ReadState::Packed => self.next_block(),
                ReadState::Done => return Ok(0),
                ReadState::Failed => Err(invalid("an earlier read of this file failed")),
            };
            if let Err(e) = step {
                self.state = ReadState::Failed;
                self.out.clear();
                self.pos = 0;
                return Err(e);
            }
        }
    }
}
// O(1) EXEMPT: end

#[cfg(test)]
mod tests;
