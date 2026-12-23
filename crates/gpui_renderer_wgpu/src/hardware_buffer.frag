// Splits a hardware buffer into a luma and a chroma texture, both at full size.
// See hardware_buffer.rs for how to build the SPIR-V.
#version 450

// Its conversion keeps the values as they are (`RGB_IDENTITY`): red is Cr, green Y
// and blue Cb. The surface shader applies the color matrix.
layout(set = 0, binding = 0) uniform sampler2D picture;

layout(location = 0) in vec2 position;

layout(location = 0) out float luma;
layout(location = 1) out vec2 chroma;

void main() {
    vec3 sampled = texture(picture, position).rgb;
    luma = sampled.g;
    chroma = sampled.br;
}
