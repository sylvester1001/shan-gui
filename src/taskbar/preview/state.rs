//! Shared state, command queue, and timing constants for the hover preview host thread.

use std::cell::RefCell;
use std::path::PathBuf;
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Instant;

use windows::Win32::{
    Foundation::{HINSTANCE, HWND},
    UI::WindowsAndMessaging::WM_APP,
};

use super::layout::{PreviewHit, PreviewLayout};
use super::thumbs::ThumbWindow;
use crate::config::{BarConfig, PinnedAppConfig};
use crate::taskbar::popup::{IconBitmap, MenuAnchor};
use crate::theme::MenuLook;

pub(super) const WM_MOUSELEAVE: u32 = 0x02A3;
pub(super) const WM_APP_COMMAND: u32 = WM_APP + 0x31;

pub(super) const TIMER_OPEN: usize = 1;
pub(super) const TIMER_HIDE: usize = 2;
pub(super) const TIMER_TICK: usize = 3;

/// Matches Windows 11 native taskbar thumbnail hover delay (`SPI_GETMOUSEHOVERTIME` = 400ms).
pub(super) const OPEN_DELAY_MS: u32 = 400;
pub(super) const HIDE_GRACE_MS: u32 = 180;
pub(super) const TICK_INTERVAL_MS: u32 = 16;
pub(super) const CLOSE_MAX_MS: u64 = 260;

/// One window entry displayed inside a hover preview card or compact list row.
#[derive(Clone)]
pub struct PreviewWindow {
    pub hwnd_raw: isize,
    pub title: String,
    pub is_active: bool,
    pub icon: Option<IconBitmap>,
}

/// Decoupled description of a taskbar slot or dock group to preview.
#[derive(Clone)]
pub struct PreviewTarget {
    pub key: String,
    pub anchor: MenuAnchor,
    pub look: MenuLook,
    pub windows: Vec<PreviewWindow>,
    pub pinned: Option<PinnedAppConfig>,
    pub launch: Option<PinnedAppConfig>,
    pub config_path: PathBuf,
    pub config: BarConfig,
}

pub(super) enum PreviewCommand {
    HoverEnter(PreviewTarget),
    HoverLeave(String),
    ToggleClick(PreviewTarget),
    SyncLive {
        windows: Vec<(isize, String, bool, Option<IconBitmap>)>,
        look: MenuLook,
    },
    HideNow,
    HandoffToMenu,
}

pub(super) struct ActivePreview {
    pub(super) target: PreviewTarget,
    pub(super) layout: PreviewLayout,
    pub(super) generation: u64,
    pub(super) hover: PreviewHit,
    pub(super) live_thumbs: Vec<bool>,
    pub(super) opened_by_click: bool,
    pub(super) hide_armed: bool,
    pub(super) closing_since: Option<Instant>,
    pub(super) handoff_since: Option<Instant>,
    pub(super) prev_lbtn: bool,
    pub(super) prev_rbtn: bool,
}

pub(super) struct HostState {
    pub(super) h_inst: HINSTANCE,
    pub(super) host_hwnd: HWND,
    pub(super) hit_hwnd: HWND,
    pub(super) thumbs: Vec<ThumbWindow>,
    pub(super) pending_open: Option<PreviewTarget>,
    pub(super) active: Option<ActivePreview>,
}

static COMMAND_QUEUE: Mutex<Vec<PreviewCommand>> = Mutex::new(Vec::new());
static PREVIEW_OPEN: AtomicBool = AtomicBool::new(false);

thread_local! {
    pub(super) static HOST_STATE: RefCell<Option<HostState>> = const { RefCell::new(None) };
}

pub(super) fn is_open() -> bool {
    PREVIEW_OPEN.load(Ordering::Acquire)
}

pub(super) fn set_open(open: bool) {
    PREVIEW_OPEN.store(open, Ordering::Release);
}

pub(super) fn enqueue_command(cmd: PreviewCommand) {
    if let Ok(mut q) = COMMAND_QUEUE.lock() {
        // Coalesce redundant commands to keep UI responsiveness crisp under rapid mouse sweeps.
        match &cmd {
            PreviewCommand::HideNow | PreviewCommand::HandoffToMenu => q.clear(),
            PreviewCommand::HoverEnter(_) => {
                q.retain(|existing| {
                    !matches!(
                        existing,
                        PreviewCommand::HoverEnter(_) | PreviewCommand::HoverLeave(_)
                    )
                });
            }
            PreviewCommand::SyncLive { .. } => {
                q.retain(|existing| !matches!(existing, PreviewCommand::SyncLive { .. }));
            }
            _ => {}
        }
        q.push(cmd);
    }
}

pub(super) fn take_commands() -> Vec<PreviewCommand> {
    COMMAND_QUEUE
        .lock()
        .map(|mut q| std::mem::take(&mut *q))
        .unwrap_or_default()
}
