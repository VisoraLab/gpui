gpui_platform_android: Show a hardware buffer painted with `Window::paint_surface` on a
layer of Android's compositor, beneath the window, instead of converting it on the GPU, when
`HardwareBufferFrame::data_space` says how to read its colors. The compositor can then put
video on one of the display's overlay planes. The window erases the frame's place, so the
activity's surface must be translucent (`PixelFormat.TRANSLUCENT`) for the layer to show
through.
`Window::present_surface_frame` replaces the frame on that layer without drawing the window
again, for the next frame of a video when nothing else changes.
