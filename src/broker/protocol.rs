//! Text line protocol shared by the broker pipe.
//!
//! One connection carries one request and one response:
//! ```text
//! TBB1 <ACTION> <HWND>\n
//! OK\n
//! ERR <CODE>\n
//! ```
//! The whole line, including the trailing newline, is at most [`MAX_LINE`] bytes.
//! Actions and error codes are case-sensitive and uppercase. `HWND` is an unsigned decimal
//! and must not be zero.

use crate::taskbar::tasks::WindowAction;

pub const MAX_LINE: usize = 64;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Request {
    pub action: WindowAction,
    pub hwnd_raw: isize,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ErrCode {
    BadRequest,
    Forbidden,
    InvalidTarget,
    Failed,
    Busy,
}

impl std::fmt::Display for ErrCode {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

impl ErrCode {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::BadRequest => "BAD_REQUEST",
            Self::Forbidden => "FORBIDDEN",
            Self::InvalidTarget => "INVALID_TARGET",
            Self::Failed => "FAILED",
            Self::Busy => "BUSY",
        }
    }

    fn parse(token: &str) -> Option<Self> {
        match token {
            "BAD_REQUEST" => Some(Self::BadRequest),
            "FORBIDDEN" => Some(Self::Forbidden),
            "INVALID_TARGET" => Some(Self::InvalidTarget),
            "FAILED" => Some(Self::Failed),
            "BUSY" => Some(Self::Busy),
            _ => None,
        }
    }
}

pub fn encode_request(request: &Request) -> String {
    format!(
        "TBB1 {} {}\n",
        action_token(request.action),
        request.hwnd_raw as u64
    )
}

/// `line` is the request text without its trailing `\n`. The newline still counts toward [`MAX_LINE`].
pub fn parse_request(line: &str) -> Result<Request, ErrCode> {
    if line.len() + 1 > MAX_LINE
        || line.is_empty()
        || line.bytes().any(|byte| byte == b'\n' || byte == b'\r')
    {
        return Err(ErrCode::BadRequest);
    }
    let mut parts = line.split(' ');
    let Some(magic) = parts.next() else {
        return Err(ErrCode::BadRequest);
    };
    let Some(action) = parts.next() else {
        return Err(ErrCode::BadRequest);
    };
    let Some(hwnd) = parts.next() else {
        return Err(ErrCode::BadRequest);
    };
    if parts.next().is_some() || magic != "TBB1" {
        return Err(ErrCode::BadRequest);
    }
    let Some(action) = parse_action(action) else {
        return Err(ErrCode::BadRequest);
    };
    Ok(Request {
        action,
        hwnd_raw: parse_hwnd(hwnd)?,
    })
}

pub fn encode_response(result: &Result<(), ErrCode>) -> String {
    match result {
        Ok(()) => "OK\n".to_string(),
        Err(code) => format!("ERR {}\n", code.as_str()),
    }
}

/// `line` is the response text without its trailing `\n`.
pub fn parse_response(line: &str) -> Result<(), ErrCode> {
    if line.len() + 1 > MAX_LINE || line.bytes().any(|byte| byte == b'\n' || byte == b'\r') {
        return Err(ErrCode::BadRequest);
    }
    if line == "OK" {
        return Ok(());
    }
    let mut parts = line.split(' ');
    let Some(tag) = parts.next() else {
        return Err(ErrCode::BadRequest);
    };
    let Some(code) = parts.next() else {
        return Err(ErrCode::BadRequest);
    };
    if parts.next().is_some() || tag != "ERR" {
        return Err(ErrCode::BadRequest);
    }
    ErrCode::parse(code)
        .map(Err)
        .unwrap_or(Err(ErrCode::BadRequest))
}

fn action_token(action: WindowAction) -> &'static str {
    match action {
        WindowAction::Activate => "ACTIVATE",
        WindowAction::Restore => "RESTORE",
        WindowAction::Minimize => "MINIMIZE",
        WindowAction::Maximize => "MAXIMIZE",
        WindowAction::Close => "CLOSE",
    }
}

fn parse_action(token: &str) -> Option<WindowAction> {
    match token {
        "ACTIVATE" => Some(WindowAction::Activate),
        "RESTORE" => Some(WindowAction::Restore),
        "MINIMIZE" => Some(WindowAction::Minimize),
        "MAXIMIZE" => Some(WindowAction::Maximize),
        "CLOSE" => Some(WindowAction::Close),
        _ => None,
    }
}

fn parse_hwnd(token: &str) -> Result<isize, ErrCode> {
    if token.is_empty() || !token.bytes().all(|byte| byte.is_ascii_digit()) {
        return Err(ErrCode::BadRequest);
    }
    let value: u64 = token.parse().map_err(|_| ErrCode::BadRequest)?;
    if value == 0 {
        return Err(ErrCode::BadRequest);
    }
    Ok(value as isize)
}

pub enum ReadLineError {
    BadRequest,
    Io(std::io::Error),
}

/// Reads a single newline-delimited UTF-8 frame up to [`MAX_LINE`] bytes.
pub fn read_line<R: std::io::Read>(reader: &mut R, strip_cr: bool) -> Result<String, ReadLineError> {
    let mut buf = Vec::new();
    let mut byte = [0u8; 1];
    loop {
        if buf.len() >= MAX_LINE {
            return Err(ReadLineError::BadRequest);
        }
        match reader.read(&mut byte) {
            Ok(0) => return Err(ReadLineError::BadRequest),
            Ok(_) => {
                buf.push(byte[0]);
                if byte[0] == b'\n' {
                    break;
                }
            }
            Err(err) => return Err(ReadLineError::Io(err)),
        }
    }
    if buf.last() == Some(&b'\n') {
        buf.pop();
    }
    if strip_cr && buf.last() == Some(&b'\r') {
        buf.pop();
    }
    String::from_utf8(buf).map_err(|_| ReadLineError::BadRequest)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn strip(encoded: &str) -> &str {
        encoded
            .strip_suffix('\n')
            .expect("encoded line ends with newline")
    }

    #[test]
    fn requests_and_responses_round_trip() {
        for action in [
            WindowAction::Activate,
            WindowAction::Restore,
            WindowAction::Minimize,
            WindowAction::Maximize,
            WindowAction::Close,
        ] {
            for hwnd in [1isize, 0x1_FFFF, isize::MAX, isize::MIN] {
                let request = Request {
                    action,
                    hwnd_raw: hwnd,
                };
                let encoded = encode_request(&request);
                assert!(encoded.ends_with('\n'));
                assert!(encoded.len() <= MAX_LINE, "{encoded:?}");
                assert_eq!(parse_request(strip(&encoded)).unwrap(), request);
            }
        }

        assert_eq!(parse_response(strip(&encode_response(&Ok(())))), Ok(()));
        for code in [
            ErrCode::BadRequest,
            ErrCode::Forbidden,
            ErrCode::InvalidTarget,
            ErrCode::Failed,
            ErrCode::Busy,
        ] {
            let encoded = encode_response(&Err(code));
            assert!(encoded.len() <= MAX_LINE);
            assert_eq!(parse_response(strip(&encoded)), Err(code));
        }
    }

    #[test]
    fn malformed_requests_are_rejected() {
        let bad = [
            "",
            " ",
            "TBB1",
            "TBB1 ACTIVATE",
            "TBB1 ACTIVATE 0",
            "TBB1 ACTIVATE 00",
            "TBB1 ACTIVATE -1",
            "TBB1 ACTIVATE +12",
            "TBB1 ACTIVATE 12 extra",
            "TBB1 activate 12",
            "TBB1 Activate 12",
            "tbb1 ACTIVATE 12",
            "TBB1 NOPE 12",
            "TBB1 ACTIVATE abc",
            "TBB1  ACTIVATE 12",
            "TBB1\tACTIVATE 12",
            "OK",
            "ERR BAD_REQUEST",
        ];
        for line in bad {
            assert_eq!(
                parse_request(line),
                Err(ErrCode::BadRequest),
                "line={line:?}"
            );
        }
    }

    #[test]
    fn line_length_boundary() {
        assert!(parse_request("TBB1 CLOSE 1").is_ok());

        let at_limit = "X".repeat(MAX_LINE - 1);
        assert_eq!(at_limit.len() + 1, MAX_LINE);
        assert_eq!(parse_request(&at_limit), Err(ErrCode::BadRequest));

        let over = "X".repeat(MAX_LINE);
        assert_eq!(parse_request(&over), Err(ErrCode::BadRequest));
    }

    #[test]
    fn actions_are_case_sensitive() {
        assert_eq!(parse_request("TBB1 minimize 42"), Err(ErrCode::BadRequest));
        assert_eq!(
            parse_request("TBB1 MINIMIZE 42").unwrap().action,
            WindowAction::Minimize
        );
    }

    #[test]
    fn malformed_responses_are_bad_request() {
        for line in ["", "ok", "ERR", "ERR NOPE", "ERR FAILED extra", "OK NOW"] {
            assert_eq!(parse_response(line), Err(ErrCode::BadRequest), "{line:?}");
        }
    }
}
