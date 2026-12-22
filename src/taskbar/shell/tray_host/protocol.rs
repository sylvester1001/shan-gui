//! Pure Win32 `SHELLTRAYDATA` (`WM_COPYDATA` `dwData == 1`), `WINNOTIFYICONIDENTIFIER`
//! (`dwData == 3`), and `Shell_NotifyIcon` callback message encoder.

use smallvec::SmallVec;
use windows::Win32::Foundation::{LPARAM, LRESULT, WPARAM};
use windows::Win32::UI::WindowsAndMessaging::{
    WM_CONTEXTMENU, WM_LBUTTONDBLCLK, WM_LBUTTONDOWN, WM_LBUTTONUP, WM_MBUTTONDOWN, WM_MBUTTONUP,
    WM_MOUSEMOVE, WM_RBUTTONDOWN, WM_RBUTTONUP,
};

pub const SHELLTRAYDATA_SIGNATURE: u32 = 0x3475_3423;
pub const COPYDATA_APPBAR: usize = 0;
pub const COPYDATA_TRAY_NOTIFY: usize = 1;
pub const COPYDATA_SERVICE_OBJECT: usize = 2;
pub const COPYDATA_GET_ICON_RECT: usize = 3;

pub const NIM_ADD: u32 = 0x0000_0000;
pub const NIM_MODIFY: u32 = 0x0000_0001;
pub const NIM_DELETE: u32 = 0x0000_0002;
pub const NIM_SETFOCUS: u32 = 0x0000_0003;
pub const NIM_SETVERSION: u32 = 0x0000_0004;

pub const NIF_MESSAGE: u32 = 0x0000_0001;
pub const NIF_ICON: u32 = 0x0000_0002;
pub const NIF_TIP: u32 = 0x0000_0004;
pub const NIF_STATE: u32 = 0x0000_0008;
pub const NIF_INFO: u32 = 0x0000_0010;
pub const NIF_GUID: u32 = 0x0000_0020;
pub const NIF_SHOWTIP: u32 = 0x0000_0080;

pub const NIS_HIDDEN: u32 = 0x0000_0001;

const NIN_SELECT: u32 = 0x0400; // WM_USER + 0
const NIN_POPUPOPEN: u32 = 0x0406;
const NIN_POPUPCLOSE: u32 = 0x0407;
const WM_MOUSELEAVE_MSG: u32 = 0x02A3;

/// Wire header size: signature (4) + dwMessage (4).
const SHELLTRAY_HEADER_LEN: usize = 8;
/// Base `NOTIFYICONDATA_WIRE` header: cbSize + hWnd + uID + uFlags + uCallbackMessage + hIcon.
const NID_BASE_LEN: usize = 24;
/// V1 Unicode `NOTIFYICONDATA_WIRE` end (64 UTF-16 `szTip` units).
const NID_V1_TIP_END: usize = 24 + 64 * 2; // 152
/// V2+ Unicode `NOTIFYICONDATA_WIRE` `szTip` end (128 UTF-16 units).
const NID_V2_TIP_END: usize = 24 + 128 * 2; // 280
const NID_STATE_OFFSET: usize = 280;
const NID_STATE_MASK_OFFSET: usize = 284;
const NID_VERSION_OFFSET: usize = 800;
const NID_GUID_OFFSET: usize = 936;
const NID_GUID_END: usize = 952;

/// Wire size of `WINNOTIFYICONIDENTIFIER` (`WM_COPYDATA` `dwData == 3`).
const ICON_RECT_WIRE_LEN: usize = 40;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct WireGuid {
    pub data1: u32,
    pub data2: u16,
    pub data3: u16,
    pub data4: [u8; 8],
}

impl WireGuid {
    pub fn is_zero(self) -> bool {
        self.data1 == 0 && self.data2 == 0 && self.data3 == 0 && self.data4 == [0; 8]
    }

    pub fn to_braced_upper(self) -> String {
        format!(
            "{{{:08X}-{:04X}-{:04X}-{:02X}{:02X}-{:02X}{:02X}{:02X}{:02X}{:02X}{:02X}}}",
            self.data1,
            self.data2,
            self.data3,
            self.data4[0],
            self.data4[1],
            self.data4[2],
            self.data4[3],
            self.data4[4],
            self.data4[5],
            self.data4[6],
            self.data4[7],
        )
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ParsedTrayPacket {
    pub dw_message: u32,
    pub hwnd_raw: isize,
    pub uid: u32,
    pub flags: u32,
    pub callback_message: u32,
    pub hicon_raw: isize,
    pub tip: Option<String>,
    pub state: Option<(u32, u32)>,
    /// Raw union value at offset 800 (`uTimeout` / `uVersion`), present whenever the wire
    /// struct is large enough.
    pub raw_version_field: Option<u32>,
    pub guid: Option<WireGuid>,
}

impl ParsedTrayPacket {
    /// Explicit version supplied on `NIM_SETVERSION` (valid values 0, 3, 4).
    pub fn explicit_version(&self) -> Option<u32> {
        if self.dw_message == NIM_SETVERSION {
            self.raw_version_field.filter(|&v| v <= 4)
        } else {
            None
        }
    }

    /// Infers `NOTIFYICON_VERSION` when an already-running app re-registers via `NIM_ADD` /
    /// `NIM_MODIFY` without repeating `NIM_SETVERSION` (e.g. `tern.exe` sends `NIM_MODIFY`
    /// with `uVersion == 4` and `NIF_SHOWTIP`).
    pub fn inferred_version(&self) -> u32 {
        if (self.flags & NIF_INFO) == 0 {
            match self.raw_version_field {
                Some(3) => return 3,
                Some(4) => return 4,
                _ => {}
            }
        }
        if (self.flags & NIF_SHOWTIP) != 0 {
            4
        } else {
            0
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ParsedIconRectRequest {
    pub dw_message: u32,
    pub hwnd_raw: isize,
    pub uid: u32,
    pub guid: Option<WireGuid>,
}

/// Parses a raw `SHELLTRAYDATA` buffer delivered via `WM_COPYDATA` (`dwData == 1`).
///
/// Uses explicit little-endian byte reads bounded by both `buf.len()` and `nid.cbSize`
/// so truncated or 32-bit-handle wire packets can never read out of bounds.
pub fn parse_shell_tray_data(buf: &[u8]) -> Option<ParsedTrayPacket> {
    if buf.len() < SHELLTRAY_HEADER_LEN + NID_BASE_LEN {
        return None;
    }
    let signature = read_u32(buf, 0)?;
    if signature != SHELLTRAYDATA_SIGNATURE {
        return None;
    }
    let dw_message = read_u32(buf, 4)?;
    let nid = &buf[SHELLTRAY_HEADER_LEN..];

    let cb_size = read_u32(nid, 0)? as usize;
    if cb_size < NID_BASE_LEN {
        return None;
    }
    let avail = nid.len().min(cb_size);
    if avail < NID_BASE_LEN {
        return None;
    }

    // Win32 User/GDI handles in `SHELLTRAYDATA` are always 32-bit sign-extended on x64.
    let hwnd_raw = read_u32(nid, 4)? as i32 as isize;
    let uid = read_u32(nid, 8)?;
    let flags = read_u32(nid, 12)?;
    let callback_message = read_u32(nid, 16)?;
    let hicon_raw = read_u32(nid, 20)? as i32 as isize;

    let tip = if (flags & NIF_TIP) != 0 {
        if avail >= NID_V2_TIP_END {
            Some(read_utf16_z(&nid[24..NID_V2_TIP_END]))
        } else if avail >= NID_V1_TIP_END {
            Some(read_utf16_z(&nid[24..NID_V1_TIP_END]))
        } else {
            None
        }
    } else {
        None
    };

    let state = if (flags & NIF_STATE) != 0 && avail >= NID_STATE_MASK_OFFSET + 4 {
        Some((
            read_u32(nid, NID_STATE_OFFSET)?,
            read_u32(nid, NID_STATE_MASK_OFFSET)?,
        ))
    } else {
        None
    };

    let raw_version_field = (avail >= NID_VERSION_OFFSET + 4)
        .then(|| read_u32(nid, NID_VERSION_OFFSET))
        .flatten();

    let guid = if (flags & NIF_GUID) != 0 && avail >= NID_GUID_END {
        read_guid(nid, NID_GUID_OFFSET)?
    } else {
        None
    };

    Some(ParsedTrayPacket {
        dw_message,
        hwnd_raw,
        uid,
        flags,
        callback_message,
        hicon_raw,
        tip,
        state,
        raw_version_field,
        guid,
    })
}

/// Parses a `WINNOTIFYICONIDENTIFIER` payload delivered via `WM_COPYDATA` (`dwData == 3`)
/// for `Shell_NotifyIconGetRect`.
pub fn parse_icon_rect_request(buf: &[u8]) -> Option<ParsedIconRectRequest> {
    if buf.len() < ICON_RECT_WIRE_LEN {
        return None;
    }
    if read_u32(buf, 0)? != SHELLTRAYDATA_SIGNATURE {
        return None;
    }
    let dw_message = read_u32(buf, 4)?;
    // offset 8..12 = cbSize, offset 12..16 = dwPadding
    let hwnd_raw = read_u32(buf, 16)? as i32 as isize;
    let uid = read_u32(buf, 20)?;
    let guid = read_guid(buf, 24)?;
    Some(ParsedIconRectRequest {
        dw_message,
        hwnd_raw,
        uid,
        guid,
    })
}

/// Packs a signed `(x, y)` or `(width, height)` pair into a Win32 `MAKELONG` `LRESULT`
/// as expected by `shell32!Shell_NotifyIconGetRect`.
pub fn pack_xy_lresult(x: i32, y: i32) -> LRESULT {
    let packed = ((y as i16 as u16 as u32) << 16) | (x as i16 as u16 as u32);
    LRESULT(packed as i32 as isize)
}

fn read_u32(slice: &[u8], offset: usize) -> Option<u32> {
    let bytes: [u8; 4] = slice.get(offset..offset + 4)?.try_into().ok()?;
    Some(u32::from_le_bytes(bytes))
}

fn read_u16(slice: &[u8], offset: usize) -> Option<u16> {
    let bytes: [u8; 2] = slice.get(offset..offset + 2)?.try_into().ok()?;
    Some(u16::from_le_bytes(bytes))
}

fn read_guid(slice: &[u8], offset: usize) -> Option<Option<WireGuid>> {
    let g = WireGuid {
        data1: read_u32(slice, offset)?,
        data2: read_u16(slice, offset + 4)?,
        data3: read_u16(slice, offset + 6)?,
        data4: slice.get(offset + 8..offset + 16)?.try_into().ok()?,
    };
    Some((!g.is_zero()).then_some(g))
}

fn read_utf16_z(bytes: &[u8]) -> String {
    let mut units = Vec::with_capacity(bytes.len() / 2);
    for chunk in bytes.chunks_exact(2) {
        let u = u16::from_le_bytes([chunk[0], chunk[1]]);
        if u == 0 {
            break;
        }
        units.push(u);
    }
    String::from_utf16_lossy(&units).trim().to_string()
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TrayClickKind {
    Left,
    DoubleLeft,
    Right,
    Middle,
}

fn pack_u16_pair(lo: u16, hi: u16) -> usize {
    (lo as usize) | ((hi as usize) << 16)
}

fn encode_events(
    version: u32,
    uid: u32,
    events: &[u32],
    cursor_x: i32,
    cursor_y: i32,
) -> SmallVec<[(WPARAM, LPARAM); 3]> {
    let mut out = SmallVec::new();
    if version >= 4 {
        let xy = pack_u16_pair(cursor_x as i16 as u16, cursor_y as i16 as u16);
        let uid16 = uid as u16;
        for &ev in events {
            let lp = pack_u16_pair(ev as u16, uid16) as isize;
            out.push((WPARAM(xy), LPARAM(lp)));
        }
    } else {
        let wp = WPARAM(uid as usize);
        for &ev in events {
            out.push((wp, LPARAM(ev as isize)));
        }
    }
    out
}

/// Encodes the exact `(WPARAM, LPARAM)` callback message sequence expected by a tray icon
/// window for classic (`uVersion < 3`), v3 (`NIN_SELECT` + `WM_CONTEXTMENU`), and
/// `NOTIFYICON_VERSION_4` icons.
pub fn build_click_messages(
    version: u32,
    uid: u32,
    click: TrayClickKind,
    cursor_x: i32,
    cursor_y: i32,
) -> SmallVec<[(WPARAM, LPARAM); 3]> {
    let events: &[u32] = match click {
        TrayClickKind::Left => {
            // Explorer sends `NIN_SELECT` for both v3 and v4 icons.
            if version >= 3 {
                &[WM_LBUTTONDOWN, WM_LBUTTONUP, NIN_SELECT]
            } else {
                &[WM_LBUTTONDOWN, WM_LBUTTONUP]
            }
        }
        TrayClickKind::DoubleLeft => &[WM_LBUTTONDBLCLK, WM_LBUTTONUP],
        TrayClickKind::Right => {
            if version >= 3 {
                &[WM_RBUTTONDOWN, WM_RBUTTONUP, WM_CONTEXTMENU]
            } else {
                &[WM_RBUTTONDOWN, WM_RBUTTONUP]
            }
        }
        TrayClickKind::Middle => &[WM_MBUTTONDOWN, WM_MBUTTONUP],
    };
    encode_events(version, uid, events, cursor_x, cursor_y)
}

/// Encodes pointer hover enter/leave notifications for tray icons (`NIN_POPUPOPEN`/`CLOSE` on v4).
pub fn build_hover_messages(
    version: u32,
    uid: u32,
    enter: bool,
    cursor_x: i32,
    cursor_y: i32,
) -> SmallVec<[(WPARAM, LPARAM); 3]> {
    let events: &[u32] = match (enter, version >= 4) {
        (true, true) => &[WM_MOUSEMOVE, NIN_POPUPOPEN],
        (true, false) => &[WM_MOUSEMOVE],
        (false, true) => &[WM_MOUSELEAVE_MSG, NIN_POPUPCLOSE],
        (false, false) => &[WM_MOUSELEAVE_MSG],
    };
    encode_events(version, uid, events, cursor_x, cursor_y)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn make_v4_packet(dw_message: u32, flags: u32) -> Vec<u8> {
        let mut buf = vec![0u8; SHELLTRAY_HEADER_LEN + 956];
        buf[0..4].copy_from_slice(&SHELLTRAYDATA_SIGNATURE.to_le_bytes());
        buf[4..8].copy_from_slice(&dw_message.to_le_bytes());
        let nid = &mut buf[SHELLTRAY_HEADER_LEN..];
        nid[0..4].copy_from_slice(&956u32.to_le_bytes());
        nid[4..8].copy_from_slice(&0x0012_3456u32.to_le_bytes()); // hwnd
        nid[8..12].copy_from_slice(&7u32.to_le_bytes()); // uid
        nid[12..16].copy_from_slice(&flags.to_le_bytes());
        nid[16..20].copy_from_slice(&0x8001u32.to_le_bytes()); // WM_APP + 1
        nid[20..24].copy_from_slice(&0x0001_0005u32.to_le_bytes()); // hicon
        for (i, unit) in "微信".encode_utf16().enumerate() {
            nid[24 + i * 2..24 + i * 2 + 2].copy_from_slice(&unit.to_le_bytes());
        }
        nid[NID_STATE_OFFSET..NID_STATE_OFFSET + 4].copy_from_slice(&NIS_HIDDEN.to_le_bytes());
        nid[NID_STATE_MASK_OFFSET..NID_STATE_MASK_OFFSET + 4]
            .copy_from_slice(&NIS_HIDDEN.to_le_bytes());
        nid[NID_VERSION_OFFSET..NID_VERSION_OFFSET + 4].copy_from_slice(&4u32.to_le_bytes());
        // GUID {1DBDCF9B-3DE2-6248-57A3-4EDFC7FDE29D}
        nid[NID_GUID_OFFSET..NID_GUID_OFFSET + 4].copy_from_slice(&0x1DBD_CF9Bu32.to_le_bytes());
        nid[NID_GUID_OFFSET + 4..NID_GUID_OFFSET + 6].copy_from_slice(&0x3DE2u16.to_le_bytes());
        nid[NID_GUID_OFFSET + 6..NID_GUID_OFFSET + 8].copy_from_slice(&0x6248u16.to_le_bytes());
        nid[NID_GUID_OFFSET + 8..NID_GUID_END]
            .copy_from_slice(&[0x57, 0xA3, 0x4E, 0xDF, 0xC7, 0xFD, 0xE2, 0x9D]);
        buf
    }

    #[test]
    fn parses_full_unicode_shell_tray_packet_and_rejects_bad_signature() {
        let buf = make_v4_packet(
            NIM_ADD,
            NIF_MESSAGE | NIF_ICON | NIF_TIP | NIF_STATE | NIF_GUID,
        );
        let parsed = parse_shell_tray_data(&buf).expect("valid packet");
        assert_eq!(parsed.dw_message, NIM_ADD);
        assert_eq!(parsed.hwnd_raw, 0x0012_3456);
        assert_eq!(parsed.uid, 7);
        assert_eq!(parsed.callback_message, 0x8001);
        assert_eq!(parsed.hicon_raw, 0x0001_0005);
        assert_eq!(parsed.tip.as_deref(), Some("微信"));
        assert_eq!(parsed.state, Some((NIS_HIDDEN, NIS_HIDDEN)));
        assert_eq!(parsed.inferred_version(), 4);
        assert_eq!(
            parsed.guid.unwrap().to_braced_upper(),
            "{1DBDCF9B-3DE2-6248-57A3-4EDFC7FDE29D}"
        );

        let mut bad = buf.clone();
        bad[0] ^= 0xFF;
        assert!(parse_shell_tray_data(&bad).is_none());
        assert!(parse_shell_tray_data(&buf[..12]).is_none());
    }

    #[test]
    fn parses_set_version_and_infers_v4_on_modify_without_setversion() {
        let set_ver = make_v4_packet(NIM_SETVERSION, 0);
        let parsed = parse_shell_tray_data(&set_ver).expect("set version packet");
        assert_eq!(parsed.explicit_version(), Some(4));

        // Simulate `tern.exe`: `NIM_MODIFY` with `NIF_SHOWTIP` and `uVersion = 4`
        let tern_pkt = make_v4_packet(NIM_MODIFY, NIF_MESSAGE | NIF_ICON | NIF_TIP | NIF_SHOWTIP);
        let parsed_tern = parse_shell_tray_data(&tern_pkt).expect("tern modify packet");
        assert_eq!(parsed_tern.explicit_version(), None);
        assert_eq!(parsed_tern.inferred_version(), 4);

        // When `NIF_INFO` is set, offset 800 is `uTimeout` (not `uVersion`), so only `NIF_SHOWTIP` implies v4.
        let balloon_pkt = make_v4_packet(NIM_MODIFY, NIF_INFO);
        let parsed_balloon = parse_shell_tray_data(&balloon_pkt).expect("balloon packet");
        assert_eq!(parsed_balloon.inferred_version(), 0);
    }

    #[test]
    fn parses_icon_rect_request_with_padding() {
        let mut buf = [0u8; ICON_RECT_WIRE_LEN];
        buf[0..4].copy_from_slice(&SHELLTRAYDATA_SIGNATURE.to_le_bytes());
        buf[4..8].copy_from_slice(&2u32.to_le_bytes()); // dwMessage = 2 (width, height)
        buf[8..12].copy_from_slice(&32u32.to_le_bytes()); // cbSize
        buf[12..16].copy_from_slice(&0u32.to_le_bytes()); // dwPadding
        buf[16..20].copy_from_slice(&0x0005_0D8Cu32.to_le_bytes()); // hWnd
        buf[20..24].copy_from_slice(&1u32.to_le_bytes()); // uID
        let req = parse_icon_rect_request(&buf).expect("valid GetRect");
        assert_eq!(req.dw_message, 2);
        assert_eq!(req.hwnd_raw, 0x0005_0D8C);
        assert_eq!(req.uid, 1);
        assert_eq!(req.guid, None);
    }

    #[test]
    fn builds_classic_v3_and_v4_click_messages_with_signed_coords() {
        let classic_left = build_click_messages(0, 42, TrayClickKind::Left, 100, 200);
        assert_eq!(
            classic_left.as_slice(),
            &[
                (WPARAM(42), LPARAM(WM_LBUTTONDOWN as isize)),
                (WPARAM(42), LPARAM(WM_LBUTTONUP as isize)),
            ]
        );

        let v3_left = build_click_messages(3, 5, TrayClickKind::Left, 100, 200);
        assert_eq!(v3_left.len(), 3);
        assert_eq!(v3_left[2], (WPARAM(5), LPARAM(NIN_SELECT as isize)));

        let v4_right = build_click_messages(4, 9, TrayClickKind::Right, -120, 980);
        assert_eq!(v4_right.len(), 3);
        let expected_wp = ((-120i16 as u16) as usize) | (((980i16 as u16) as usize) << 16);
        assert_eq!(v4_right[0].0, WPARAM(expected_wp));
        assert_eq!(
            v4_right[2].1,
            LPARAM(((WM_CONTEXTMENU as u16 as usize) | ((9u16 as usize) << 16)) as isize)
        );
    }
}
