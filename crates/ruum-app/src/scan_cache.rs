//! Re-exports of [`ruum_core::scan_cache`] for GUI and window-harness callers.

pub(crate) use ruum_core::scan_cache::{
    EXTERNAL_SCAN_CANCELLED, ExternalFlightHandle, ExternalFlightStart,
    JoinedFlightHandle, LocalScanCoordinator, RemoteScanCoordinators,
    SCAN_CACHE_TTL, normalize_local_cache_key, normalize_remote_cache_key,
};
