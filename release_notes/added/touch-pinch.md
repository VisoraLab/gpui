gpui: Two touches are now recognized as a pinch, delivered as `PinchEvent`s, if a
listener claims its start with `Window::prevent_default`.
