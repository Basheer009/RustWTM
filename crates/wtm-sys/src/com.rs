//! COM initialisation shared by the modules that call it.

use windows::Win32::Foundation::RPC_E_CHANGED_MODE;
use windows::Win32::System::Com::{COINIT_MULTITHREADED, CoInitializeEx, CoUninitialize};

/// Keeps COM initialised on this thread for the scope of one call. Declared
/// first in each function, so every interface is released before it drops.
pub(crate) struct ComScope {
    owned: bool,
}

impl ComScope {
    pub(crate) fn enter() -> Self {
        // SAFETY: balanced by `Drop` when it succeeds. A thread already in a
        // single-threaded apartment reports RPC_E_CHANGED_MODE and can still
        // make the calls that follow, so that is not treated as an error.
        let hr = unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) };
        Self {
            owned: hr.is_ok() && hr != RPC_E_CHANGED_MODE,
        }
    }
}

impl Drop for ComScope {
    fn drop(&mut self) {
        if self.owned {
            // SAFETY: pairs with the successful CoInitializeEx in `enter`.
            unsafe { CoUninitialize() };
        }
    }
}
