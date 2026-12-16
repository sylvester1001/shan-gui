//! Non-intrusive Windows 11 System Tray UI Automation probe & overflow trigger.
//!
//! Uses `Shell_TrayWnd` kept visible with `WS_EX_LAYERED` (alpha=0) + `WS_EX_TRANSPARENT`
//! so UI Automation keeps the Win11 XAML system tray tree alive without visual ghosting.

use std::time::Duration;

use windows::{
    Win32::{
        Foundation::{HWND, RECT},
        System::Com::{CLSCTX_INPROC_SERVER, CoCreateInstance},
        UI::{
            Accessibility::{
                CUIAutomation, IUIAutomation, IUIAutomationElement, IUIAutomationInvokePattern,
                IUIAutomationLegacyIAccessiblePattern, TreeScope_Descendants,
                UIA_ExpandCollapsePatternId, UIA_InvokePatternId, UIA_LegacyIAccessiblePatternId,
                UIA_SelectionItemPatternId, UIA_TogglePatternId,
            },
            WindowsAndMessaging::{FindWindowW, GetWindowRect, IsWindowVisible},
        },
    },
    core::w,
};

use super::flyout::{self, FLYOUT_NONE, current_foreground_flyout};
use crate::{
    taskbar::{
        pinned::dismiss_active_flyout,
        tasks::{NativeButtonTarget, native_button_exact, native_button_matches},
    },
    win32::dwm::is_cloaked,
};

pub fn spawn_tray_probe_once() {
    if std::env::var_os("SHAN_GUI_NO_SHELL_TAKEOVER").is_some() {
        return;
    }

    std::thread::Builder::new()
        .name("tray-uia-probe".into())
        .spawn(|| {
            std::thread::sleep(Duration::from_millis(1100));
            probe_native_tray_uia();
        })
        .ok();
}

fn find_ready_overflow_hwnd() -> Option<HWND> {
    let h = unsafe { FindWindowW(w!("TopLevelWindowForOverflowXamlIsland"), None) }.ok()?;
    if h.is_invalid() || !unsafe { IsWindowVisible(h).as_bool() } || is_cloaked(h) {
        return None;
    }
    let mut rc = RECT::default();
    if unsafe { GetWindowRect(h, &mut rc) }.is_err() {
        return None;
    }
    ((rc.right - rc.left) > 20 && (rc.bottom - rc.top) > 20).then_some(h)
}

/// Invokes the native "Show Hidden Icons" (`^`) button on `Shell_TrayWnd` via UIA, then
/// aligns `TopLevelWindowForOverflowXamlIsland` above `bar_top` and centered on
/// `anchor_center_x` (so in Dock mode it opens cleanly over the Dock's `^` chevron).
pub fn invoke_tray_overflow(bar_top: Option<i32>, anchor_center_x: Option<i32>) {
    std::thread::Builder::new()
        .name("tray-overflow-invoke".into())
        .spawn(move || {
            // If Quick Settings / Start / Search is currently open, close it first so the
            // tray overflow popup does not open underneath Quick Settings.
            if flyout::quick_settings_shown()
                || flyout::start_menu_shown()
                || current_foreground_flyout() != FLYOUT_NONE
            {
                dismiss_active_flyout();
                for _ in 0..15 {
                    std::thread::sleep(Duration::from_millis(12));
                    if !flyout::quick_settings_shown()
                        && !flyout::start_menu_shown()
                        && current_foreground_flyout() == FLYOUT_NONE
                    {
                        break;
                    }
                }
                std::thread::sleep(Duration::from_millis(25));
            }

            let _guard = crate::win32::com::ComGuard::mta();

            let Ok(uia) =
                (unsafe { CoCreateInstance::<_, IUIAutomation>(&CUIAutomation, None, CLSCTX_INPROC_SERVER) })
            else {
                return;
            };
            let Ok(tray_hwnd) = (unsafe { FindWindowW(w!("Shell_TrayWnd"), None) }) else {
                return;
            };
            if tray_hwnd.is_invalid() {
                return;
            }
            let Ok(root) = (unsafe { uia.ElementFromHandle(tray_hwnd) }) else {
                return;
            };
            let Ok(cond) = (unsafe { uia.CreateTrueCondition() }) else {
                return;
            };
            let Ok(arr) = (unsafe { root.FindAll(TreeScope_Descendants, &cond) }) else {
                return;
            };

            let was_visible = find_ready_overflow_hwnd().is_some();

            // Pre-align the cached overflow XAML island before invoking if it already exists,
            // minimizing any corner flash when opening in centered Dock mode.
            if let Ok(existing) =
                unsafe { FindWindowW(w!("TopLevelWindowForOverflowXamlIsland"), None) }
            {
                if !existing.is_invalid() {
                    flyout::cache_tray_overflow_hwnd(existing);
                    if !was_visible {
                        if let Some(max_bottom) = bar_top {
                            flyout::align_hwnd_above_anchor(
                                existing,
                                "TopLevelWindowForOverflowXamlIsland",
                                anchor_center_x,
                                max_bottom,
                                false,
                            );
                        }
                    }
                }
            }

            let count = unsafe { arr.Length().unwrap_or(0) };
            let mut invoked = false;
            for i in 0..count {
                let Ok(el) = (unsafe { arr.GetElement(i) }) else {
                    continue;
                };
                let auto_id = unsafe { el.CurrentAutomationId() }
                    .map(|b| b.to_string())
                    .unwrap_or_default();
                let class_name = unsafe { el.CurrentClassName() }
                    .map(|b| b.to_string())
                    .unwrap_or_default();
                let name = unsafe { el.CurrentName() }
                    .map(|b| b.to_string())
                    .unwrap_or_default();
                if auto_id == "SystemTrayIcon"
                    && class_name == "SystemTray.NormalButton"
                    && (name.contains("隐藏") || name.contains("Hidden") || count > 0)
                {
                    if let Ok(pat) = unsafe {
                        el.GetCurrentPatternAs::<IUIAutomationInvokePattern>(UIA_InvokePatternId)
                    } {
                        let res = unsafe { pat.Invoke() };
                        log::info!("[tray-overflow] Invoke(\"{name}\") -> {:?}", res);
                        invoked = true;
                        break;
                    }
                }
            }
            if !invoked {
                log::warn!("[tray-overflow] Could not find/invoke SystemTray.NormalButton chevron");
                return;
            }

            if was_visible {
                return;
            }

            // Wait up to ~1200ms for OverflowXamlIsland to become visible with real measured
            // dimensions (cold first-open creation + icon load can exceed 300ms). Poll at 2ms
            // for the first 160ms so we catch ShowWindow before the next DWM VBlank renders
            // Explorer's native position, then lock for ~500ms across any XAML layout pass.
            for step in 0..184 {
                let delay_ms = if step < 80 { 2 } else { 10 };
                std::thread::sleep(Duration::from_millis(delay_ms));
                let Some(overflow_hwnd) = find_ready_overflow_hwnd() else {
                    continue;
                };
                flyout::cache_tray_overflow_hwnd(overflow_hwnd);
                if let Some(max_bottom) = bar_top {
                    flyout::align_hwnd_above_anchor(
                        overflow_hwnd,
                        "TopLevelWindowForOverflowXamlIsland",
                        anchor_center_x,
                        max_bottom,
                        false,
                    );
                    for settle in 0..50 {
                        let settle_ms = if settle < 25 { 4 } else { 16 };
                        std::thread::sleep(Duration::from_millis(settle_ms));
                        if !unsafe { IsWindowVisible(overflow_hwnd).as_bool() } {
                            break;
                        }
                        flyout::align_hwnd_above_anchor(
                            overflow_hwnd,
                            "TopLevelWindowForOverflowXamlIsland",
                            anchor_center_x,
                            max_bottom,
                            false,
                        );
                    }
                }
                break;
            }
        })
        .ok();
}

/// Delegates a click to the matching native `Taskbar.TaskListButton` on `Shell_TrayWnd` via UIA
/// `InvokePattern`. Used when UIPI blocks direct activation of elevated / SYSTEM (UAC) windows:
/// Explorer then performs the activation itself, including raising the dimmed UAC prompt.
pub fn invoke_native_taskbar_window(target: NativeButtonTarget) {
    let _guard = crate::win32::com::ComGuard::mta();

    let Ok(uia) =
        (unsafe { CoCreateInstance::<_, IUIAutomation>(&CUIAutomation, None, CLSCTX_INPROC_SERVER) })
    else {
        return;
    };
    let Ok(tray_hwnd) = (unsafe { FindWindowW(w!("Shell_TrayWnd"), None) }) else {
        return;
    };
    if tray_hwnd.is_invalid() {
        return;
    }
    let Ok(root) = (unsafe { uia.ElementFromHandle(tray_hwnd) }) else {
        return;
    };
    let Ok(cond) = (unsafe { uia.CreateTrueCondition() }) else {
        return;
    };
    let Ok(arr) = (unsafe { root.FindAll(TreeScope_Descendants, &cond) }) else {
        return;
    };

    let count = unsafe { arr.Length().unwrap_or(0) };
    let mut dump: Vec<String> = Vec::new();
    let mut exact: Option<(IUIAutomationElement, String, String)> = None;
    let mut fuzzy: Option<(IUIAutomationElement, String, String)> = None;
    for i in 0..count {
        let Ok(el) = (unsafe { arr.GetElement(i) }) else {
            continue;
        };
        let class_name = unsafe { el.CurrentClassName() }
            .map(|b| b.to_string())
            .unwrap_or_default();
        let name = unsafe { el.CurrentName() }
            .map(|b| b.to_string())
            .unwrap_or_default();
        let auto_id = unsafe { el.CurrentAutomationId() }
            .map(|b| b.to_string())
            .unwrap_or_default();
        if !name.is_empty() || !auto_id.is_empty() {
            dump.push(format!("{class_name} | {auto_id} | {name}"));
        }
        if !class_name.contains("TaskListButton") {
            continue;
        }
        if native_button_exact(&auto_id, &target) {
            exact = Some((el, auto_id, name));
            break;
        }
        if fuzzy.is_none() && native_button_matches(&name, &auto_id, &target) {
            fuzzy = Some((el, auto_id, name));
        }
    }

    if let Some((el, auto_id, name)) = exact.or(fuzzy) {
        let how = activate_uia_element(&el);
        log::info!("[native-taskbar] id=\"{auto_id}\" name=\"{name}\" -> {how}");
        return;
    }
    log::warn!(
        "[native-taskbar] no matching button for {target:?}; UIA descendants={count}, named={}:\n{}",
        dump.len(),
        dump.iter().take(120).cloned().collect::<Vec<_>>().join("\n")
    );
}

/// Activates a native taskbar button: `InvokePattern` first, then `LegacyIAccessible`'s
/// default action. Returns a human-readable outcome (including supported patterns on failure).
fn activate_uia_element(el: &IUIAutomationElement) -> String {
    if let Ok(pat) =
        unsafe { el.GetCurrentPatternAs::<IUIAutomationInvokePattern>(UIA_InvokePatternId) }
    {
        return format!("Invoke {:?}", unsafe { pat.Invoke() });
    }
    if let Ok(pat) = unsafe {
        el.GetCurrentPatternAs::<IUIAutomationLegacyIAccessiblePattern>(
            UIA_LegacyIAccessiblePatternId,
        )
    } {
        return format!("Legacy DoDefaultAction {:?}", unsafe { pat.DoDefaultAction() });
    }
    let supported: Vec<&str> = [
        ("Toggle", UIA_TogglePatternId),
        ("ExpandCollapse", UIA_ExpandCollapsePatternId),
        ("SelectionItem", UIA_SelectionItemPatternId),
    ]
    .into_iter()
    .filter(|(_, id)| unsafe { el.GetCurrentPattern(*id) }.is_ok())
    .map(|(n, _)| n)
    .collect();
    format!("no Invoke/Legacy pattern; supported={supported:?}")
}

fn probe_native_tray_uia() {
    let _guard = crate::win32::com::ComGuard::mta();

    let uia: IUIAutomation =
        match unsafe { CoCreateInstance(&CUIAutomation, None, CLSCTX_INPROC_SERVER) } {
            Ok(u) => u,
            Err(err) => {
                log::warn!("[tray-probe] CoCreateInstance(CUIAutomation) failed: {err}");
                return;
            }
        };

    if let Ok(tray_hwnd) = unsafe { FindWindowW(w!("Shell_TrayWnd"), None) } {
        if !tray_hwnd.is_invalid() {
            probe_handle(&uia, "Shell_TrayWnd", tray_hwnd);
        }
    }
    if let Ok(overflow_hwnd) = unsafe { FindWindowW(w!("TopLevelWindowForOverflowXamlIsland"), None) } {
        if !overflow_hwnd.is_invalid() {
            probe_handle(&uia, "OverflowXamlIsland", overflow_hwnd);
        }
    }
}

fn probe_handle(uia: &IUIAutomation, label: &str, hwnd: HWND) {
    let root = match unsafe { uia.ElementFromHandle(hwnd) } {
        Ok(el) => el,
        Err(err) => {
            log::warn!("[tray-probe] ElementFromHandle({label}) failed: {err}");
            return;
        }
    };
    let Ok(cond) = (unsafe { uia.CreateTrueCondition() }) else {
        return;
    };
    let arr = match unsafe { root.FindAll(TreeScope_Descendants, &cond) } {
        Ok(a) => a,
        Err(err) => {
            log::warn!("[tray-probe] FindAll({label}) failed: {err}");
            return;
        }
    };

    let count = unsafe { arr.Length().unwrap_or(0) };
    log::debug!("[tray-probe] {label} UIA descendants total={count}");

    let mut printed = 0i32;
    for i in 0..count {
        let Ok(el) = (unsafe { arr.GetElement(i) }) else {
            continue;
        };
        let auto_id = unsafe { el.CurrentAutomationId() }
            .map(|b| b.to_string())
            .unwrap_or_default();
        let name = unsafe { el.CurrentName() }
            .map(|b| b.to_string())
            .unwrap_or_default();
        let class_name = unsafe { el.CurrentClassName() }
            .map(|b| b.to_string())
            .unwrap_or_default();
        let ctrl_type = unsafe { el.CurrentControlType() }.map(|c| c.0).unwrap_or(0);
        let rc = unsafe { el.CurrentBoundingRectangle() }.unwrap_or_default();
        let offscreen = unsafe { el.CurrentIsOffscreen() }
            .map(|b| b.as_bool())
            .unwrap_or(false);

        let interesting = auto_id.contains("SystemTray")
            || auto_id.contains("Notify")
            || class_name.contains("SystemTray")
            || class_name.contains("NotifyIcon")
            || (ctrl_type == 50000 && (!name.is_empty() || !auto_id.is_empty()));
        if interesting && printed < 60 {
            log::debug!(
                "[tray-probe] {label} #{i} type={ctrl_type} class=\"{class_name}\" id=\"{auto_id}\" name=\"{name}\" rect=({},{},{},{}) offscreen={offscreen}",
                rc.left, rc.top, rc.right, rc.bottom
            );
            printed += 1;
        }
    }
}
