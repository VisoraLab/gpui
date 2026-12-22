//! Conversion from Android input events to GPUI input events.

use android_activity::input::{MotionAction, MotionEvent, Pointer};
use gpui::{Instant, Point, TouchEvent, TouchId, TouchPhase, px};
use std::time::Duration;

/// Converts a motion event into the touch events it carries, in logical pixels.
///
/// A move also carries the samples that Android batched since the previous event, which come
/// first, so that GPUI estimates release velocity from when each was sampled.
pub(crate) fn touches(event: &MotionEvent<'_>, scale_factor: f32) -> Vec<TouchEvent> {
    let action_index = event.pointer_index();
    let phase_of = |index: usize| match event.action() {
        MotionAction::Down | MotionAction::PointerDown => {
            (index == action_index).then_some(TouchPhase::Started)
        }
        MotionAction::Up | MotionAction::PointerUp => {
            (index == action_index).then_some(TouchPhase::Ended)
        }
        MotionAction::Move => Some(TouchPhase::Moved),
        MotionAction::Cancel => Some(TouchPhase::Cancelled),
        _ => None,
    };
    let clock = MonotonicClock::now();
    let mut touches = Vec::new();
    for pointer in event.pointers() {
        let Some(phase) = phase_of(pointer.pointer_index()) else {
            continue;
        };
        let id = TouchId(pointer.pointer_id() as u64);
        if phase == TouchPhase::Moved {
            for sample in pointer.history() {
                touches.push(TouchEvent {
                    id,
                    phase,
                    position: position(sample.axis_value(X), sample.axis_value(Y), scale_factor),
                    predicted_position: None,
                    force: None,
                    timestamp: clock.instant_of(sample.event_time()),
                });
            }
        }
        touches.push(TouchEvent {
            id,
            phase,
            position: position(pointer.x(), pointer.y(), scale_factor),
            predicted_position: None,
            force: force(&pointer),
            timestamp: clock.instant_of(event.event_time()),
        });
    }
    touches
}

const X: android_activity::input::Axis = android_activity::input::Axis::X;
const Y: android_activity::input::Axis = android_activity::input::Axis::Y;

fn position(x: f32, y: f32, scale_factor: f32) -> Point<gpui::Pixels> {
    Point::new(px(x / scale_factor), px(y / scale_factor))
}

/// The pressure of a touch, which Android normalizes to 1 for a normal press but may exceed.
fn force(pointer: &Pointer<'_>) -> Option<f32> {
    let pressure = pointer.pressure();
    (pressure > 0.).then(|| pressure.clamp(0., 1.))
}

/// The time base of Android's input events, `System.nanoTime()`: `CLOCK_MONOTONIC`, which
/// [`Instant`] also reads on Android, but whose raw value it doesn't expose.
struct MonotonicClock {
    nanos: i64,
    instant: Instant,
}

impl MonotonicClock {
    fn now() -> Self {
        let mut time = libc::timespec {
            tv_sec: 0,
            tv_nsec: 0,
        };
        // SAFETY: `time` is a valid timespec to write to, and CLOCK_MONOTONIC always exists.
        unsafe { libc::clock_gettime(libc::CLOCK_MONOTONIC, &mut time) };
        #[allow(
            clippy::useless_conversion,
            reason = "`time_t` and `c_long` are 32 bits on 32-bit ARM, 64 bits elsewhere"
        )]
        let nanos = i64::from(time.tv_sec) * 1_000_000_000 + i64::from(time.tv_nsec);
        Self {
            nanos,
            instant: Instant::now(),
        }
    }

    /// Converts a time of this clock by its age, as [`TouchEvent::timestamp`] asks.
    fn instant_of(&self, nanos: i64) -> Option<Instant> {
        let age = Duration::from_nanos(self.nanos.saturating_sub(nanos).max(0) as u64);
        self.instant.checked_sub(age)
    }
}
