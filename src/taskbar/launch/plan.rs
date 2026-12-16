//! Pure launch routing, PE subsystem inspection, and Windows command-line quoting/parsing.

use std::ffi::OsString;
use std::path::Path;

use crate::config::PinnedAppConfig;

pub(super) const FLAG_LAUNCH_AUMID: &str = "--launch-aumid";
pub(super) const FLAG_LAUNCH_SHELL: &str = "--launch-shell";
pub(super) const FLAG_LAUNCH_EXE: &str = "--launch-exe";
pub(super) const FLAG_CWD: &str = "--cwd";
pub(super) const FLAG_ARGS: &str = "--args";

#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) enum LaunchPlan {
    DirectExe {
        exe: String,
        args: Option<String>,
        cwd: Option<String>,
    },
    HelperAumid {
        aumid: String,
        args: Option<String>,
    },
    HelperShell {
        target: String,
        args: Option<String>,
        cwd: Option<String>,
    },
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) enum HelperCommand {
    Aumid {
        aumid: String,
        args: Option<String>,
    },
    Shell {
        target: String,
        args: Option<String>,
        cwd: Option<String>,
    },
    Exe {
        exe: String,
        args: Option<String>,
        cwd: Option<String>,
    },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum PeSubsystem {
    WindowsGui,
    WindowsCui,
    Other(u16),
}

pub(super) fn decide_launch_plan(
    app: &PinnedAppConfig,
    path_is_file: impl Fn(&Path) -> bool,
) -> Option<LaunchPlan> {
    let aumid = nonempty(app.aumid.as_deref()).map(str::to_string);
    let exe = nonempty(app.exe_path.as_deref()).map(str::to_string);
    let args = nonempty(app.args.as_deref()).map(str::to_string);

    // Direct fast path first: existing absolute Win32/Electron `.exe` targets outside
    // `\WindowsApps\` (including apps whose runtime AUMID is not registered in
    // `shell:AppsFolder`, e.g. `com.anysphere.sand`) launch directly via isolated CreateProcessW.
    // Exception: Chromium/Edge PWAs (`._crx_` AUMID without explicit CLI `--app-id` args) must
    // stay on AUMID activation so they open the PWA instead of a plain browser window.
    let is_pwa_aumid = aumid
        .as_deref()
        .is_some_and(|id| id.contains("._crx_"))
        && args.is_none();
    if !is_pwa_aumid
        && let Some(exe_val) = exe.as_ref()
    {
        let path = Path::new(exe_val);
        if is_direct_win32_exe(path, &path_is_file) {
            let cwd = path
                .parent()
                .filter(|p| !p.as_os_str().is_empty())
                .and_then(|p| p.to_str())
                .map(str::to_string);
            return Some(LaunchPlan::DirectExe {
                exe: exe_val.clone(),
                args,
                cwd,
            });
        }
    }

    // Packaged UWP/MSIX apps (`\WindowsApps\`), virtual shell targets (`Microsoft.Windows.Explorer`),
    // or pins whose cached `exe_path` moved/upgraded fall back cleanly to AUMID activation.
    if let Some(aumid_val) = aumid {
        return Some(LaunchPlan::HelperAumid {
            aumid: aumid_val,
            args,
        });
    }

    exe.map(|exe_val| {
        let path = Path::new(&exe_val);
        let cwd = path
            .parent()
            .filter(|p| !p.as_os_str().is_empty())
            .and_then(|p| p.to_str())
            .map(str::to_string);
        LaunchPlan::HelperShell {
            target: exe_val,
            args,
            cwd,
        }
    })
}

fn is_direct_win32_exe(path: &Path, path_is_file: impl Fn(&Path) -> bool) -> bool {
    if !path.is_absolute() {
        return false;
    }
    let is_exe = path
        .extension()
        .and_then(|e| e.to_str())
        .is_some_and(|e| e.eq_ignore_ascii_case("exe"));
    if !is_exe {
        return false;
    }
    // MSIX / Store executables under `\WindowsApps\` lose package identity under raw CreateProcess.
    if contains_windows_apps_segment(path) {
        return false;
    }
    path_is_file(path)
}

fn contains_windows_apps_segment(path: &Path) -> bool {
    path.components().any(|c| {
        c.as_os_str()
            .to_str()
            .is_some_and(|seg| seg.eq_ignore_ascii_case("WindowsApps"))
    })
}

fn nonempty(value: Option<&str>) -> Option<&str> {
    value.map(str::trim).filter(|text| !text.is_empty())
}

pub(super) fn build_helper_cmdline(self_exe: &str, cmd: &HelperCommand) -> String {
    let mut parts = vec![quote_win32_arg(self_exe)];
    match cmd {
        HelperCommand::Aumid { aumid, args } => {
            parts.push(FLAG_LAUNCH_AUMID.to_string());
            parts.push(quote_win32_arg(aumid));
            if let Some(a) = args {
                parts.push(FLAG_ARGS.to_string());
                parts.push(quote_win32_arg(a));
            }
        }
        HelperCommand::Shell { target, args, cwd } => {
            parts.push(FLAG_LAUNCH_SHELL.to_string());
            parts.push(quote_win32_arg(target));
            if let Some(d) = cwd {
                parts.push(FLAG_CWD.to_string());
                parts.push(quote_win32_arg(d));
            }
            if let Some(a) = args {
                parts.push(FLAG_ARGS.to_string());
                parts.push(quote_win32_arg(a));
            }
        }
        HelperCommand::Exe { exe, args, cwd } => {
            parts.push(FLAG_LAUNCH_EXE.to_string());
            parts.push(quote_win32_arg(exe));
            if let Some(d) = cwd {
                parts.push(FLAG_CWD.to_string());
                parts.push(quote_win32_arg(d));
            }
            if let Some(a) = args {
                parts.push(FLAG_ARGS.to_string());
                parts.push(quote_win32_arg(a));
            }
        }
    }
    parts.join(" ")
}

pub(super) fn parse_helper_args(args: &[OsString]) -> Option<HelperCommand> {
    let mut i = 1usize;
    let mut mode: Option<&str> = None;
    let mut primary: Option<String> = None;
    let mut cwd: Option<String> = None;
    let mut extra_args: Option<String> = None;

    while i < args.len() {
        let token = args[i].to_str();
        match token {
            Some(FLAG_LAUNCH_AUMID) if i + 1 < args.len() => {
                mode = Some(FLAG_LAUNCH_AUMID);
                primary = Some(args[i + 1].to_string_lossy().into_owned());
                i += 2;
            }
            Some(FLAG_LAUNCH_SHELL) if i + 1 < args.len() => {
                mode = Some(FLAG_LAUNCH_SHELL);
                primary = Some(args[i + 1].to_string_lossy().into_owned());
                i += 2;
            }
            Some(FLAG_LAUNCH_EXE) if i + 1 < args.len() => {
                mode = Some(FLAG_LAUNCH_EXE);
                primary = Some(args[i + 1].to_string_lossy().into_owned());
                i += 2;
            }
            Some(FLAG_CWD) if i + 1 < args.len() => {
                cwd = Some(args[i + 1].to_string_lossy().into_owned());
                i += 2;
            }
            Some(FLAG_ARGS) if i + 1 < args.len() => {
                extra_args = Some(args[i + 1].to_string_lossy().into_owned());
                i += 2;
            }
            _ => {
                i += 1;
            }
        }
    }

    match (mode, primary) {
        (Some(FLAG_LAUNCH_AUMID), Some(aumid)) => Some(HelperCommand::Aumid {
            aumid,
            args: extra_args,
        }),
        (Some(FLAG_LAUNCH_SHELL), Some(target)) => Some(HelperCommand::Shell {
            target,
            args: extra_args,
            cwd,
        }),
        (Some(FLAG_LAUNCH_EXE), Some(exe)) => Some(HelperCommand::Exe {
            exe,
            args: extra_args,
            cwd,
        }),
        _ => None,
    }
}

/// Quote a single Windows command-line argument according to `CommandLineToArgvW` rules.
pub(super) fn quote_win32_arg(arg: &str) -> String {
    let mut out = String::with_capacity(arg.len() + 2);
    out.push('"');
    let mut backslashes = 0usize;
    for ch in arg.chars() {
        if ch == '\\' {
            backslashes += 1;
        } else if ch == '"' {
            for _ in 0..(backslashes * 2 + 1) {
                out.push('\\');
            }
            out.push('"');
            backslashes = 0;
        } else {
            for _ in 0..backslashes {
                out.push('\\');
            }
            backslashes = 0;
            out.push(ch);
        }
    }
    for _ in 0..(backslashes * 2) {
        out.push('\\');
    }
    out.push('"');
    out
}

/// Reads the PE optional-header `Subsystem` field of a Windows executable without loading it.
/// Returns `None` if the file cannot be opened or is not a valid PE32/PE32+ image.
pub(super) fn read_pe_subsystem(path: &Path) -> Option<PeSubsystem> {
    let mut file = std::fs::File::open(path).ok()?;
    parse_pe_subsystem(&mut file)
}

fn parse_pe_subsystem<R: std::io::Read + std::io::Seek>(reader: &mut R) -> Option<PeSubsystem> {
    use std::io::SeekFrom;

    let mut dos = [0u8; 64];
    reader.read_exact(&mut dos).ok()?;
    if &dos[0..2] != b"MZ" {
        return None;
    }
    let pe_offset = u32::from_le_bytes([dos[60], dos[61], dos[62], dos[63]]) as u64;
    if pe_offset < 64 {
        return None;
    }

    // 4-byte "PE\0\0" + 20-byte COFF header + first 70 bytes of Optional Header
    // (`Subsystem` sits at offset 68 in both PE32 and PE32+ optional headers -> 24 + 68 = 92).
    reader.seek(SeekFrom::Start(pe_offset)).ok()?;
    let mut pe = [0u8; 94];
    reader.read_exact(&mut pe).ok()?;
    if &pe[0..4] != b"PE\0\0" {
        return None;
    }
    let magic = u16::from_le_bytes([pe[24], pe[25]]);
    if magic != 0x010b && magic != 0x020b {
        return None;
    }
    let subsystem = u16::from_le_bytes([pe[92], pe[93]]);
    Some(match subsystem {
        2 => PeSubsystem::WindowsGui,
        3 => PeSubsystem::WindowsCui,
        other => PeSubsystem::Other(other),
    })
}

#[cfg(test)]
mod tests {
    use std::io::Cursor;

    use super::*;

    fn synthetic_pe(magic: u16, subsystem: u16) -> Vec<u8> {
        let pe_off = 0x80usize;
        let mut buf = vec![0u8; pe_off + 96];
        buf[0..2].copy_from_slice(b"MZ");
        buf[60..64].copy_from_slice(&(pe_off as u32).to_le_bytes());
        buf[pe_off..pe_off + 4].copy_from_slice(b"PE\0\0");
        buf[pe_off + 24..pe_off + 26].copy_from_slice(&magic.to_le_bytes());
        buf[pe_off + 92..pe_off + 94].copy_from_slice(&subsystem.to_le_bytes());
        buf
    }

    #[test]
    fn parses_pe32_and_pe32_plus_subsystems() {
        assert_eq!(
            parse_pe_subsystem(&mut Cursor::new(synthetic_pe(0x020b, 2))),
            Some(PeSubsystem::WindowsGui)
        );
        assert_eq!(
            parse_pe_subsystem(&mut Cursor::new(synthetic_pe(0x010b, 3))),
            Some(PeSubsystem::WindowsCui)
        );
        assert_eq!(
            parse_pe_subsystem(&mut Cursor::new(b"not a pe file".as_slice())),
            None
        );
    }

    fn pin(exe: Option<&str>, aumid: Option<&str>, args: Option<&str>) -> PinnedAppConfig {
        PinnedAppConfig {
            id: "test".into(),
            name: "Test".into(),
            exe_path: exe.map(str::to_string),
            aumid: aumid.map(str::to_string),
            args: args.map(str::to_string),
        }
    }

    #[test]
    fn prefers_direct_exe_for_existing_win32_or_electron_app_even_with_runtime_aumid() {
        let grok = pin(
            Some(r"E:\Grok Bot\Grok Bot.exe"),
            Some("com.anysphere.sand"),
            None,
        );
        assert_eq!(
            decide_launch_plan(&grok, |_| true),
            Some(LaunchPlan::DirectExe {
                exe: r"E:\Grok Bot\Grok Bot.exe".into(),
                args: None,
                cwd: Some(r"E:\Grok Bot".into()),
            })
        );

        // If the cached exe moved/no longer exists on disk, fall back to AUMID activation.
        let moved = pin(
            Some(r"C:\Users\admin\AppData\Local\Programs\Antigravity\Antigravity.exe"),
            Some("electron.app.Antigravity"),
            None,
        );
        // Chromium/Edge PWAs (`._crx_` AUMID without custom args) stay on AUMID activation
        // so clicking launches the PWA instead of a plain browser window.
        let pwa = pin(
            Some(r"C:\Program Files\Google\Chrome\Application\chrome.exe"),
            Some("Chrome._crx_abcdefghijklmnop"),
            None,
        );
        assert_eq!(
            decide_launch_plan(&pwa, |_| true),
            Some(LaunchPlan::HelperAumid {
                aumid: "Chrome._crx_abcdefghijklmnop".into(),
                args: None,
            })
        );
    }

    #[test]
    fn routes_plain_win32_exe_to_direct_create_process_with_cwd() {
        let app = pin(
            Some(r"C:\Program Files\Grok Bot\GrokBot.exe"),
            None,
            Some("--minimized"),
        );
        assert_eq!(
            decide_launch_plan(&app, |_| true),
            Some(LaunchPlan::DirectExe {
                exe: r"C:\Program Files\Grok Bot\GrokBot.exe".into(),
                args: Some("--minimized".into()),
                cwd: Some(r"C:\Program Files\Grok Bot".into()),
            })
        );
    }

    #[test]
    fn keeps_windows_apps_exe_on_aumid_helper_even_with_args() {
        let app = pin(
            Some(r"C:\Program Files\WindowsApps\Microsoft.WindowsTerminal_1.0\wt.exe"),
            Some("Microsoft.WindowsTerminal_8wekyb3d8bbwe!App"),
            Some("-p PowerShell"),
        );
        assert_eq!(
            decide_launch_plan(&app, |_| true),
            Some(LaunchPlan::HelperAumid {
                aumid: "Microsoft.WindowsTerminal_8wekyb3d8bbwe!App".into(),
                args: Some("-p PowerShell".into()),
            })
        );
    }

    #[test]
    fn routes_bare_app_paths_and_lnk_shortcuts_to_shell_helper() {
        let bare = pin(Some("chrome.exe"), None, None);
        assert_eq!(
            decide_launch_plan(&bare, |_| false),
            Some(LaunchPlan::HelperShell {
                target: "chrome.exe".into(),
                args: None,
                cwd: None,
            })
        );

        let shortcut = pin(Some(r"C:\Users\admin\Desktop\MyApp.lnk"), None, None);
        assert_eq!(
            decide_launch_plan(&shortcut, |_| true),
            Some(LaunchPlan::HelperShell {
                target: r"C:\Users\admin\Desktop\MyApp.lnk".into(),
                args: None,
                cwd: Some(r"C:\Users\admin\Desktop".into()),
            })
        );
    }

    #[test]
    fn quote_win32_arg_escapes_quotes_and_trailing_backslashes() {
        assert_eq!(
            quote_win32_arg(r"C:\Program Files\App\"),
            r#""C:\Program Files\App\\""#
        );
        assert_eq!(
            quote_win32_arg(r#"foo "bar" baz"#),
            r#""foo \"bar\" baz""#
        );
    }

    #[test]
    fn parse_helper_args_round_trips_aumid_and_shell_commands() {
        let aumid_args: Vec<OsString> = vec![
            "ShanGui.exe".into(),
            FLAG_LAUNCH_AUMID.into(),
            "Microsoft.WindowsTerminal_8wekyb3d8bbwe!App".into(),
        ];
        assert_eq!(
            parse_helper_args(&aumid_args),
            Some(HelperCommand::Aumid {
                aumid: "Microsoft.WindowsTerminal_8wekyb3d8bbwe!App".into(),
                args: None,
            })
        );

        let shell_args: Vec<OsString> = vec![
            "ShanGui.exe".into(),
            FLAG_LAUNCH_SHELL.into(),
            r"C:\Tools\regedit.exe".into(),
            FLAG_CWD.into(),
            r"C:\Tools".into(),
            FLAG_ARGS.into(),
            "/m".into(),
        ];
        assert_eq!(
            parse_helper_args(&shell_args),
            Some(HelperCommand::Shell {
                target: r"C:\Tools\regedit.exe".into(),
                cwd: Some(r"C:\Tools".into()),
                args: Some("/m".into()),
            })
        );
    }
}
