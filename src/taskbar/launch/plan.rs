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

    // Packaged AppX/MSIX/SystemApps (e.g. Windows Settings, Calculator, Terminal, Security),
    // virtual shell apps (`Microsoft.Windows.Explorer`), and Chromium/Edge PWAs without explicit
    // CLI args must activate via AUMID (`IApplicationActivationManager` / `shell:AppsFolder`),
    // never via raw `CreateProcessW` on their host `.exe`.
    let force_aumid = aumid.as_deref().is_some_and(|id| {
        is_packaged_aumid(id)
            || (args.is_none() && (id.contains("._crx_") || is_virtual_shell_aumid(id)))
    });
    if !force_aumid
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
    // Packaged AppX / MSIX / Windows SystemApp binaries lose package identity under raw
    // CreateProcessW and exit silently without rendering a window.
    if is_packaged_or_host_exe(path) {
        return false;
    }
    path_is_file(path)
}

fn is_packaged_or_host_exe(path: &Path) -> bool {
    let is_host_file = path
        .file_name()
        .and_then(|n| n.to_str())
        .is_some_and(|name| name.eq_ignore_ascii_case("ApplicationFrameHost.exe"));
    if is_host_file {
        return true;
    }
    path.components().any(|c| {
        c.as_os_str().to_str().is_some_and(|seg| {
            seg.eq_ignore_ascii_case("WindowsApps")
                || seg.eq_ignore_ascii_case("SystemApps")
                || seg.eq_ignore_ascii_case("ImmersiveControlPanel")
        })
    })
}

/// Returns true when `aumid` matches Windows's canonical AppX/MSIX packaged format
/// `<PackageName>_<13-char-publisher-id>!<AppId>` (using the 32-char AppX publisher ID
/// alphabet `0-9`, `a-h`, `j`, `k`, `m`, `n`, `p-t`, `v-z`).
pub(crate) fn is_packaged_aumid(aumid: &str) -> bool {
    let Some((pfn, app_id)) = aumid.trim().split_once('!') else {
        return false;
    };
    if app_id.is_empty() || app_id.contains('!') || app_id.chars().any(char::is_whitespace) {
        return false;
    }
    let Some((pkg_name, pub_id)) = pfn.rsplit_once('_') else {
        return false;
    };
    if pkg_name.len() < 3 || pkg_name.chars().any(char::is_whitespace) {
        return false;
    }
    pub_id.len() == 13 && pub_id.bytes().all(is_appx_publisher_id_byte)
}

fn is_appx_publisher_id_byte(b: u8) -> bool {
    matches!(
        b.to_ascii_lowercase(),
        b'0'..=b'9' | b'a'..=b'h' | b'j' | b'k' | b'm' | b'n' | b'p'..=b't' | b'v'..=b'z'
    )
}

/// Built-in virtual Shell AUMIDs that should always activate via `shell:AppsFolder` when
/// no explicit CLI arguments are attached.
pub(crate) fn is_virtual_shell_aumid(aumid: &str) -> bool {
    aumid.trim().eq_ignore_ascii_case("Microsoft.Windows.Explorer")
}

/// Splits a Win32 `PKEY_AppUserModel_RelaunchCommand` string into `(target, optional_args)`,
/// expanding `%ENVVAR%` references in the executable target when present.
pub(crate) fn split_relaunch_command(raw: &str) -> Option<(String, Option<String>)> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }

    let (target, rest) = if let Some(after_quote) = trimmed.strip_prefix('"') {
        let close = after_quote.find('"')?;
        (&after_quote[..close], &after_quote[close + 1..])
    } else if let Some(split_at) = find_unquoted_exe_split(trimmed) {
        (&trimmed[..split_at], &trimmed[split_at..])
    } else if let Some(ws) = trimmed.find(char::is_whitespace) {
        (&trimmed[..ws], &trimmed[ws..])
    } else {
        (trimmed, "")
    };

    let target = expand_env_vars(target.trim());
    if target.is_empty() {
        return None;
    }
    let args = nonempty(Some(rest)).map(str::to_string);
    Some((target, args))
}

fn find_unquoted_exe_split(cmd: &str) -> Option<usize> {
    let lower = cmd.to_ascii_lowercase();
    for ext in [".exe", ".lnk", ".bat", ".cmd", ".com", ".msc"] {
        let mut search_from = 0;
        while let Some(rel) = lower[search_from..].find(ext) {
            let end = search_from + rel + ext.len();
            let boundary = match cmd.as_bytes().get(end) {
                None => true,
                Some(&b) => b.is_ascii_whitespace(),
            };
            if boundary {
                return Some(end);
            }
            search_from = end;
        }
    }
    None
}

fn expand_env_vars(input: &str) -> String {
    if !input.contains('%') {
        return input.to_string();
    }
    let mut out = String::with_capacity(input.len());
    let mut rest = input;
    while let Some(start) = rest.find('%') {
        out.push_str(&rest[..start]);
        let after_start = &rest[start + 1..];
        let Some(end) = after_start.find('%') else {
            out.push_str(&rest[start..]);
            return out;
        };
        let var_name = &after_start[..end];
        if !var_name.is_empty()
            && let Ok(val) = std::env::var(var_name)
        {
            out.push_str(&val);
        } else {
            out.push('%');
            out.push_str(var_name);
            out.push('%');
        }
        rest = &after_start[end + 1..];
    }
    out.push_str(rest);
    out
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
        assert_eq!(
            decide_launch_plan(&moved, |_| false),
            Some(LaunchPlan::HelperAumid {
                aumid: "electron.app.Antigravity".into(),
                args: None,
            })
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
        // Chromium PWA with explicit relaunch args (from `PKEY_AppUserModel_RelaunchCommand`)
        // runs `chrome_proxy.exe` directly with those args.
        let pwa_with_args = pin(
            Some(r"C:\Program Files\Google\Chrome\Application\chrome_proxy.exe"),
            Some("Chrome._crx_abcdefghijklmnop"),
            Some("--profile-directory=Default --app-id=abcdefghijklmnop"),
        );
        assert_eq!(
            decide_launch_plan(&pwa_with_args, |_| true),
            Some(LaunchPlan::DirectExe {
                exe: r"C:\Program Files\Google\Chrome\Application\chrome_proxy.exe".into(),
                args: Some("--profile-directory=Default --app-id=abcdefghijklmnop".into()),
                cwd: Some(r"C:\Program Files\Google\Chrome\Application".into()),
            })
        );
    }

    #[test]
    fn routes_packaged_system_apps_and_explorer_to_aumid_even_with_cached_exe_path() {
        // Windows Settings legacy config entry containing SystemSettings.exe under
        // C:\Windows\ImmersiveControlPanel\ must activate via AUMID, never raw CreateProcessW.
        let settings = pin(
            Some(r"C:\Windows\ImmersiveControlPanel\SystemSettings.exe"),
            Some("windows.immersivecontrolpanel_cw5n1h2txyewy!microsoft.windows.immersivecontrolpanel"),
            None,
        );
        assert_eq!(
            decide_launch_plan(&settings, |_| true),
            Some(LaunchPlan::HelperAumid {
                aumid: "windows.immersivecontrolpanel_cw5n1h2txyewy!microsoft.windows.immersivecontrolpanel".into(),
                args: None,
            })
        );

        // Built-in Windows SystemApps (e.g. Windows Security) also activate via AUMID.
        let security = pin(
            Some(r"C:\Windows\SystemApps\Microsoft.Windows.SecHealthUI_cw5n1h2txyewy\SecHealthUI.exe"),
            Some("Microsoft.SecHealthUI_8wekyb3d8bbwe!SecHealthUI"),
            None,
        );
        assert_eq!(
            decide_launch_plan(&security, |_| true),
            Some(LaunchPlan::HelperAumid {
                aumid: "Microsoft.SecHealthUI_8wekyb3d8bbwe!SecHealthUI".into(),
                args: None,
            })
        );

        // Sideloaded MSIX outside WindowsApps still has a packaged AUMID format.
        let sideloaded = pin(
            Some(r"C:\Program Files\Contoso\ContosoApp.exe"),
            Some("Contoso.MyApp_8wekyb3d8bbwe!App"),
            None,
        );
        assert_eq!(
            decide_launch_plan(&sideloaded, |_| true),
            Some(LaunchPlan::HelperAumid {
                aumid: "Contoso.MyApp_8wekyb3d8bbwe!App".into(),
                args: None,
            })
        );

        // File Explorer virtual Shell AUMID activates via AppsFolder when args are absent.
        let explorer = pin(
            Some(r"C:\Windows\explorer.exe"),
            Some("Microsoft.Windows.Explorer"),
            None,
        );
        assert_eq!(
            decide_launch_plan(&explorer, |_| true),
            Some(LaunchPlan::HelperAumid {
                aumid: "Microsoft.Windows.Explorer".into(),
                args: None,
            })
        );
    }

    #[test]
    fn packaged_aumid_and_relaunch_command_parsers_handle_real_world_inputs() {
        assert!(is_packaged_aumid(
            "windows.immersivecontrolpanel_cw5n1h2txyewy!microsoft.windows.immersivecontrolpanel"
        ));
        assert!(is_packaged_aumid("Microsoft.WindowsTerminal_8wekyb3d8bbwe!App"));
        assert!(!is_packaged_aumid("com.anysphere.sand"));
        assert!(!is_packaged_aumid("308046B0AF4A39CB"));
        assert!(!is_packaged_aumid("Chrome._crx_abcdefghijklmnop"));
        assert!(!is_packaged_aumid("Microsoft.Windows.Explorer"));
        // Invalid publisher ID chars (i, l, o, u) or wrong length are rejected.
        assert!(!is_packaged_aumid("Fake.App_1234567890ilo!App"));
        assert!(!is_packaged_aumid("Fake.App_short!App"));

        assert_eq!(
            split_relaunch_command(
                r#""C:\Program Files\Google\Chrome\Application\chrome_proxy.exe" --profile-directory=Default --app-id=abc"#
            ),
            Some((
                r"C:\Program Files\Google\Chrome\Application\chrome_proxy.exe".into(),
                Some("--profile-directory=Default --app-id=abc".into()),
            ))
        );
        assert_eq!(
            split_relaunch_command(
                r"C:\Program Files\Discord\Update.exe --processStart Discord.exe"
            ),
            Some((
                r"C:\Program Files\Discord\Update.exe".into(),
                Some("--processStart Discord.exe".into()),
            ))
        );
        assert_eq!(
            split_relaunch_command("ms-settings:"),
            Some(("ms-settings:".into(), None))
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
