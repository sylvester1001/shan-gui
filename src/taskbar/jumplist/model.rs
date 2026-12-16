//! Data structures shared across the Windows Jump List reader, icon resolver, and launcher.

use crate::taskbar::popup::IconBitmap;

/// One grouped Jump List section (e.g. `已固定`, `常用`, `Recent Folders`, `最近`, `任务`).
#[derive(Clone)]
pub struct JumpListSection {
    pub title: String,
    pub items: Vec<JumpListItem>,
}

/// Deferred recipe for resolving a Jump List row's icon asynchronously off the
/// menu-open critical path without touching disk or third-party Shell icon handlers
/// before the menu renders its text.
#[derive(Clone, Debug)]
pub enum JumpIconSpec {
    /// Explicit icon resource (`icon_path`, `icon_index`) resolved via `ms-appx:` / image decode
    /// or `ExtractIconExW`, with optional MSIX `app_aumid` context and fallback target path.
    Resource {
        icon_path: String,
        icon_index: i32,
        app_aumid: Option<String>,
        fallback_path: String,
    },
    /// KnownFolder / virtual Shell item resolved via cloned PIDL (`IShellItemImageFactory`).
    Pidl {
        pidl_bytes: Vec<u8>,
        cache_key: String,
        fallback_path: String,
        is_dir: Option<bool>,
    },
    /// Local/UNC path resolved via `SHGetFileInfoW` (attribute-based for ordinary files/folders).
    Path {
        path: String,
        is_dir: Option<bool>,
    },
}

/// One executable Jump List row inside a section.
#[derive(Clone)]
pub struct JumpListItem {
    pub title: String,
    pub icon: Option<IconBitmap>,
    /// Populated when the icon was not yet in `ICON_CACHE` and deferred for async fill-in.
    pub icon_spec: Option<JumpIconSpec>,
    pub target: JumpLaunchTarget,
}

/// Resolved launch payload for clicking a Jump List entry.
#[derive(Clone, Debug)]
pub enum JumpLaunchTarget {
    ShellLink {
        target_path: String,
        args: String,
        working_dir: String,
        pidl_bytes: Option<Vec<u8>>,
    },
    PathOrUri(String),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum KnownDirective {
    Unspecified,
    Frequent,
    Recent,
    Hidden,
}

pub(super) struct ParsedCustom {
    pub(super) categories: Vec<JumpListSection>,
    pub(super) tasks: Vec<JumpListItem>,
    pub(super) known: KnownDirective,
}
