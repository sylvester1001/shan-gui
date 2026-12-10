//! COM apartment RAII guards and `IPropertyStore` helpers.

use windows::Win32::{
    Foundation::PROPERTYKEY,
    System::Com::{
        COINIT, COINIT_APARTMENTTHREADED, COINIT_MULTITHREADED, CoInitializeEx, CoUninitialize,
        StructuredStorage::{PropVariantClear, PropVariantToStringAlloc},
    },
    UI::Shell::PropertiesSystem::IPropertyStore,
};

use super::wstr::take_pwstr;

/// RAII guard for `CoInitializeEx` / `CoUninitialize`.
///
/// Calls `CoUninitialize` on drop when `CoInitializeEx` returned `S_OK` or `S_FALSE`
/// (`hr.is_ok()`), and skips `CoUninitialize` when initialization failed (including
/// `RPC_E_CHANGED_MODE`, where the thread is already initialized in another apartment).
pub struct ComGuard {
    should_uninit: bool,
}

impl ComGuard {
    fn enter(flags: COINIT) -> Self {
        let hr = unsafe { CoInitializeEx(None, flags) };
        Self {
            should_uninit: hr.is_ok(),
        }
    }

    /// Enters an STA (`COINIT_APARTMENTTHREADED`) scope on the current thread.
    pub fn sta() -> Self {
        Self::enter(COINIT_APARTMENTTHREADED)
    }

    /// Enters an MTA (`COINIT_MULTITHREADED`) scope on the current thread.
    pub fn mta() -> Self {
        Self::enter(COINIT_MULTITHREADED)
    }
}

impl Drop for ComGuard {
    fn drop(&mut self) {
        if self.should_uninit {
            unsafe { CoUninitialize() };
        }
    }
}

/// Reads a trimmed, non-empty string property from a COM `IPropertyStore`,
/// freeing both the `PROPVARIANT` and allocated `PWSTR`.
pub unsafe fn read_prop_string(store: &IPropertyStore, key: &PROPERTYKEY) -> Option<String> {
    let mut pv = unsafe { store.GetValue(key) }.ok()?;
    let text = unsafe { PropVariantToStringAlloc(&pv) }.ok().map(take_pwstr);
    let _ = unsafe { PropVariantClear(&mut pv) };
    text.map(|s| s.trim().to_string()).filter(|s| !s.is_empty())
}
