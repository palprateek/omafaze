//! Offline enrollment decisions and isolated gallery for original-scanner parity.

mod gallery;

pub use gallery::{Appearance, Gallery, GalleryError};
use omafaze_original_scorer::{Camera, Embedding};
use serde::{Deserialize, Serialize};
use std::f64::consts::PI;
use std::time::Duration;

pub const SEGMENTS: usize = 24;
pub const LIMIT: Duration = Duration::from_secs(45);
const EYE_GRACE: Duration = Duration::from_secs(8);
const STEADY_FOR: Duration = Duration::from_millis(500);
const CENTER_WAIT_MAX: Duration = Duration::from_secs(3);
const STEADY_WITHIN: f32 = 0.04;
const CENTER_SAMPLES: usize = 5;
pub(crate) const FRONTAL_MAX: usize = 8;

#[derive(Clone, Copy, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Pose {
    pub yaw: f32,
    pub pitch: f32,
}

impl Pose {
    fn is_finite(self) -> bool {
        self.yaw.is_finite() && self.pitch.is_finite()
    }
}

#[derive(Clone, Copy, Debug)]
pub struct EyeReading {
    /// The original model's less-open eye measurement.
    pub openness: f32,
    pub gaze: Pose,
}

#[derive(Clone, Copy, Debug)]
pub struct Face {
    pub in_view: bool,
    pub width: f32,
    pub confidence: f32,
    pub pose: Pose,
}

#[derive(Clone, Copy, Debug)]
pub struct Observation {
    pub face: Option<Face>,
    pub count: usize,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Hint {
    NoFace,
    OnlyOne,
    MoveToMiddle,
    Closer,
    HoldStill,
    OpenEyes,
    Straight,
    Circle,
    TooFar,
    KeepGoing,
}

impl Hint {
    pub fn text(self) -> &'static str {
        match self {
            Self::NoFace => "Position your face in front of the camera",
            Self::OnlyOne => "Only one face, please",
            Self::MoveToMiddle => "Move into the middle of the view",
            Self::Closer => "Move a little closer",
            Self::HoldStill => "Hold still",
            Self::OpenEyes => "Open your eyes and look at the screen",
            Self::Straight => "Look straight at the screen",
            Self::Circle => "Slowly move your head in a circle",
            Self::TooFar => "Not so far",
            Self::KeepGoing => "Keep going",
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Progress {
    pub face: bool,
    pub hint: Hint,
    pub filled: [bool; SEGMENTS],
    pub frontal: usize,
    pub ready: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum EnrollmentError {
    Cancelled,
    UnclearFace,
    NotEnoughMovement,
    NotFinished,
    InvalidObservation,
    InvalidSample,
}

impl EnrollmentError {
    pub fn text(self) -> &'static str {
        match self {
            Self::Cancelled => "cancelled",
            Self::UnclearFace => "could not see your face clearly, try again in better position",
            Self::NotEnoughMovement => "not enough head movement captured, try again",
            Self::NotFinished => "enrollment is still in progress",
            Self::InvalidObservation => "invalid enrollment observation",
            Self::InvalidSample => "invalid enrollment sample",
        }
    }
}

/// Eye measurements and embeddings are only requested when the original
/// enrollment would measure them, so future frame readers can compute lazily.
pub struct Enrollment {
    camera: Camera,
    min_width: u32,
    measure_eyes: bool,
    last_elapsed: Duration,
    eyes_since: Option<Duration>,
    center_samples: Vec<(Duration, Pose)>,
    center: Option<Pose>,
    gaze: Vec<Pose>,
    frontal: Vec<Embedding>,
    angled: [Option<Embedding>; SEGMENTS],
}

impl Enrollment {
    pub fn new(camera: Camera, min_width: u32, measure_eyes: bool) -> Self {
        Self {
            camera,
            min_width,
            measure_eyes,
            last_elapsed: Duration::ZERO,
            eyes_since: None,
            center_samples: Vec::new(),
            center: None,
            gaze: Vec::new(),
            frontal: Vec::new(),
            angled: [None; SEGMENTS],
        }
    }

    /// `elapsed` is the time the capture iteration started. Past the
    /// deadline or early completion, do not request another sample.
    pub fn observe(
        &mut self,
        elapsed: Duration,
        observation: Observation,
        eyes: impl FnOnce() -> Option<EyeReading>,
        embed: impl FnOnce() -> Option<Embedding>,
    ) -> Result<Option<Progress>, EnrollmentError> {
        if elapsed < self.last_elapsed {
            return Err(EnrollmentError::InvalidObservation);
        }
        self.last_elapsed = elapsed;
        if elapsed >= LIMIT || self.ready() {
            return Ok(None);
        }
        let hint = match observation.face {
            None => Hint::NoFace,
            Some(_) if observation.count > 1 => Hint::OnlyOne,
            Some(f) if !f.in_view => Hint::MoveToMiddle,
            Some(f) if !f.width.is_finite() || !f.confidence.is_finite() => {
                return Err(EnrollmentError::InvalidObservation);
            }
            Some(f) if f.width < self.min_width.saturating_add(15) as f32 => Hint::Closer,
            Some(f) if f.confidence < 0.88 => Hint::HoldStill,
            Some(f) if !f.pose.is_finite() => return Err(EnrollmentError::InvalidObservation),
            Some(f) => self.measure(elapsed, f.pose, eyes, embed)?,
        };
        Ok(Some(Progress {
            face: observation.face.is_some(),
            hint,
            filled: self.angled.each_ref().map(Option::is_some),
            frontal: self.frontal.len(),
            ready: self.ready(),
        }))
    }

    fn measure(
        &mut self,
        elapsed: Duration,
        pose: Pose,
        eyes: impl FnOnce() -> Option<EyeReading>,
        embed: impl FnOnce() -> Option<Embedding>,
    ) -> Result<Hint, EnrollmentError> {
        let Some(center) = self.center else {
            if !self.eyes_ready(elapsed, eyes) {
                return Ok(Hint::OpenEyes);
            }
            if self.frontal.len() < CENTER_SAMPLES {
                self.frontal.push(sample(embed)?);
            }
            self.take_center(elapsed, pose)?;
            return Ok(Hint::Straight);
        };

        let (yaw, pitch) = head_turn(pose, center);
        let mag = yaw.hypot(pitch);
        if mag < 0.07 {
            if self.frontal.len() < FRONTAL_MAX && self.eyes_ready(elapsed, eyes) {
                self.frontal.push(sample(embed)?);
            }
            return Ok(Hint::Circle);
        }
        if mag > 0.75 {
            return Ok(Hint::TooFar);
        }
        if mag > 0.12 {
            let index = segment_of(yaw, pitch);
            if self.angled[index].is_none() {
                self.angled[index] = Some(sample(embed)?);
            }
        }
        Ok(Hint::KeepGoing)
    }

    /// Wait until straight-ahead poses hold steady for 0.5 s within 0.04; if
    /// the head keeps moving past 3 s, fall back to the median pose so
    /// enrollment always proceeds.
    fn take_center(&mut self, elapsed: Duration, pose: Pose) -> Result<(), EnrollmentError> {
        self.center_samples.push((elapsed, pose));
        let mut from = self.center_samples.len();
        while from > 0
            && elapsed.saturating_sub(self.center_samples[from - 1].0) < STEADY_FOR
        {
            from -= 1;
        }
        if from > 0 {
            from -= 1; // newest sample at least STEADY_FOR old opens the window
            let window = &self.center_samples[from..];
            let scale = 1.0 / window.len() as f32;
            let mean = Pose {
                yaw: window.iter().map(|(_, p)| p.yaw).sum::<f32>() * scale,
                pitch: window.iter().map(|(_, p)| p.pitch).sum::<f32>() * scale,
            };
            if !mean.is_finite() {
                return Err(EnrollmentError::InvalidObservation);
            }
            let spread = window
                .iter()
                .map(|(_, p)| {
                    let (dx, dy) = head_turn(*p, mean);
                    dx.hypot(dy)
                })
                .fold(0.0f32, f32::max);
            if spread <= STEADY_WITHIN {
                self.center = Some(mean);
                return Ok(());
            }
        }
        let first = self.center_samples[0].0;
        if elapsed.saturating_sub(first) >= CENTER_WAIT_MAX {
            let center = Pose {
                yaw: median(self.center_samples.iter().map(|(_, p)| p.yaw).collect()),
                pitch: median(self.center_samples.iter().map(|(_, p)| p.pitch).collect()),
            };
            if !center.is_finite() {
                return Err(EnrollmentError::InvalidObservation);
            }
            self.center = Some(center);
        }
        Ok(())
    }

    fn eyes_ready(&mut self, elapsed: Duration, read: impl FnOnce() -> Option<EyeReading>) -> bool {
        if !self.measure_eyes {
            return true;
        }
        let since = *self.eyes_since.get_or_insert(elapsed);
        let floor = if self.camera == Camera::Ir {
            0.22
        } else {
            0.18
        };
        if let Some(reading) = read()
            && reading.openness.is_finite()
            && reading.openness >= floor
            && reading.gaze.is_finite()
        {
            self.gaze.push(reading.gaze);
            return true;
        }
        elapsed - since > EYE_GRACE
    }

    fn angled_count(&self) -> usize {
        self.angled.iter().flatten().count()
    }

    fn ready(&self) -> bool {
        self.frontal.len() >= 6 && self.angled_count() >= SEGMENTS * 3 / 4
    }

    pub fn finish(self, elapsed: Duration, cancelled: bool) -> Result<Capture, EnrollmentError> {
        if cancelled {
            return Err(EnrollmentError::Cancelled);
        }
        if elapsed < self.last_elapsed {
            return Err(EnrollmentError::InvalidObservation);
        }
        if elapsed < LIMIT && !self.ready() {
            return Err(EnrollmentError::NotFinished);
        }
        if self.frontal.len() < 4 {
            return Err(EnrollmentError::UnclearFace);
        }
        if self.angled_count() < SEGMENTS / 2 {
            return Err(EnrollmentError::NotEnoughMovement);
        }
        let center = self.center.ok_or(EnrollmentError::UnclearFace)?;
        let gaze = (self.gaze.len() >= 3).then(|| Pose {
            yaw: median(self.gaze.iter().map(|pose| pose.yaw).collect()),
            pitch: median(self.gaze.iter().map(|pose| pose.pitch).collect()),
        });
        Ok(Capture {
            camera: self.camera,
            center,
            gaze,
            samples: self
                .frontal
                .into_iter()
                .chain(self.angled.into_iter().flatten())
                .collect(),
        })
    }
}

/// A successful capture may be appended to the isolated gallery.
pub struct Capture {
    pub(crate) camera: Camera,
    pub(crate) center: Pose,
    pub(crate) gaze: Option<Pose>,
    pub(crate) samples: Vec<Embedding>,
}

fn sample(embed: impl FnOnce() -> Option<Embedding>) -> Result<Embedding, EnrollmentError> {
    embed()
        .filter(gallery::valid_sample)
        .ok_or(EnrollmentError::InvalidSample)
}

fn median(mut values: Vec<f32>) -> f32 {
    // Called only with at least three readings. The original uses upper median.
    let mid = values.len() / 2;
    let (_, value, _) = values.select_nth_unstable_by(mid, f32::total_cmp);
    *value
}

/// Pitch moves less than yaw for the same head turn; looking up while keeping
/// eyes on a screen below the camera moves it less again, so upward pitch gets
/// an extra 1.5x boost (matches omaFace v1.3.0 `6a00efc`).
fn head_turn(pose: Pose, center: Pose) -> (f32, f32) {
    let dx = pose.yaw - center.yaw;
    let mut dy = pose.pitch - center.pitch;
    dy *= if dy < 0.0 { 1.6 * 1.5 } else { 1.6 };
    (dx, dy)
}

fn segment_of(yaw: f32, pitch: f32) -> usize {
    let angle = f64::from((-yaw).atan2(-pitch));
    // Use signed modulo. Float atan2 may round -pi slightly below
    // double PI, which puts the first intermediate index at -1.
    (((angle + PI) / (2.0 * PI) * SEGMENTS as f64).floor() as i32 + (SEGMENTS / 2) as i32)
        .rem_euclid(SEGMENTS as i32) as usize
}

#[cfg(test)]
mod tests {
    use super::*;

    fn face_at(yaw: f32, pitch: f32) -> Observation {
        Observation {
            face: Some(Face {
                in_view: true,
                width: 120.0,
                confidence: 0.95,
                pose: Pose { yaw, pitch },
            }),
            count: 1,
        }
    }

    fn unit_sample() -> Option<Embedding> {
        let mut e = [0.0f32; 128];
        e[0] = 1.0;
        Some(e)
    }

    #[test]
    fn upward_tilt_counts_more_than_downward_tilt() {
        let mut e = Enrollment::new(Camera::Rgb, 70, false);
        for i in 0..9 {
            e.observe(Duration::from_millis(i * 70), face_at(0.0, 0.5), || None, unit_sample)
                .unwrap();
        }
        assert!(e.center.is_some());
        let p = e
            .observe(Duration::from_millis(700), face_at(0.0, 0.44), || None, unit_sample)
            .unwrap()
            .unwrap();
        assert_eq!(p.filled.iter().filter(|&&f| f).count(), 1);
        assert!(p.filled[0], "upward tilt should fill top segment");
        let p = e
            .observe(Duration::from_millis(800), face_at(0.0, 0.56), || None, unit_sample)
            .unwrap()
            .unwrap();
        assert_eq!(
            p.filled.iter().filter(|&&f| f).count(),
            1,
            "same downward tilt stays under threshold"
        );
        let (dx, dy) = head_turn(Pose { yaw: -0.3, pitch: 0.5 }, Pose { yaw: 0.0, pitch: 0.5 });
        assert_eq!(segment_of(dx, dy), 6);
    }

    #[test]
    fn center_waits_for_steady_pose_then_falls_back_to_median() {
        let mut moving = Enrollment::new(Camera::Ir, 70, false);
        let mut t = 0u64;
        while t < 1000 {
            let yaw = 0.3 - 0.3 * (t as f32 / 1000.0);
            moving
                .observe(Duration::from_millis(t), face_at(yaw, 0.5), || None, unit_sample)
                .unwrap();
            t += 70;
        }
        assert!(moving.center.is_none(), "no center while moving");
        while t < 2000 {
            moving
                .observe(Duration::from_millis(t), face_at(0.05, 0.5), || None, unit_sample)
                .unwrap();
            t += 70;
        }
        let center = moving.center.expect("center locks once steady");
        assert!((center.yaw - 0.05).abs() < 0.01);
        assert!((center.pitch - 0.5).abs() < 1e-4);

        let mut wobble = Enrollment::new(Camera::Ir, 70, false);
        let offsets = [-0.05f32, 0.0, 0.05];
        let mut idx = 0usize;
        let mut wt = 0u64;
        while wt < 2900 {
            wobble
                .observe(
                    Duration::from_millis(wt),
                    face_at(offsets[idx % 3], 0.5),
                    || None,
                    unit_sample,
                )
                .unwrap();
            idx += 1;
            wt += 70;
        }
        assert!(wobble.center.is_none(), "wobbling head waits");
        while wt < 3200 {
            wobble
                .observe(
                    Duration::from_millis(wt),
                    face_at(offsets[idx % 3], 0.5),
                    || None,
                    unit_sample,
                )
                .unwrap();
            idx += 1;
            wt += 70;
        }
        let wc = wobble.center.expect("median fallback after 3s");
        assert!(wc.yaw.abs() < 1e-4);
    }
}
