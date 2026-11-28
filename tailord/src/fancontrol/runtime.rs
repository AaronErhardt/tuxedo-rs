use crate::suspend::process_suspend;

use super::{buffer::TemperatureBuffer, FanRuntimeData};

use std::time::Duration;

impl FanRuntimeData {
    #[tracing::instrument(level = "debug", skip(self))]
    pub async fn fan_control_loop(&mut self) {
        loop {
            // Add the current temperature to history
            let current_temp = self.update_temp();

            let target_fan_speed = self.profile.calc_target_fan_speed(current_temp);
            let fan_diff = self.fan_speed.abs_diff(target_fan_speed);

            let fan_increment = calc_fan_increment(self.fan_speed, target_fan_speed);

            // Update fan speed
            self.set_speed(if target_fan_speed > self.fan_speed {
                self.fan_speed.saturating_add(fan_increment).min(100)
            } else {
                self.fan_speed.saturating_sub(fan_increment)
            });

            let delay = suitable_delay(&self.temp_history, fan_diff);

            tracing::debug!(
                "Fan {}: Current temperature is {current_temp}°C, fan speed: {}%, target fan speed: {target_fan_speed} \
                fan diff: {fan_diff}, fan increment {fan_increment}, delay: {delay:?}", self.fan_idx, self.fan_speed
            );

            tokio::select! {
                _ = tokio::time::sleep(delay) => {},
                _ = process_suspend(&mut self.suspend_receiver) => {
                    self.fan_speed = self.io.get_fan_speed_percent(self.fan_idx).unwrap();
                }
            }
        }
    }
}

/// Calculate how far to move the fan speed towards the target in one step.
///
/// The original formula was `fan_diff / 4 + (target_fan_speed / 50)`, meant to
/// take small steps and — per the comment it carried — to avoid reacting to
/// tiny differences at low temperatures.
///
/// Because of integer division that expression is 0 whenever the difference is
/// below 4 and the target is below 50, so the control loop stops moving while
/// still short of the target. Since `set_speed` only writes when the value
/// actually changes, the driver then receives no further updates at all and the
/// EC reverts to its own fan curve.
///
/// Observed on an InfinityBook Pro AMD Gen9: after boot tailord adopts the
/// speed the EC had set (high), ramps down and freezes at 3% with
/// `fan diff: 3, fan increment 0` while the target is 0. The fan keeps running.
///
/// The same expression misbehaves at the other end: with no difference left it
/// still returns 1 for any target of 50 or above, so the loop oscillates between
/// the target and one below it indefinitely. Hence the explicit zero case.
///
/// The dead zone cannot be preserved in a stateless loop: it is re-evaluated on
/// every iteration, so it also triggers in the middle of an ongoing approach and
/// freezes the loop 1-3 points short of the target — in both directions. Always
/// move at least one step while a difference remains.
fn calc_fan_increment(fan_speed: u8, target_fan_speed: u8) -> u8 {
    let fan_diff = fan_speed.abs_diff(target_fan_speed);

    if fan_diff == 0 {
        0
    } else {
        (fan_diff / 4 + (target_fan_speed / 50)).max(1)
    }
}

/// Calculate a suitable delay to reduce CPU usage.
fn suitable_delay(temp_buffer: &TemperatureBuffer, fan_diff: u8) -> Duration {
    // How much is the temperature changing?
    let temperature_pressure = temp_buffer.diff_to_min_in_history();

    // How much is the fan speed off from the ideal value?
    let fan_diff_pressure = fan_diff / 2;

    // Calculate an overall pressure value from 0 to 15.
    let pressure = temperature_pressure
        .saturating_add(fan_diff_pressure)
        .min(15);

    // Define a falling exponential function with time constant -1/7.
    // This should yield decent results but the formula might be tuned
    // to perform better.
    // 0  -> 2000ms
    // 15 -> ~230ms
    const TAU: f64 = -1.0 / 7.0;
    let delay = 2000.0 * (pressure as f64 * TAU).exp();
    Duration::from_millis(delay as u64)
}

#[cfg(test)]
mod test {
    use crate::fancontrol::buffer::TemperatureBuffer;

    use super::{calc_fan_increment, suitable_delay};

    /// One iteration of the control loop, mirroring `fan_control_loop`.
    fn step(fan_speed: u8, target: u8, increment: fn(u8, u8) -> u8) -> u8 {
        let inc = increment(fan_speed, target);
        if target > fan_speed {
            fan_speed.saturating_add(inc).min(100)
        } else {
            fan_speed.saturating_sub(inc)
        }
    }

    /// Run the loop until it stops moving; returns the speed it settles on.
    fn settle(start: u8, target: u8, increment: fn(u8, u8) -> u8) -> u8 {
        let mut speed = start;
        for _ in 0..1000 {
            let next = step(speed, target, increment);
            if next == speed {
                break;
            }
            speed = next;
        }
        speed
    }

    /// The original formula, kept here to pin down the regression.
    fn increment_before_fix(fan_speed: u8, target_fan_speed: u8) -> u8 {
        let fan_diff = fan_speed.abs_diff(target_fan_speed);
        fan_diff / 4 + (target_fan_speed / 50)
    }

    /// Regression: coming down from the speed the EC set at boot, the old
    /// formula freezes at 3% and never reaches the target of 0. This is the
    /// exact ramp seen in the journal.
    #[test]
    fn old_formula_gets_stuck_short_of_the_target() {
        let mut speed = 75;
        let mut ramp = vec![speed];
        for _ in 0..20 {
            let next = step(speed, 0, increment_before_fix);
            if next == speed {
                break;
            }
            speed = next;
            ramp.push(speed);
        }
        assert_eq!(ramp, vec![75, 57, 43, 33, 25, 19, 15, 12, 9, 7, 6, 5, 4, 3]);
        assert_eq!(speed, 3);

        // It also fails while ramping up: the loop stalls below the target.
        assert_eq!(settle(0, 4, increment_before_fix), 1);
        assert_eq!(settle(0, 30, increment_before_fix), 27);
    }

    /// The cause in isolation: integer division wipes out small steps.
    #[test]
    fn old_formula_yields_a_zero_step() {
        for diff in 1..4u8 {
            assert_eq!(increment_before_fix(diff, 0), 0);
        }
    }

    /// The fix converges from every starting point to every target.
    #[test]
    fn fan_speed_always_reaches_the_target() {
        for target in 0..=100u8 {
            for start in 0..=100u8 {
                assert_eq!(
                    settle(start, target, calc_fan_increment),
                    target,
                    "start {start} -> target {target}"
                );
            }
        }
    }

    /// Approaching the target must never overshoot it.
    #[test]
    fn fan_speed_does_not_overshoot() {
        for target in 0..=100u8 {
            for start in 0..=100u8 {
                let next = step(start, target, calc_fan_increment);
                if start > target {
                    assert!(next >= target, "start {start}, target {target}: {next}");
                } else if start < target {
                    assert!(next <= target, "start {start}, target {target}: {next}");
                }
            }
        }
    }

    /// A reached target stays put — no jitter around the set point.
    ///
    /// The old formula failed this for every target of 50 or above: with
    /// `fan_diff == 0` the term `target_fan_speed / 50` is still 1, so the loop
    /// stepped down to 49, back up to 50, down again — forever. Every one of
    /// those flips is a write to the EC, since `set_speed` writes whenever the
    /// value changes.
    #[test]
    fn reached_target_is_stable() {
        // The regression this guards against.
        assert_eq!(increment_before_fix(50, 50), 1);
        assert_eq!(step(50, 50, increment_before_fix), 49);
        assert_eq!(step(49, 50, increment_before_fix), 50);

        for speed in 0..=100u8 {
            assert_eq!(calc_fan_increment(speed, speed), 0);
            assert_eq!(step(speed, speed, calc_fan_increment), speed);
        }
    }

    #[test]
    fn test_suitable_delay() {
        let mut temp_buffer = TemperatureBuffer::new(20);

        // Test with no pressure.
        assert_eq!(suitable_delay(&temp_buffer, 0).as_millis(), 2000);

        // Test with max pressure.
        assert_eq!(suitable_delay(&temp_buffer, 255).as_millis(), 234);

        // Test with pressure 1.
        assert_eq!(suitable_delay(&temp_buffer, 2).as_millis(), 1733);

        // Test with pressure 1 but this time through temperature diff.
        temp_buffer.update(21);
        assert_eq!(suitable_delay(&temp_buffer, 0).as_millis(), 1733);
    }
}
