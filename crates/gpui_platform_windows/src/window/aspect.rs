use gpui::{DevicePixels, Size};
use windows::Win32::{
    Foundation::RECT,
    UI::WindowsAndMessaging::{
        WMSZ_BOTTOM, WMSZ_BOTTOMLEFT, WMSZ_LEFT, WMSZ_RIGHT, WMSZ_TOP, WMSZ_TOPLEFT, WMSZ_TOPRIGHT,
    },
};

/// Gives to the window rect of a `WM_SIZING`, dragged by `edge` (`WMSZ_*`), the size whose client
/// area is `ratio` times as wide as it is high. The side or the corner opposite to `edge` stays in
/// place. `borders` are what the window rect adds to the client area, at least as large as `min`.
pub(super) fn keep_ratio(
    rect: RECT,
    edge: u32,
    ratio: f32,
    borders: Size<DevicePixels>,
    min: Size<DevicePixels>,
) -> RECT {
    let width = (rect.right - rect.left - borders.width.0) as f32;
    let height = (rect.bottom - rect.top - borders.height.0) as f32;
    let wanted = match edge {
        WMSZ_LEFT | WMSZ_RIGHT => width,
        WMSZ_TOP | WMSZ_BOTTOM => height * ratio,
        // A corner follows the mouse in the direction where it went the furthest.
        _ => width.max(height * ratio),
    };
    let width = wanted
        .max(min.width.0 as f32)
        .max(min.height.0 as f32 * ratio);
    let outer_width = width.round() as i32 + borders.width.0;
    let outer_height = (width / ratio).round() as i32 + borders.height.0;

    let mut kept = rect;
    if matches!(edge, WMSZ_LEFT | WMSZ_TOPLEFT | WMSZ_BOTTOMLEFT) {
        kept.left = rect.right - outer_width;
    } else {
        kept.right = rect.left + outer_width;
    }
    if matches!(edge, WMSZ_TOP | WMSZ_TOPLEFT | WMSZ_TOPRIGHT) {
        kept.top = rect.bottom - outer_height;
    } else {
        kept.bottom = rect.top + outer_height;
    }
    kept
}

#[cfg(test)]
mod tests {
    use super::*;
    use gpui::size;
    use windows::Win32::UI::WindowsAndMessaging::WMSZ_BOTTOMRIGHT;

    fn resized(
        edge: u32,
        (left, top, right, bottom): (i32, i32, i32, i32),
    ) -> (i32, i32, i32, i32) {
        let rect = RECT {
            left,
            top,
            right,
            bottom,
        };
        let borders = size(DevicePixels(16), DevicePixels(9));
        let min = size(DevicePixels(200), DevicePixels(112));
        let kept = keep_ratio(rect, edge, 2.0, borders, min);
        (kept.left, kept.top, kept.right, kept.bottom)
    }

    #[test]
    fn a_side_sets_the_other_dimension() {
        let rect = (100, 100, 516, 409); // a client area of 400 by 300
        assert_eq!(resized(WMSZ_LEFT, rect), (100, 100, 516, 309));
        assert_eq!(resized(WMSZ_RIGHT, rect), (100, 100, 516, 309));
        assert_eq!(resized(WMSZ_TOP, rect), (100, 100, 716, 409));
        assert_eq!(resized(WMSZ_BOTTOM, rect), (100, 100, 716, 409));
    }

    #[test]
    fn the_corner_opposite_to_the_dragged_one_stays() {
        let rect = (100, 100, 516, 409); // as wide as 600 for its height
        assert_eq!(resized(WMSZ_BOTTOMRIGHT, rect), (100, 100, 716, 409));
        assert_eq!(resized(WMSZ_TOPRIGHT, rect), (100, 100, 716, 409));
        assert_eq!(resized(WMSZ_BOTTOMLEFT, rect), (-100, 100, 516, 409));
        assert_eq!(resized(WMSZ_TOPLEFT, rect), (-100, 100, 516, 409));
        let wide = (100, 100, 916, 209); // 800 by 100
        assert_eq!(resized(WMSZ_TOPLEFT, wide), (100, -200, 916, 209));
    }

    #[test]
    fn both_dimensions_stay_above_the_smallest_size() {
        // 200 wide would be 100 high: 112 is the limit.
        let rect = (0, 0, 216, 121);
        assert_eq!(resized(WMSZ_RIGHT, rect), (0, 0, 240, 121));
        assert_eq!(resized(WMSZ_BOTTOMRIGHT, rect), (0, 0, 240, 121));
    }
}
