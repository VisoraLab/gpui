gpui: Keep a touch pan from flinging by calling `Window::prevent_default` on its
`TouchPhase::Ended` scroll event, for a pan that a listener took for itself, such as
a drawer that follows the finger. The next touch can then be a tap.
