gpui: Show `active` and `group_active` styles under a touch. A touch that
stays still for `GestureTuning::press_delay` shows as pressed until it is
released or starts a pan, and a quicker tap shows as pressed for
`GestureTuning::min_press_duration`. Before, a tap pressed and released
elements within one event, so they never showed as pressed.
