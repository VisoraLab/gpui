gpui: `GestureTuning` has two new fields, `press_delay` and
`min_press_duration`, for touch press feedback. Platforms that build a
`GestureTuning` field by field should set them, or start from
`..GestureTuning::default()`.
