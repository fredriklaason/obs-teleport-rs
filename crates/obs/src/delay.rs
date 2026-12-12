//! OBS's Render Delay (obs-filters/gpu-delay.c) stores a whole number of
//! textures. It writes one and then draws the oldest, so N textures delay
//! the picture by N - 1 render ticks.

const NS_PER_MS: u64 = 1_000_000;

/// A Render Delay setting and the delay it produces at the current FPS.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct RenderDelay {
    pub setting_ms: i64,
    pub frames: u64,
    pub delay_ns: u64,
}

impl RenderDelay {
    /// Round the requested delay to the nearest render tick, then round
    /// the setting up to whole ms so OBS allocates enough textures.
    /// Return None if the filter's 500 ms slider cannot represent it.
    pub fn nearest(target_ms: i64, interval_ns: u64) -> Option<Self> {
        if !(0..=500).contains(&target_ms) || interval_ns == 0 {
            return None;
        }
        let target_ns = target_ms as u64 * NS_PER_MS;
        let frames = (target_ns + interval_ns / 2) / interval_ns;
        let delay_ns = frames * interval_ns;
        let setting = if frames == 0 {
            0
        } else {
            (delay_ns + interval_ns).div_ceil(NS_PER_MS)
        };
        (setting <= 500).then_some(Self {
            setting_ms: setting as i64,
            frames,
            delay_ns,
        })
    }

    /// What an existing slider value actually renders.
    pub fn from_setting(setting_ms: i64, interval_ns: u64) -> Option<Self> {
        if !(0..=500).contains(&setting_ms) || interval_ns == 0 {
            return None;
        }
        let frames = (setting_ms as u64 * NS_PER_MS / interval_ns).saturating_sub(1);
        Some(Self {
            setting_ms,
            frames,
            delay_ns: frames * interval_ns,
        })
    }

    /// Undo our slider correction, keeping manual changes in milliseconds.
    /// A one-ms nudge can cross a texture boundary. In that case preserve
    /// the frame the user chose, even if the old correction would undo it.
    pub fn requested_ms(setting_ms: i64, correction_ms: i64, interval_ns: u64) -> i64 {
        let requested = setting_ms.saturating_sub(correction_ms);
        let Some(actual) = Self::from_setting(setting_ms, interval_ns) else {
            return requested;
        };
        if Self::nearest(requested.max(0), interval_ns).is_some_and(|d| d.frames == actual.frames) {
            requested
        } else {
            ((actual.delay_ns + NS_PER_MS / 2) / NS_PER_MS) as i64
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn matches_the_rendered_picture_to_within_half_a_tick() {
        for (fps, den) in [(24, 1), (30, 1), (50, 1), (60, 1), (60_000, 1001), (120, 1)] {
            let tick = 1_000_000_000 * den / fps;
            for ms in 0..=500 {
                let Some(delay) = RenderDelay::nearest(ms, tick) else {
                    // Half-tick ties round up, including at the slider limit.
                    assert!(
                        (500 * NS_PER_MS / tick - 1) * tick + tick / 2 <= ms as u64 * NS_PER_MS
                    );
                    continue;
                };
                let textures = delay.setting_ms as u64 * NS_PER_MS / tick;
                let actual = textures.saturating_sub(1) * tick;
                assert_eq!(delay.delay_ns, actual);
                assert!(actual.abs_diff(ms as u64 * NS_PER_MS) * 2 <= tick);
                assert_eq!(
                    RenderDelay::from_setting(delay.setting_ms, tick),
                    Some(delay)
                );
                assert_eq!(
                    RenderDelay::requested_ms(delay.setting_ms, delay.setting_ms - ms, tick),
                    ms
                );
            }
        }
    }

    #[test]
    fn accounts_for_the_texture_being_written_and_the_slider_limit() {
        let tick = 1_000_000_000 / 60;
        let delay = RenderDelay::nearest(45, tick).unwrap();
        assert_eq!((delay.setting_ms, delay.frames), (67, 3));
        assert_eq!(RenderDelay::from_setting(77, tick).unwrap().frames, 3);
        assert_eq!(RenderDelay::from_setting(45, tick).unwrap().frames, 1);
        assert_eq!(RenderDelay::nearest(0, tick).unwrap().setting_ms, 0);
        assert_eq!(RenderDelay::nearest(483, tick).unwrap().setting_ms, 500);
        assert!(RenderDelay::nearest(500, tick).is_none());
        assert!(RenderDelay::nearest(1_000, tick).is_none());
        assert!(RenderDelay::nearest(45, 0).is_none());
    }

    #[test]
    fn keeps_manual_adjustments_across_frame_boundaries() {
        let tick = 1_000_000_000 / 60;
        // A 60 ms request sets the slider to 84 ms (four frames).
        assert_eq!(RenderDelay::requested_ms(84, 24, tick), 60);
        assert_eq!(RenderDelay::requested_ms(101, 24, tick), 77);
        // 83 ms renders only three frames. Reapplying 59 ms would undo the edit.
        assert_eq!(RenderDelay::requested_ms(83, 24, tick), 50);
    }
}
