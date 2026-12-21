gpui: On Linux and FreeBSD, `Window::paint_surface` and `surface()` now paint
NV12 and P010 video frames shared as dma-bufs (`DmaBufFrame`), such as those of a
VAAPI decoder, without copying them. This needs Vulkan: check each frame with
`Window::prepare_surface`, and use an image when it returns `false`.
