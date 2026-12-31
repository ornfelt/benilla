//! The auto-return's rows: the 1.12 CVars `ArmAutoReturn` (`0x510960`) reads a return's delay and
//! factor from, at each edge that arms one.

use super::camera::{FollowState, FollowStyle};

/// One row's CVars, delay first (the suffix table `0x84f4c4`).
type Names = [&'static str; 2];

/// `cameraSmooth<Style><State>{Delay,Factor}` (`0x50bb5e`, records at `0xbe0e70`), by
/// [`FollowStyle`] and [`FollowState`].
const STATE_ROWS: [[Names; 7]; 3] = [
    [
        ["cameraSmoothNeverIdleDelay", "cameraSmoothNeverIdleFactor"],
        ["cameraSmoothNeverStopDelay", "cameraSmoothNeverStopFactor"],
        [
            "cameraSmoothNeverTrackDelay",
            "cameraSmoothNeverTrackFactor",
        ],
        ["cameraSmoothNeverMoveDelay", "cameraSmoothNeverMoveFactor"],
        [
            "cameraSmoothNeverStrafeDelay",
            "cameraSmoothNeverStrafeFactor",
        ],
        ["cameraSmoothNeverTurnDelay", "cameraSmoothNeverTurnFactor"],
        ["cameraSmoothNeverFearDelay", "cameraSmoothNeverFearFactor"],
    ],
    [
        ["cameraSmoothSmartIdleDelay", "cameraSmoothSmartIdleFactor"],
        ["cameraSmoothSmartStopDelay", "cameraSmoothSmartStopFactor"],
        [
            "cameraSmoothSmartTrackDelay",
            "cameraSmoothSmartTrackFactor",
        ],
        ["cameraSmoothSmartMoveDelay", "cameraSmoothSmartMoveFactor"],
        [
            "cameraSmoothSmartStrafeDelay",
            "cameraSmoothSmartStrafeFactor",
        ],
        ["cameraSmoothSmartTurnDelay", "cameraSmoothSmartTurnFactor"],
        ["cameraSmoothSmartFearDelay", "cameraSmoothSmartFearFactor"],
    ],
    [
        [
            "cameraSmoothAlwaysIdleDelay",
            "cameraSmoothAlwaysIdleFactor",
        ],
        [
            "cameraSmoothAlwaysStopDelay",
            "cameraSmoothAlwaysStopFactor",
        ],
        [
            "cameraSmoothAlwaysTrackDelay",
            "cameraSmoothAlwaysTrackFactor",
        ],
        [
            "cameraSmoothAlwaysMoveDelay",
            "cameraSmoothAlwaysMoveFactor",
        ],
        [
            "cameraSmoothAlwaysStrafeDelay",
            "cameraSmoothAlwaysStrafeFactor",
        ],
        [
            "cameraSmoothAlwaysTurnDelay",
            "cameraSmoothAlwaysTurnFactor",
        ],
        [
            "cameraSmoothAlwaysFearDelay",
            "cameraSmoothAlwaysFearFactor",
        ],
    ],
];

/// `cameraSmoothViewData<Style>Yaw{Delay,Factor}` (`0x50bbfe`, records at `0xbe0fe8`), by
/// [`FollowStyle`].
const YAW_ROWS: [Names; 3] = [
    [
        "cameraSmoothViewDataNeverYawDelay",
        "cameraSmoothViewDataNeverYawFactor",
    ],
    [
        "cameraSmoothViewDataSmartYawDelay",
        "cameraSmoothViewDataSmartYawFactor",
    ],
    [
        "cameraSmoothViewDataAlwaysYawDelay",
        "cameraSmoothViewDataAlwaysYawFactor",
    ],
];

/// `cameraSmoothViewData<Style>Pitch{Delay,Factor}`, as [`YAW_ROWS`].
const PITCH_ROWS: [Names; 3] = [
    [
        "cameraSmoothViewDataNeverPitchDelay",
        "cameraSmoothViewDataNeverPitchFactor",
    ],
    [
        "cameraSmoothViewDataSmartPitchDelay",
        "cameraSmoothViewDataSmartPitchFactor",
    ],
    [
        "cameraSmoothViewDataAlwaysPitchDelay",
        "cameraSmoothViewDataAlwaysPitchFactor",
    ],
];

/// Every row's names, in [`ReturnRows`]' order.
fn names() -> impl Iterator<Item = &'static Names> {
    let axes = YAW_ROWS.iter().chain(&PITCH_ROWS);
    STATE_ROWS.as_flattened().iter().chain(axes)
}

/// The rows' values, `[delay in seconds, factor]`.
#[derive(Clone, Copy, PartialEq, Debug)]
pub(crate) struct ReturnRows {
    state: [[[f32; 2]; 7]; 3],
    yaw: [[f32; 2]; 3],
    pitch: [[f32; 2]; 3],
}

impl Default for ReturnRows {
    /// The registered defaults (`0x84f4f8`, `0x84f5a0`).
    fn default() -> Self {
        const OFF: [f32; 2] = [0.0, 0.0];
        const ON: [f32; 2] = [0.0, 1.0];
        // Driven from outside, Smart waits 0.4 s and swings at a tenth of the speed.
        const DRIVEN: [f32; 2] = [0.4, 10.0];
        Self {
            state: [[OFF; 7], [OFF, OFF, DRIVEN, ON, ON, ON, DRIVEN], [ON; 7]],
            yaw: [OFF, ON, ON],
            pitch: [OFF, ON, OFF],
        }
    }
}

/// `0x510aa9`-`0x510ae1`: under 0 reads 0, and 100 or more reads 99.
fn held(v: f32) -> f32 {
    if v < 0.0 {
        0.0
    } else if v >= 100.0 {
        99.0
    } else {
        v
    }
}

impl ReturnRows {
    /// Take the CVar `name`'s value; `false` if it is none of these rows.
    pub(super) fn set(&mut self, name: &str, value: f32) -> bool {
        let values = self
            .state
            .as_flattened_mut()
            .iter_mut()
            .chain(&mut self.yaw)
            .chain(&mut self.pitch);
        for (names, values) in names().zip(values) {
            for (n, v) in names.iter().zip(values) {
                if n.eq_ignore_ascii_case(name) {
                    *v = value;
                    return true;
                }
            }
        }
        false
    }

    /// The yaw return's `(delay, factor)`; factor 0 cancels.
    pub(super) fn yaw(&self, style: FollowStyle, state: FollowState) -> (f32, f32) {
        self.axis(style, state, self.yaw[style as usize])
    }

    /// The pitch return's.
    pub(super) fn pitch(&self, style: FollowStyle, state: FollowState) -> (f32, f32) {
        self.axis(style, state, self.pitch[style as usize])
    }

    /// The axis's row on the state's: its delay added and its factor multiplied, each then [`held`]
    /// again (`0x510b61`, `0x510b6a`).
    fn axis(&self, style: FollowStyle, state: FollowState, axis: [f32; 2]) -> (f32, f32) {
        let [delay, factor] = self.state[style as usize][state as usize].map(held);
        (held(delay + axis[0]), held(factor * axis[1]))
    }

    /// Every row's CVar with its value here.
    #[cfg(test)]
    pub(crate) fn named(&self) -> Vec<(&'static str, f32)> {
        let values = self
            .state
            .as_flattened()
            .iter()
            .chain(&self.yaw)
            .chain(&self.pitch);
        names()
            .zip(values)
            .flat_map(|(n, v)| [(n[0], v[0]), (n[1], v[1])])
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The state's row and the style's yaw row make one delay and one factor (`0x510b00`), each
    /// kept from 0 to 99 before and after (`0x510ad1`, `0x510ba1`).
    #[test]
    fn a_returns_delay_adds_and_its_factor_multiplies() {
        let (smart, moving) = (FollowStyle::Smart, FollowState::Move);
        let mut rows = ReturnRows::default();
        let mut set = |name: &str, v: f32| {
            assert!(rows.set(name, v), "{name}");
            rows.yaw(smart, moving)
        };
        assert_eq!(set("CAMERASMOOTHSMARTMOVEDELAY", 0.5), (0.5, 1.0));
        assert_eq!(set("cameraSmoothViewDataSmartYawDelay", 0.25), (0.75, 1.0));
        assert_eq!(set("cameraSmoothSmartMoveFactor", 3.0), (0.75, 3.0));
        assert_eq!(set("cameraSmoothViewDataSmartYawFactor", 2.0), (0.75, 6.0));
        assert_eq!(set("cameraSmoothSmartMoveFactor", 60.0), (0.75, 99.0));
        assert_eq!(set("cameraSmoothSmartMoveFactor", 100.0), (0.75, 99.0));
        assert_eq!(set("cameraSmoothSmartMoveFactor", -1.0), (0.75, 0.0));
        assert_eq!(set("cameraSmoothSmartMoveDelay", -1.0), (0.25, 0.0));
        assert!(!rows.set("cameraSmoothStyle", 1.0));
        // The pitch has its own rows, off under Always.
        rows.set("cameraSmoothSmartMoveFactor", 2.0);
        rows.set("cameraSmoothViewDataSmartPitchFactor", 4.0);
        assert_eq!(rows.pitch(smart, moving), (0.0, 8.0));
        assert_eq!(rows.pitch(FollowStyle::Always, moving), (0.0, 0.0));
        // Its neighbours are their own.
        assert_eq!(rows.yaw(smart, FollowState::Idle), (0.25, 0.0));
        assert_eq!(rows.yaw(FollowStyle::Always, moving), (0.0, 1.0));
    }
}
