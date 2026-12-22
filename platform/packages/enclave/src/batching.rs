//! What an operator may set about batches (TRUST.md#submitting-results,
//! OPERATIONS.md#configuration): the window, the age limits and the gas cap,
//! which the api answers each heartbeat with. The api is never trusted with
//! them, so each is held inside bounds of the image:
//!
//! - The window is a whole number of the image's own windows. Every boundary
//!   then falls on the image's grid, whatever is asked, so no setting, and no
//!   run of changing settings, times a session's end more finely than the
//!   image's own window does.
//! - An entry waits at least a window and never past [`AGE_WINDOWS`] of the
//!   image's, whatever the gas price or the setting.
//! - What isn't set, or what the api leaves out, is the image's own.

use botstadia_shared::platform::RunnerSettings;

/// The longest window a setting may ask for, in the image's own.
pub const MAX_WINDOWS: u64 = 5;
/// The longest an anchor or a result waits for its batch, in the image's own
/// windows: half an hour in prod's image.
pub const AGE_WINDOWS: u64 = 10;
/// The gas price (gwei) above which a batch waits, unless set.
pub const GAS_CAP_GWEI: u64 = 1;

const GWEI: u128 = 1_000_000_000;

/// The batch settings in force.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Batching {
    /// The image's own window (ms): the grid every boundary is on.
    pub unit_ms: u64,
    pub window_ms: u64,
    pub anchor_age_ms: u64,
    pub result_age_ms: u64,
    pub gas_cap_wei: u128,
}

impl Batching {
    /// The image's own, with nothing set.
    pub fn own(unit_ms: u64) -> Self {
        let unit_ms = unit_ms.max(1);
        Self {
            unit_ms,
            window_ms: unit_ms,
            anchor_age_ms: unit_ms * AGE_WINDOWS,
            result_age_ms: unit_ms * AGE_WINDOWS,
            gas_cap_wei: u128::from(GAS_CAP_GWEI) * GWEI,
        }
    }

    /// What the api asks for, inside the image's bounds.
    pub fn asked(unit_ms: u64, s: &RunnerSettings) -> Self {
        let own = Self::own(unit_ms);
        let ms = |seconds: u64| seconds.saturating_mul(1000);
        let window_ms = s.batch_window_seconds.map_or(own.window_ms, |w| {
            ms(w).div_ceil(own.unit_ms).clamp(1, MAX_WINDOWS) * own.unit_ms
        });
        let age =
            |asked: Option<u64>, most: u64| asked.map_or(most, |a| ms(a).clamp(window_ms, most));
        Self {
            unit_ms: own.unit_ms,
            window_ms,
            anchor_age_ms: age(s.anchor_age_limit_seconds, own.anchor_age_ms),
            result_age_ms: age(s.result_age_limit_seconds, own.result_age_ms),
            gas_cap_wei: s
                .gas_cap_gwei
                .map_or(own.gas_cap_wei, |g| u128::from(g) * GWEI),
        }
    }

    /// The most an anchor's and its result's batches could wait together,
    /// whatever is set later.
    pub fn longest_waits_s(unit_ms: u64) -> u64 {
        2 * AGE_WINDOWS * unit_ms / 1000
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const UNIT: u64 = 180_000;

    fn window(seconds: u64) -> u64 {
        Batching::asked(
            UNIT,
            &RunnerSettings {
                batch_window_seconds: Some(seconds),
                ..Default::default()
            },
        )
        .window_ms
    }

    #[test]
    fn nothing_set_is_the_images_own() {
        let got = Batching::asked(UNIT, &RunnerSettings::default());
        assert_eq!(got, Batching::own(UNIT));
        assert_eq!(got.result_age_ms, 1_800_000);
        assert_eq!(got.gas_cap_wei, 1_000_000_000);
    }

    /// A shorter window, or one off the grid, would let whoever sets it time
    /// a session's end more finely than the image's own window.
    #[test]
    fn a_window_is_whole_windows_of_the_images_and_never_shorter_or_past_its_ceiling() {
        assert_eq!(window(0), UNIT);
        assert_eq!(window(1), UNIT);
        assert_eq!(window(180), UNIT);
        assert_eq!(window(181), 2 * UNIT);
        assert_eq!(window(360), 2 * UNIT);
        assert_eq!(window(u64::MAX), MAX_WINDOWS * UNIT);
    }

    #[test]
    fn no_setting_holds_an_entry_past_the_images_ceiling_or_sends_one_before_a_window() {
        let ages = |a: u64| {
            let b = Batching::asked(
                UNIT,
                &RunnerSettings {
                    batch_window_seconds: Some(360),
                    anchor_age_limit_seconds: Some(a),
                    result_age_limit_seconds: Some(a),
                    gas_cap_gwei: Some(0),
                },
            );
            assert_eq!(b.gas_cap_wei, 0);
            assert_eq!(b.anchor_age_ms, b.result_age_ms);
            b.result_age_ms
        };
        assert_eq!(ages(0), 360_000);
        assert_eq!(ages(900), 900_000);
        assert_eq!(ages(u64::MAX), 1_800_000);
        assert_eq!(Batching::longest_waits_s(UNIT), 3_600);
    }

    /// The admin site's defaults are what an image does with nothing set.
    #[cfg(feature = "testing")]
    #[test]
    fn the_knobs_defaults_are_prods_images_own() {
        let own = Batching::own(crate::constants::PROD_WAITS.window_ms);
        let default = |key: &str| -> u64 {
            botstadia_backend::knobs::DEFAULTS
                .iter()
                .find(|(k, _)| *k == key)
                .and_then(|(_, v)| v.parse().ok())
                .unwrap()
        };
        assert_eq!(default("batch_window_seconds") * 1000, own.window_ms);
        assert_eq!(
            default("anchor_age_limit_seconds") * 1000,
            own.anchor_age_ms
        );
        assert_eq!(
            default("result_age_limit_seconds") * 1000,
            own.result_age_ms
        );
        assert_eq!(default("gas_cap_gwei"), GAS_CAP_GWEI);
    }
}
