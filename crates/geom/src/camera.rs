//! Camera path math: easing curves, look-at rotations, framing distances
//! and orbit (turntable) keyframes. Angles are in radians unless a name
//! says degrees; Blender cameras look down their local -Z with +Y up.

pub type V3 = [f64; 3];

/// Speed profile along a path.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum Ease {
    #[default]
    Linear,
    In,
    Out,
    InOut,
}

/// Eased progress for t in 0..1 (cubic curves; t is clamped).
pub fn ease(t: f64, e: Ease) -> f64 {
    let t = t.clamp(0.0, 1.0);
    match e {
        Ease::Linear => t,
        Ease::In => t * t * t,
        Ease::Out => 1.0 - (1.0 - t).powi(3),
        Ease::InOut => {
            if t < 0.5 {
                4.0 * t * t * t
            } else {
                1.0 - (-2.0 * t + 2.0).powi(3) / 2.0
            }
        }
    }
}

/// Euler XYZ rotation of a camera at `eye` looking at `target` without
/// roll. None when the two points coincide.
pub fn look_euler(eye: V3, target: V3) -> Option<V3> {
    let d = [target[0] - eye[0], target[1] - eye[1], target[2] - eye[2]];
    let len = (d[0] * d[0] + d[1] * d[1] + d[2] * d[2]).sqrt();
    if len < 1e-9 {
        return None;
    }
    let d = [d[0] / len, d[1] / len, d[2] / len];
    // Rz(rz) * Rx(rx) * (0, 0, -1) = (-sin rz sin rx, cos rz sin rx, -cos rx).
    let rx = (-d[2]).clamp(-1.0, 1.0).acos();
    let horizontal = (d[0] * d[0] + d[1] * d[1]).sqrt();
    // Looking straight up or down, any heading is right: keep +Y as up.
    let rz = if horizontal < 1e-9 {
        0.0
    } else {
        (-d[0]).atan2(d[1])
    };
    Some([rx, 0.0, rz])
}

/// The angle equal to `a` (modulo a full turn) closest to `prev`, so a
/// keyed rotation never spins the long way round.
pub fn unwrap_angle(prev: f64, a: f64) -> f64 {
    let tau = std::f64::consts::TAU;
    a + ((prev - a) / tau).round() * tau
}

/// Distance from its centre at which a sphere of `radius` just fits the
/// frame of a camera with focal length `lens` and sensor size `sensor` (mm,
/// spanning the longer side of the image, as Blender's automatic sensor
/// fit does), for an image `aspect` = width / height.
pub fn fit_distance(radius: f64, lens: f64, sensor: f64, aspect: f64) -> f64 {
    let ratio = if aspect >= 1.0 { aspect } else { 1.0 / aspect };
    let tan_short = sensor / (2.0 * lens.max(1e-6)) / ratio.max(1e-6);
    radius / tan_short.atan().sin().max(1e-6)
}

/// Frames spread evenly from `start` to `end`, `n` of them (both ends
/// included when n > 1).
pub fn spread_frames(start: i32, end: i32, n: usize) -> Vec<i32> {
    match n {
        0 => Vec::new(),
        1 => vec![start],
        _ => (0..n)
            .map(|i| {
                let t = i as f64 / (n - 1) as f64;
                (f64::from(start) + t * (f64::from(end) - f64::from(start))).round() as i32
            })
            .collect(),
    }
}

/// True when `degrees` is a whole number of full turns (360, -720, ...),
/// within a rounding error: the end of such a sweep is its start again.
pub fn is_full_turns(degrees: f64) -> bool {
    let turns = degrees.abs() / 360.0;
    turns >= 1.0 - 1e-9 && (turns - turns.round()).abs() < 1e-9
}

/// A circle around a centre, always looking at it.
#[derive(Debug, Clone, Copy)]
pub struct Orbit {
    pub center: V3,
    /// Horizontal distance from the centre.
    pub radius: f64,
    /// Camera height (world Z).
    pub height: f64,
    /// Where the orbit starts, degrees around Z from +X.
    pub start_deg: f64,
    /// How far it turns, degrees (negative: clockwise from above).
    pub degrees: f64,
    pub frame_start: i32,
    /// Number of frames, one key each (at least 2).
    pub frames: u32,
    pub ease: Ease,
}

/// One baked camera key.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct CameraKey {
    pub frame: i32,
    pub location: V3,
    /// Euler XYZ in radians, continuous from one key to the next.
    pub rotation: V3,
}

impl Orbit {
    /// A linear sweep of whole turns: its last frame stops one step short of
    /// the first, so the animation loops without a repeated frame. Any other
    /// sweep ends exactly on its end angle.
    pub fn loops(&self) -> bool {
        is_full_turns(self.degrees) && self.ease == Ease::Linear
    }
}

/// One key per frame along the orbit. None when a frame number does not fit
/// an i32.
pub fn orbit_keys(o: &Orbit) -> Option<Vec<CameraKey>> {
    let n = o.frames.max(2);
    let steps = if o.loops() { n } else { n - 1 };
    let mut keys: Vec<CameraKey> = Vec::with_capacity(n as usize);
    for k in 0..n {
        let t = f64::from(k) / f64::from(steps);
        let a = (o.start_deg + o.degrees * ease(t, o.ease)).to_radians();
        let location = [
            o.center[0] + o.radius * a.cos(),
            o.center[1] + o.radius * a.sin(),
            o.height,
        ];
        // Seen from straight above the centre the heading follows the orbit.
        let mut rotation = look_euler(location, o.center).unwrap_or([0.0, 0.0, 0.0]);
        if o.radius < 1e-9 {
            rotation[2] = a + std::f64::consts::FRAC_PI_2;
        }
        if let Some(prev) = keys.last() {
            rotation[2] = unwrap_angle(prev.rotation[2], rotation[2]);
        }
        keys.push(CameraKey {
            frame: o.frame_start.checked_add(i32::try_from(k).ok()?)?,
            location,
            rotation,
        });
    }
    Some(keys)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::f64::consts::{FRAC_PI_2, PI};

    fn close(a: f64, b: f64) -> bool {
        (a - b).abs() < 1e-9
    }

    #[test]
    fn easing_curves_start_end_and_rise() {
        for e in [Ease::Linear, Ease::In, Ease::Out, Ease::InOut] {
            assert!(
                close(ease(0.0, e), 0.0) && close(ease(1.0, e), 1.0),
                "{e:?}"
            );
            let mut prev = 0.0;
            for i in 1..=20 {
                let v = ease(f64::from(i) / 20.0, e);
                assert!(v >= prev, "{e:?} rises");
                prev = v;
            }
        }
        assert!(close(ease(0.5, Ease::InOut), 0.5));
        assert!(ease(0.25, Ease::In) < 0.25 && ease(0.25, Ease::Out) > 0.25);
        assert!(close(ease(0.2, Ease::InOut) + ease(0.8, Ease::InOut), 1.0));
        assert!(close(ease(-1.0, Ease::Out), 0.0) && close(ease(2.0, Ease::In), 1.0));
    }

    #[test]
    fn look_rotations_match_blender_cameras() {
        // From the front (-Y) looking at the origin: pitched up to horizontal.
        let r = look_euler([0.0, -10.0, 0.0], [0.0; 3]).unwrap();
        assert!(close(r[0], FRAC_PI_2) && close(r[1], 0.0) && close(r[2], 0.0));
        // From +X: turned a quarter to the left.
        let r = look_euler([10.0, 0.0, 0.0], [0.0; 3]).unwrap();
        assert!(close(r[0], FRAC_PI_2) && close(r[2], FRAC_PI_2));
        // From above looking down: no pitch.
        let r = look_euler([0.0, 0.0, 5.0], [0.0; 3]).unwrap();
        assert!(close(r[0], 0.0) && close(r[2], 0.0));
        // 45 degrees down from the front.
        let r = look_euler([0.0, -1.0, 1.0], [0.0; 3]).unwrap();
        assert!(close(r[0], PI / 4.0));
        assert!(look_euler([1.0; 3], [1.0; 3]).is_none());
    }

    #[test]
    fn angles_unwrap_to_the_nearest_turn() {
        assert!(close(unwrap_angle(3.0, -3.0), -3.0 + 2.0 * PI));
        assert!(close(unwrap_angle(-3.0, 3.0), 3.0 - 2.0 * PI));
        assert!(close(unwrap_angle(20.0, 0.5), 0.5 + 6.0 * PI));
        assert!(close(unwrap_angle(0.1, 0.2), 0.2));
    }

    #[test]
    fn fit_distance_frames_a_sphere() {
        // 36 mm sensor, 18 mm lens: 90 degrees across the long side.
        let d = fit_distance(1.0, 18.0, 36.0, 1.0);
        assert!((d - 2f64.sqrt()).abs() < 1e-9);
        // A wide frame is limited by its shorter side: further away.
        assert!(fit_distance(1.0, 18.0, 36.0, 16.0 / 9.0) > d);
        // Portrait and landscape of the same ratio need the same distance.
        assert!(close(
            fit_distance(1.0, 50.0, 36.0, 1.5),
            fit_distance(1.0, 50.0, 36.0, 1.0 / 1.5)
        ));
    }

    #[test]
    fn frames_spread_evenly() {
        assert_eq!(spread_frames(1, 97, 3), vec![1, 49, 97]);
        assert_eq!(spread_frames(10, 10, 1), vec![10]);
        assert!(spread_frames(1, 5, 0).is_empty());
        assert_eq!(spread_frames(0, 10, 4), vec![0, 3, 7, 10]);
    }

    #[test]
    fn full_linear_orbit_bakes_one_looping_key_per_frame() {
        let o = Orbit {
            center: [1.0, 2.0, 0.5],
            radius: 10.0,
            height: 4.0,
            start_deg: -90.0,
            degrees: 360.0,
            frame_start: 1,
            frames: 48,
            ease: Ease::Linear,
        };
        assert!(o.loops());
        let keys = orbit_keys(&o).unwrap();
        assert_eq!(keys.len(), 48);
        assert_eq!((keys[0].frame, keys[47].frame), (1, 48));
        // Starts in front of the centre (-Y), a quarter later on +X.
        let p = keys[0].location;
        assert!(close(p[0], 1.0) && close(p[1], -8.0) && close(p[2], 4.0));
        let q = keys[12].location;
        assert!(close(q[0], 11.0) && close(q[1], 2.0));
        for k in &keys {
            let (dx, dy) = (k.location[0] - 1.0, k.location[1] - 2.0);
            assert!(close((dx * dx + dy * dy).sqrt(), 10.0));
            assert!(close(k.location[2], 4.0));
            // Always looking at the centre.
            let r = look_euler(k.location, o.center).unwrap();
            assert!(close(r[0], k.rotation[0]));
            let turn = (r[2] - k.rotation[2]) / (2.0 * PI);
            assert!(close(turn, turn.round()));
        }
        // Continuous heading: steps of 7.5 degrees, no jump of a full turn.
        for w in keys.windows(2) {
            assert!(close(
                w[1].rotation[2] - w[0].rotation[2],
                7.5f64.to_radians()
            ));
        }
        // The last frame stops one step short of the first: it loops.
        let last = keys[47].location;
        assert!((last[0] - p[0]).abs() > 0.5);
    }

    #[test]
    fn partial_eased_orbit_lands_on_its_end_angle() {
        let o = Orbit {
            center: [0.0; 3],
            radius: 5.0,
            height: 0.0,
            start_deg: 0.0,
            degrees: -90.0,
            frame_start: 10,
            frames: 11,
            ease: Ease::InOut,
        };
        assert!(!o.loops());
        let keys = orbit_keys(&o).unwrap();
        assert_eq!(keys.len(), 11);
        assert_eq!(keys[10].frame, 20);
        assert!(close(keys[0].location[0], 5.0) && close(keys[0].location[1], 0.0));
        // Clockwise: ends on -Y.
        assert!(close(keys[10].location[0], 0.0) && close(keys[10].location[1], -5.0));
        assert!(close(keys[5].location[0], 5.0 * (-PI / 4.0).cos()));
        // Eased: the first step is shorter than the middle one.
        let step = |i: usize| {
            let (a, b) = (keys[i].location, keys[i + 1].location);
            ((a[0] - b[0]).powi(2) + (a[1] - b[1]).powi(2)).sqrt()
        };
        assert!(step(0) < step(4) / 3.0);
    }

    #[test]
    fn only_whole_turns_loop() {
        for d in [360.0, -360.0, 720.0, 36000.0, 360.0 - 1e-7] {
            assert!(is_full_turns(d), "{d}");
        }
        for d in [90.0, 359.0, 400.0, 540.0, -1080.5, 0.0] {
            assert!(!is_full_turns(d), "{d}");
        }
        let orbit = |degrees: f64, ease: Ease| Orbit {
            center: [0.0; 3],
            radius: 5.0,
            height: 0.0,
            start_deg: 0.0,
            degrees,
            frame_start: 1,
            frames: 48,
            ease,
        };
        assert!(orbit(720.0, Ease::Linear).loops());
        assert!(
            !orbit(360.0, Ease::InOut).loops(),
            "an eased turn repeats a frame"
        );
        // 540 and 400 degrees are not loops: the last frame lands on the end angle.
        for degrees in [540.0, 400.0, -450.0] {
            let o = orbit(degrees, Ease::Linear);
            assert!(!o.loops(), "{degrees}");
            let keys = orbit_keys(&o).unwrap();
            let last = keys.last().unwrap().location;
            let end = degrees.to_radians();
            assert!(close(last[0], 5.0 * end.cos()) && close(last[1], 5.0 * end.sin()));
        }
        // A full linear turn stays one step short of the start.
        let keys = orbit_keys(&orbit(720.0, Ease::Linear)).unwrap();
        let (last, first) = (keys[47].location, keys[0].location);
        assert!((last[0] - first[0]).abs() > 0.1 || (last[1] - first[1]).abs() > 0.1);
    }

    #[test]
    fn frame_numbers_never_overflow() {
        let o = Orbit {
            center: [0.0; 3],
            radius: 1.0,
            height: 0.0,
            start_deg: 0.0,
            degrees: 90.0,
            frame_start: i32::MAX - 1,
            frames: 4,
            ease: Ease::Linear,
        };
        assert!(orbit_keys(&o).is_none());
        let fits = Orbit { frames: 2, ..o };
        assert_eq!(orbit_keys(&fits).unwrap()[1].frame, i32::MAX);
        // The span between the ends does not fit an i32 either.
        assert_eq!(
            spread_frames(-2_000_000_000, 2_000_000_000, 3),
            vec![-2_000_000_000, 0, 2_000_000_000]
        );
    }
}
