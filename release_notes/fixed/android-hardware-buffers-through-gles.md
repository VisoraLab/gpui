gpui_renderer_wgpu: On Android, draw hardware buffers that the Vulkan driver cannot sample, such as 10-bit video from Qualcomm decoders on an Adreno 630, by copying them through OpenGL ES.
