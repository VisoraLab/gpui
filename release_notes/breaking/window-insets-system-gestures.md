gpui: Add `WindowInsets::system_gestures`, the bands where the system takes a
swipe for itself, filled on Android. Code that builds a `WindowInsets` field
by field must add it, or end with `..Default::default()`.
