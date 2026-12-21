//! App notification identity helpers for `ruum-gui`.
//!
//! Background / headless OS notification delivery lives in
//! `ruum_core::notify`; this module retains only the bundle identity probe
//! needed by GPUI window notifications.

pub(crate) use ruum_core::notify::{RUUM_APP_ID, RUUM_APP_NAME};

/// Returns whether the current process has native system notification
/// identity (on macOS, requires running inside an app bundle with a bundle
/// identifier; Linux and Windows always support attributed notifications).
#[must_use]
#[cfg_attr(
    not(target_os = "macos"),
    expect(
        clippy::missing_const_for_fn,
        reason = "macOS implementation inspects NSBundle::mainBundle at runtime"
    )
)]
pub(crate) fn has_native_notification_identity() -> bool {
    #[cfg(target_os = "macos")]
    {
        objc2_foundation::NSBundle::mainBundle()
            .bundleIdentifier()
            .is_some()
    }
    #[cfg(not(target_os = "macos"))]
    {
        true
    }
}
