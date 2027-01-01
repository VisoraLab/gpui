gpui: On Windows, `Window::paint_surface` and `surface()` now paint NV12 and P010
video frames in Direct3D 11 textures shared by another device (`D3d11Frame`), such as
those of a D3D11VA decoder, without copying them. Check each frame with
`Window::prepare_surface`, and use an image when it returns `false`.
