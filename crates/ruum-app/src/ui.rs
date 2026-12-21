//! The scale this app draws with: spacing, type, icons and region widths.
//!
//! Everything is in `rem`, following the gpui-kit design guide: type, spacing,
//! controls and icons share one zoom axis, so interface zoom (`ctrl =`,
//! `ctrl -`, `ctrl 0`) keeps every relationship intact instead of only
//! enlarging text. Choose a step by what two things mean to each other, not by
//! the pixels it happens to resolve to today.
//!
//! Radius has a single tier here: Omarchy's surfaces are square, so nothing in
//! this app rounds a corner, and nested surfaces stay concentric by
//! construction.
//!
//! Pixels remain only where a value is physical: hairline borders, the
//! treemap's own geometry (laid out in viewport pixels, then scaled by the
//! view), and positions that come from the pointer.

use gpui_kit::Rems;

/// The guide's semantic spacing scale: 2, 4, 8, 12, 16, 24 and 32 px at the
/// default 16 px rem.
pub(crate) mod space {
    use super::Rems;

    /// Optical correction: an icon baseline, a compact separator.
    pub(crate) const XXS: Rems = Rems(0.125);
    /// Parts of one control: icon and label, title and its description.
    pub(crate) const XS: Rems = Rems(0.25);
    /// Square icon-button padding matching `gpui_omarchy::icon_button`.
    pub(crate) const ICON_BUTTON: Rems = Rems(0.375);
    /// Closely related controls: a button group, dialog actions.
    pub(crate) const SM: Rems = Rems(0.5);
    /// One content group: columns of a row, compact form rows.
    pub(crate) const MD: Rems = Rems(0.75);
    /// Separate groups in one section, and region padding.
    pub(crate) const LG: Rems = Rems(1.0);
    /// Separate sections.
    pub(crate) const XL: Rems = Rems(1.5);
    /// A major region boundary: empty-state breathing room.
    pub(crate) const XXL: Rems = Rems(2.0);
}

/// Type steps. Omarchy's own sizes, so the app reads like its components.
pub(crate) mod text {
    use super::Rems;

    /// Metadata, key caps and tooltips.
    pub(crate) const CAPTION: Rems = Rems(0.6875);
    /// Body text and control labels.
    pub(crate) const BODY: Rems = Rems(0.75);
    /// Window, section and dialog titles.
    pub(crate) const TITLE: Rems = Rems(0.875);
    /// The app name and the selection's name.
    pub(crate) const HEADING: Rems = Rems(1.125);
    /// A figure worth reading from across the room: the free space.
    pub(crate) const FIGURE: Rems = Rems(1.625);
    /// The selection's size: the one number the panel exists to show.
    pub(crate) const DISPLAY: Rems = Rems(2.5);
}

/// Icon slots, sized with the text they sit beside.
pub(crate) mod icon {
    use super::Rems;

    pub(crate) const SM: Rems = Rems(0.75);
    pub(crate) const MD: Rems = Rems(0.875);
    pub(crate) const LG: Rems = Rems(1.375);
}

/// Region and lane widths. Each is the comfortable default for its content at
/// the default rem; they scale with zoom like everything else.
pub(crate) mod size {
    use super::Rems;

    /// A crumb's sibling menu.
    pub(crate) const SIBLING_MENU: Rems = Rems(24.0);
    pub(crate) const SIBLING_MENU_HEIGHT: Rems = Rems(32.0);
    /// The Power Efficiency menu: narrower than a sibling menu, since its
    /// names are four known words, but wide enough for Drain My Battery
    /// beside the check, bar and count.
    pub(crate) const POWER_MENU: Rems = Rems(22.0);
    /// One bar of the Power Efficiency gauge.
    pub(crate) const SIGNAL_BAR: Rems = Rems(0.1875);
    /// A list row's share bar.
    pub(crate) const ROW_BAR: Rems = Rems(5.5);
    /// A legend or identity swatch.
    pub(crate) const SWATCH: Rems = Rems(0.625);
    /// A thin meter: share of the scan, the disk.
    pub(crate) const METER: Rems = Rems(0.3125);
    /// The meter on the scanning panel.
    pub(crate) const SCANNING_METER: Rems = Rems(26.25);
    /// The Size | Files | Age choice in the settings row.
    pub(crate) const RANKING_CHOICE: Rems = Rems(11.0);
    /// The review screen's summary column.
    pub(crate) const REVIEW_SUMMARY: Rems = Rems(22.5);
    /// The review list's share-bar lane.
    pub(crate) const SHARE_LANE: Rems = Rems(6.0);
    /// The review list's size lane: right-aligned, so sizes compare.
    pub(crate) const SIZE_LANE: Rems = Rems(5.0);
    /// The cursor tooltip.
    pub(crate) const TOOLTIP: Rems = Rems(16.75);
    /// Height of the directory and mount list in the unified picker modal.
    pub(crate) const SOURCE_LIST_HEIGHT: Rems = Rems(18.0);
    /// Width of the unified directory / mount picker modal.
    pub(crate) const VOLUME_MODAL: Rems = Rems(34.0);
    /// Width of the remote Docker inspection and cleanup modal.
    pub(crate) const DOCKER_MODAL: Rems = Rems(48.0);
    /// The keyboard overlay.
    pub(crate) const HELP: Rems = Rems(32.5);
    /// The key column of the keyboard overlay.
    pub(crate) const KEY_LANE: Rems = Rems(7.0);
    /// Global left icon rail width.
    pub(crate) const ICON_RAIL: Rems = Rems(3.25);
    /// Floating toast notification max width.
    pub(crate) const TOAST: Rems = Rems(26.0);
    /// Floating toast notification max height.
    pub(crate) const TOAST_MAX_H: Rems = Rems(10.0);
    /// Bottom offset of floating toast and non-blocking update banner.
    pub(crate) const TOAST_BOTTOM: Rems = Rems(3.5);
    /// Bottom offset when update banner stacks above an active toast.
    pub(crate) const UPDATE_BANNER_STACKED_BOTTOM: Rems = Rems(7.0);
    /// Width of the software update card modal.
    pub(crate) const UPDATE_MODAL: Rems = Rems(36.0);
    /// Maximum height of the scrollable changelog block inside update modal.
    pub(crate) const CHANGELOG_MAX_H: Rems = Rems(16.0);
    /// Accent indicator dot size on the left icon rail update button.
    pub(crate) const UPDATE_DOT: Rems = Rems(0.4375);
    /// Bounded width of the horizontally scrollable host tag strip in top bar.
    pub(crate) const HOST_TABS_MAX: Rems = Rems(18.0);
    /// Minimum width reserved for the Explore top bar's navigation group
    /// before the right-hand view controls wrap onto a second row.
    pub(crate) const TOP_BAR_NAV_MIN: Rems = Rems(18.0);
    /// Expanded inline name-filter box width in the Explore top bar.
    pub(crate) const INLINE_FIND: Rems = Rems(22.0);
    /// Minimum width of the expanded inline name-filter box on narrow windows.
    pub(crate) const INLINE_FIND_MIN: Rems = Rems(13.0);
    /// Left category sidebar width on the Zed-style Settings page.
    pub(crate) const SETTINGS_NAV: Rems = Rems(12.5);
    /// Height (and square button width) of the Linux CSD titlebar.
    pub(crate) const TITLE_BAR: Rems = Rems(2.125);
    /// Fixed width for the monospace item/percent counter in the cleanup
    /// progress window.
    pub(crate) const CLEANUP_COUNTER_LANE: Rems = Rems(10.0);
    /// Fixed single-line height for the current-path lane in the cleanup
    /// progress window.
    pub(crate) const CLEANUP_PATH_LANE_H: Rems = Rems(1.25);
    /// Width of the first-run AI setup 3-choice onboarding modal.
    pub(crate) const AI_SETUP_MODAL: Rems = Rems(36.0);
    /// Width of the Ruum Cloud billing / pass upgrade modal.
    pub(crate) const CLOUD_BILLING_MODAL: Rems = Rems(34.0);
    /// Square size of the Alipay QR checkout canvas inside `CloudBillingModal`.
    pub(crate) const CLOUD_QR_CODE: Rems = Rems(12.5);
    /// Maximum height of the scrollable model list in AI settings.
    pub(crate) const CLOUD_MODELS_MAX_H: Rems = Rems(14.0);
    /// Maximum height of the scrollable CLI/ACP spec chip list in AI settings.
    pub(crate) const AI_SPEC_LIST_MAX_H: Rems = Rems(4.5);
}

/// Interface zoom steps, as a factor of the 16 px default rem.
pub(crate) const ZOOM_STEPS: [f32; 7] =
    [0.75, 0.875, 1.0, 1.125, 1.25, 1.5, 1.75];

/// The default rem, in pixels.
pub(crate) const BASE_REM: f32 = 16.0;
