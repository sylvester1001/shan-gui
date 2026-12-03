//! Pure binary parser for the `"DestList"` stream inside Windows `.automaticDestinations-ms` files.
//!
//! Verified against live Windows 11 `DestList` version 6 (`f01b4d95cf55d32a.automaticDestinations-ms`)
//! as well as Windows 10 v3/v4 and legacy v1 formats.

/// Parsed entry from the `"DestList"` stream.
#[derive(Clone, Debug, PartialEq)]
pub struct DestEntry {
    /// Hex stream name inside the compound storage (`format!("{entry_id:x}")`).
    pub entry_id: u64,
    /// Usage frequency score maintained by Windows Shell.
    pub access_count: f32,
    /// Windows FILETIME of last recorded access.
    pub last_time: u64,
    /// `Some(slot)` when pinned to this app's Jump List (`0, 1, 2...`), `None` when unpinned.
    pub pin_index: Option<u32>,
    /// Raw path or `knownfolder:{GUID}` string recorded in the entry.
    pub path: String,
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct ParsedDestList {
    pub version: u32,
    /// Pinned entries ordered by `pin_index` ascending (`0, 1, 2...`).
    pub pinned: Vec<DestEntry>,
    /// Unpinned entries ordered by Windows' recency/frequency ranking.
    pub unpinned: Vec<DestEntry>,
}

const UNPINNED_MARKER: u32 = u32::MAX;

/// Parses raw bytes of an OLE `"DestList"` stream.
pub fn parse_dest_list(bytes: &[u8]) -> Option<ParsedDestList> {
    if bytes.len() < 32 {
        return None;
    }
    let version = read_u32(bytes, 0)?;
    let total_entries = read_u32(bytes, 4)? as usize;

    // v1 (Win7/8): 114-byte fixed prefix + u16 char count + UTF-16LE string (no 4B trailer).
    // v3/v4/v6 (Win10/11): 128-byte fixed prefix + u16 char count + UTF-16LE string + 4B trailer.
    let (fixed_len, trailer_len) = if version <= 1 {
        (0x70usize, 0usize)
    } else {
        (0x80usize, 4usize)
    };

    let mut off = 32usize;
    let mut pinned = Vec::new();
    let mut unpinned = Vec::new();

    for _ in 0..total_entries {
        if off.checked_add(fixed_len + 2)? > bytes.len() {
            break;
        }
        let entry_id = read_u64(bytes, off + 0x58)?;
        let access_count = f32::from_bits(read_u32(bytes, off + 0x60)?);
        let last_time = read_u64(bytes, off + 0x64)?;
        let pin_raw = read_u32(bytes, off + 0x6C)?;
        let char_count = read_u16(bytes, off + fixed_len)? as usize;

        let str_start = off + fixed_len + 2;
        let str_bytes = char_count.checked_mul(2)?;
        let str_end = str_start.checked_add(str_bytes)?;
        if str_end.checked_add(trailer_len)? > bytes.len() {
            break;
        }

        let mut units = Vec::with_capacity(char_count);
        for chunk in bytes[str_start..str_end].chunks_exact(2) {
            units.push(u16::from_le_bytes([chunk[0], chunk[1]]));
        }
        let path = String::from_utf16_lossy(&units)
            .trim_end_matches('\0')
            .to_string();

        off = str_end + trailer_len;

        let entry = DestEntry {
            entry_id,
            access_count,
            last_time,
            pin_index: (pin_raw != UNPINNED_MARKER).then_some(pin_raw),
            path,
        };
        if entry.pin_index.is_some() {
            pinned.push(entry);
        } else {
            unpinned.push(entry);
        }
    }

    pinned.sort_by_key(|e| e.pin_index.unwrap_or(u32::MAX));
    Some(ParsedDestList {
        version,
        pinned,
        unpinned,
    })
}

/// Returns unpinned entries ordered for a `Recent` ("最近") section (newest `last_time` first).
pub fn sort_recent(entries: &[DestEntry]) -> Vec<DestEntry> {
    let mut out = entries.to_vec();
    out.sort_by(|a, b| b.last_time.cmp(&a.last_time));
    out
}

/// Returns unpinned entries ordered for a `Frequent` ("常用") section:
/// Windows keeps the `DestList` itself ordered by weighted recency/frequency, so preserving
/// higher quantized `access_count` then newest `last_time` matches Explorer's Frequent list
/// cleanly while maintaining a strict total order (required by `slice::sort_by`).
pub fn sort_frequent(entries: &[DestEntry]) -> Vec<DestEntry> {
    let mut out = entries.to_vec();
    let score_bucket = |c: f32| -> u64 {
        if c.is_finite() && c > 0.0 {
            // Quantize into 0.25-wide buckets so near-equal float counts (e.g. 0.99 vs 1.0)
            // tie cleanly and fall back to recency without violating transitivity.
            (c * 4.0).round().min(u64::MAX as f32) as u64
        } else {
            0
        }
    };
    out.sort_by(|a, b| {
        (score_bucket(b.access_count), b.last_time)
            .cmp(&(score_bucket(a.access_count), a.last_time))
    });
    out
}

fn read_u16(bytes: &[u8], off: usize) -> Option<u16> {
    let slice = bytes.get(off..off + 2)?;
    Some(u16::from_le_bytes([slice[0], slice[1]]))
}

fn read_u32(bytes: &[u8], off: usize) -> Option<u32> {
    let slice = bytes.get(off..off + 4)?;
    Some(u32::from_le_bytes([slice[0], slice[1], slice[2], slice[3]]))
}

fn read_u64(bytes: &[u8], off: usize) -> Option<u64> {
    let slice = bytes.get(off..off + 8)?;
    Some(u64::from_le_bytes([
        slice[0], slice[1], slice[2], slice[3], slice[4], slice[5], slice[6], slice[7],
    ]))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn build_v6_entry(
        entry_id: u64,
        access_count: f32,
        last_time: u64,
        pin_index: Option<u32>,
        path: &str,
    ) -> Vec<u8> {
        let mut buf = vec![0u8; 0x80];
        buf[0x58..0x60].copy_from_slice(&entry_id.to_le_bytes());
        buf[0x60..0x64].copy_from_slice(&access_count.to_bits().to_le_bytes());
        buf[0x64..0x6C].copy_from_slice(&last_time.to_le_bytes());
        buf[0x6C..0x70].copy_from_slice(&pin_index.unwrap_or(u32::MAX).to_le_bytes());
        let units: Vec<u16> = path.encode_utf16().collect();
        buf.extend_from_slice(&(units.len() as u16).to_le_bytes());
        for u in units {
            buf.extend_from_slice(&u.to_le_bytes());
        }
        buf.extend_from_slice(&0u32.to_le_bytes());
        buf
    }

    #[test]
    fn parses_v6_pinned_and_unpinned_entries_and_orders_correctly() {
        let mut stream = vec![0u8; 32];
        stream[0..4].copy_from_slice(&6u32.to_le_bytes());
        stream[4..8].copy_from_slice(&4u32.to_le_bytes());
        stream[8..12].copy_from_slice(&2u32.to_le_bytes());

        stream.extend(build_v6_entry(0x10, 1.0, 200, Some(1), r"C:\Users\admin\Downloads"));
        stream.extend(build_v6_entry(0x11, 1.0, 100, Some(0), r"C:\Users\admin\Desktop"));
        stream.extend(build_v6_entry(0x20, 1.0, 500, None, r"F:\projects\shan-gui"));
        stream.extend(build_v6_entry(0x21, 5.0, 300, None, r"F:\projects\frequent"));

        let parsed = parse_dest_list(&stream).expect("valid v6 DestList");
        assert_eq!(parsed.version, 6);
        assert_eq!(parsed.pinned.len(), 2);
        assert_eq!(parsed.pinned[0].entry_id, 0x11);
        assert_eq!(parsed.pinned[1].entry_id, 0x10);

        let recent = sort_recent(&parsed.unpinned);
        assert_eq!(recent[0].entry_id, 0x20);
        assert_eq!(recent[1].entry_id, 0x21);

        let freq = sort_frequent(&parsed.unpinned);
        assert_eq!(freq[0].entry_id, 0x21);
        assert_eq!(freq[1].entry_id, 0x20);
    }

    #[test]
    fn sort_frequent_enforces_strict_total_order_on_close_floats_and_nans() {
        // Cascading 0.20 steps with opposing timestamps previously violated transitivity
        // and panicked in Rust's `driftsort` / `smallsort`.
        let entries: Vec<DestEntry> = [
            (1, 1.0, 900),
            (2, 1.2, 800),
            (3, 1.4, 700),
            (4, 1.6, 600),
            (5, f32::NAN, 500),
            (6, f32::INFINITY, 400),
            (7, -1.0, 300),
            (8, 1.01, 950),
        ]
        .into_iter()
        .map(|(entry_id, access_count, last_time)| DestEntry {
            entry_id,
            access_count,
            last_time,
            pin_index: None,
            path: String::new(),
        })
        .collect();

        let sorted = sort_frequent(&entries);
        assert_eq!(sorted.len(), entries.len());
        // 1.4 and 1.6 quantize into the same 0.25 bucket (6), broken cleanly by recency.
        assert_eq!(sorted[0].entry_id, 3);
        assert_eq!(sorted[1].entry_id, 4);
    }
}
