//! Fan curve logic: pure functions, so they're testable without hardware.

use crate::settings::FanSettings;

/// Linear interpolation over the (temp, rpm) curve.
pub fn curve_rpm(curve: &[(u32, u32)], temp: u32) -> u32 {
    if curve.is_empty() {
        return 0;
    }
    let mut pts = curve.to_vec();
    pts.sort_by_key(|p| p.0);
    if temp <= pts[0].0 {
        return pts[0].1;
    }
    for w in pts.windows(2) {
        let ((t0, r0), (t1, r1)) = (w[0], w[1]);
        if temp <= t1 {
            if t1 == t0 {
                return r1;
            }
            let f = (temp - t0) as f64 / (t1 - t0) as f64;
            return (r0 as f64 + f * (r1 as f64 - r0 as f64)).round() as u32;
        }
    }
    pts.last().unwrap().1
}

/// Hysteresis state so fans don't hunt up and down every few seconds.
#[derive(Default)]
pub struct CurveState {
    pub applied_rpm: u32,
    lower_since: Option<std::time::Instant>,
}

impl CurveState {
    /// Returns Some(rpm) when the fans should be changed.
    pub fn next(&mut self, s: &FanSettings, gpu_temp: u32, cpu_load: f64, max_rpm: u32) -> Option<u32> {
        let mut target = if gpu_temp >= s.safety_temp_c {
            max_rpm
        } else {
            curve_rpm(&s.curve, gpu_temp)
        };
        if cpu_load >= s.cpu_load_threshold as f64 {
            target = target.max(s.cpu_load_floor_rpm);
        }
        target = (target / 100) * 100;

        if self.applied_rpm == 0 || target > self.applied_rpm {
            // Ramp up immediately.
            self.lower_since = None;
            if target != self.applied_rpm {
                self.applied_rpm = target;
                return Some(target);
            }
            return None;
        }
        if target + 300 <= self.applied_rpm {
            // Ramp down only after 12 s of consistently lower demand.
            let since = *self.lower_since.get_or_insert_with(std::time::Instant::now);
            if since.elapsed().as_secs() >= 12 {
                self.lower_since = None;
                self.applied_rpm = target;
                return Some(target);
            }
        } else {
            self.lower_since = None;
        }
        None
    }

    pub fn reset(&mut self) {
        self.applied_rpm = 0;
        self.lower_since = None;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn interpolates() {
        let c = vec![(40, 2500), (60, 3500), (80, 5300)];
        assert_eq!(curve_rpm(&c, 30), 2500);
        assert_eq!(curve_rpm(&c, 50), 3000);
        assert_eq!(curve_rpm(&c, 70), 4400);
        assert_eq!(curve_rpm(&c, 95), 5300);
    }

    #[test]
    fn safety_and_load_floor() {
        let s = FanSettings::default();
        let mut st = CurveState::default();
        assert_eq!(st.next(&s, 90, 10.0, 5300), Some(5300));
        let mut st = CurveState::default();
        let r = st.next(&s, 40, 95.0, 5300).unwrap();
        assert!(r >= s.cpu_load_floor_rpm);
    }

    #[test]
    fn ramps_down_slowly() {
        let s = FanSettings::default();
        let mut st = CurveState::default();
        assert!(st.next(&s, 80, 0.0, 5300).is_some());
        assert_eq!(st.next(&s, 40, 0.0, 5300), None);
    }
}
