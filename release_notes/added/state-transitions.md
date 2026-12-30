gpui: Fade the colors and opacity of `hover`, `group_hover`, `active` and
`group_active` styles with `App::set_state_transitions`. They still change at
once by default, and while `App::reduce_motion` is set.
