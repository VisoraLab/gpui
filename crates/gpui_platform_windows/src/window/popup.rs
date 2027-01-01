//! Where a [`WindowKind::AnchoredPopup`](gpui::WindowKind::AnchoredPopup) goes on the screen.

use gpui::{
    Bounds, DevicePixels, Pixels, Point, Size, point,
    popup::{PopupAnchor, PopupConstraintAdjustment, PopupGravity, PopupOptions},
    size,
};

/// How a popup takes input.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub(super) enum PopupInput {
    /// The keyboard stays with the window that was active.
    Passive,
    /// The popup is activated, and closes once another application is.
    Grabbing,
}

impl PopupInput {
    pub(super) fn new(options: &PopupOptions) -> Self {
        if options.grab {
            Self::Grabbing
        } else {
            Self::Passive
        }
    }
}

/// A side of an anchor rectangle, or the direction of a popup from it, along one axis.
#[derive(Copy, Clone, Debug, Default, PartialEq, Eq)]
enum Side {
    Start,
    #[default]
    Middle,
    End,
}

impl Side {
    fn opposite(self) -> Self {
        match self {
            Self::Start => Self::End,
            Self::Middle => Self::Middle,
            Self::End => Self::Start,
        }
    }
}

fn anchor_sides(anchor: PopupAnchor) -> Point<Side> {
    use Side::*;
    match anchor {
        PopupAnchor::Center => point(Middle, Middle),
        PopupAnchor::Top => point(Middle, Start),
        PopupAnchor::Bottom => point(Middle, End),
        PopupAnchor::Left => point(Start, Middle),
        PopupAnchor::Right => point(End, Middle),
        PopupAnchor::TopLeft => point(Start, Start),
        PopupAnchor::BottomLeft => point(Start, End),
        PopupAnchor::TopRight => point(End, Start),
        PopupAnchor::BottomRight => point(End, End),
    }
}

fn gravity_sides(gravity: PopupGravity) -> Point<Side> {
    use Side::*;
    match gravity {
        PopupGravity::Center => point(Middle, Middle),
        PopupGravity::Top => point(Middle, Start),
        PopupGravity::Bottom => point(Middle, End),
        PopupGravity::Left => point(Start, Middle),
        PopupGravity::Right => point(End, Middle),
        PopupGravity::TopLeft => point(Start, Start),
        PopupGravity::BottomLeft => point(Start, End),
        PopupGravity::TopRight => point(End, Start),
        PopupGravity::BottomRight => point(End, End),
    }
}

/// What an axis may do for the popup to stay within its area.
#[derive(Copy, Clone)]
struct Adjustment {
    flip: bool,
    slide: bool,
    resize: bool,
}

/// One axis of a placement, in device pixels. Ranges are a start and an end.
struct Axis {
    anchor_rect: (i32, i32),
    anchor: Side,
    gravity: Side,
    offset: i32,
    length: i32,
    area: (i32, i32),
    adjustment: Adjustment,
}

impl Axis {
    fn start(&self, anchor: Side, gravity: Side, offset: i32) -> i32 {
        let (start, end) = self.anchor_rect;
        let anchor = match anchor {
            Side::Start => start,
            Side::Middle => start + (end - start) / 2,
            Side::End => end,
        };
        let start = match gravity {
            Side::Start => anchor - self.length,
            Side::Middle => anchor - self.length / 2,
            Side::End => anchor,
        };
        start + offset
    }

    fn fits(&self, start: i32) -> bool {
        start >= self.area.0 && start + self.length <= self.area.1
    }

    /// Flips, then slides, then resizes, each only if the previous ones were not enough, as
    /// `xdg_positioner` does on Wayland.
    fn place(&self) -> (i32, i32) {
        let mut start = self.start(self.anchor, self.gravity, self.offset);
        if self.fits(start) {
            return (start, start + self.length);
        }
        if self.adjustment.flip {
            let flipped = self.start(
                self.anchor.opposite(),
                self.gravity.opposite(),
                -self.offset,
            );
            if self.fits(flipped) {
                return (flipped, flipped + self.length);
            }
        }
        if self.adjustment.slide {
            // The start stays visible when there is no room for everything.
            start = start.min(self.area.1 - self.length).max(self.area.0);
        }
        let mut end = start + self.length;
        if self.adjustment.resize {
            let (first, last) = (start.max(self.area.0), end.min(self.area.1));
            // Resizing can't help a popup that is entirely outside.
            if first < last {
                (start, end) = (first, last);
            }
        }
        (start, end)
    }
}

/// Returns the bounds on the screen of a popup of `popup_size`, whose anchor rectangle is at
/// `anchor_rect` on the screen, so that it stays within `area`.
pub(super) fn place(
    options: &PopupOptions,
    anchor_rect: Bounds<DevicePixels>,
    popup_size: Size<Pixels>,
    scale_factor: f32,
    area: Bounds<DevicePixels>,
) -> Bounds<DevicePixels> {
    let scaled = |length: Pixels| (length.as_f32() * scale_factor).round() as i32;
    // Never smaller than requested, which could cut its content.
    let covering = |length: Pixels| ((length.as_f32() * scale_factor).ceil() as i32).max(1);
    let anchor = anchor_sides(options.anchor);
    let gravity = gravity_sides(options.gravity);
    let adjustment = options.constraint_adjustment;
    let (left, right) = Axis {
        anchor_rect: (anchor_rect.left().0, anchor_rect.right().0),
        anchor: anchor.x,
        gravity: gravity.x,
        offset: scaled(options.offset.x),
        length: covering(popup_size.width),
        area: (area.left().0, area.right().0),
        adjustment: Adjustment {
            flip: adjustment.contains(PopupConstraintAdjustment::FLIP_X),
            slide: adjustment.contains(PopupConstraintAdjustment::SLIDE_X),
            resize: adjustment.contains(PopupConstraintAdjustment::RESIZE_X),
        },
    }
    .place();
    let (top, bottom) = Axis {
        anchor_rect: (anchor_rect.top().0, anchor_rect.bottom().0),
        anchor: anchor.y,
        gravity: gravity.y,
        offset: scaled(options.offset.y),
        length: covering(popup_size.height),
        area: (area.top().0, area.bottom().0),
        adjustment: Adjustment {
            flip: adjustment.contains(PopupConstraintAdjustment::FLIP_Y),
            slide: adjustment.contains(PopupConstraintAdjustment::SLIDE_Y),
            resize: adjustment.contains(PopupConstraintAdjustment::RESIZE_Y),
        },
    }
    .place();
    Bounds {
        origin: point(DevicePixels(left), DevicePixels(top)),
        size: size(DevicePixels(right - left), DevicePixels(bottom - top)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const NOTHING: Adjustment = Adjustment {
        flip: false,
        slide: false,
        resize: false,
    };

    /// A popup of 100 after an anchor of 20, in an area from -500 to 0: a monitor on the left
    /// of the main one.
    fn after(anchor_start: i32, adjustment: Adjustment) -> Axis {
        Axis {
            anchor_rect: (anchor_start, anchor_start + 20),
            anchor: Side::End,
            gravity: Side::End,
            offset: 5,
            length: 100,
            area: (-500, 0),
            adjustment,
        }
    }

    #[test]
    fn stays_as_requested_while_it_fits() {
        let all = Adjustment {
            flip: true,
            slide: true,
            resize: true,
        };
        assert_eq!(after(-400, all).place(), (-375, -275));
        assert_eq!(after(-50, NOTHING).place(), (-25, 75));
    }

    #[test]
    fn flips_with_its_offset_before_it_slides() {
        let adjustment = Adjustment {
            flip: true,
            slide: true,
            resize: false,
        };
        assert_eq!(after(-50, adjustment).place(), (-155, -55));
        // No room on the other side either.
        let narrow = Axis {
            area: (-100, 0),
            ..after(-50, adjustment)
        };
        assert_eq!(narrow.place(), (-100, 0));
    }

    #[test]
    fn keeps_its_start_when_the_area_is_too_small() {
        let adjustment = Adjustment {
            flip: false,
            slide: true,
            resize: false,
        };
        let small = Axis {
            area: (-60, 0),
            ..after(-50, adjustment)
        };
        assert_eq!(small.place(), (-60, 40));
        let resized = Axis {
            adjustment: Adjustment {
                resize: true,
                ..adjustment
            },
            ..small
        };
        assert_eq!(resized.place(), (-60, 0));
    }
}
