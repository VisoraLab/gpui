// Draws a triangle that covers the whole target, and gives each pixel where to sample
// the hardware buffer. See hardware_buffer.rs for how to build the SPIR-V.
#version 450

layout(push_constant) uniform Crop {
    // The part of the buffer to show, from its top left corner: it can be larger
    // than the picture.
    vec2 scale;
} crop;

layout(location = 0) out vec2 position;

void main() {
    vec2 corner = vec2((gl_VertexIndex << 1) & 2, gl_VertexIndex & 2);
    position = corner * crop.scale;
    gl_Position = vec4(corner * 2.0 - 1.0, 0.0, 1.0);
}
