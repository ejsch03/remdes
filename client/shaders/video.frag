#version 460 core

// INPUTS
layout(location = 0) in vec2 TexCoord;

// OUTPUTS
layout(location = 0) out vec4 FragColor;

// UNIFORMS
// The picture's planes, uploaded as decoded. Y is in the first channel of its plane; U
// and V each come from one channel of theirs.
layout(binding = 0) uniform sampler2D uPlaneY;
layout(binding = 1) uniform sampler2D uPlaneU;
layout(binding = 2) uniform sampler2D uPlaneV;

layout(std140, binding = 3) uniform Conversion {
    mat4 uYuvToRgb; // (Y, U, V, 1) -> RGB, range expansion included
    vec4 uPickU;    // one-hot selection of the channel holding U
    vec4 uPickV;
    vec4 uChroma;   // where U and V are sampled: TexCoord * xy + zw
};

layout(std140, binding = 4) uniform Scale {
    vec2 uSize;  // the picture's, in texels
    vec2 uReach; // how many times as far as usual the filter reaches
    int uTaps;   // how many texels it takes in per axis; none: each pixel is one texel
};

// Catmull-Rom, at two texels next to each other.
vec2 weights(float center, float texel, float reach) {
    vec2 t = abs(vec2(center - texel, center - texel - 1.0)) / reach;
    vec2 near = (1.5 * t - 2.5) * t * t + 1.0;
    vec2 far = ((2.5 - 0.5 * t) * t - 4.0) * t + 2.0;
    return mix(mix(near, far, step(1.0, t)), vec2(0.0), step(2.0, t));
}

// The luma, scaled: a weighted sum of the texels around. The GPU's own (bilinear) scaling
// would blur text. Shrinking takes in more texels, so that no detail is skipped.
float scaled(int taps) {
    vec2 center = TexCoord * uSize - 0.5;
    vec2 first = floor(center) + 1.0 - float(taps / 2);
    vec2 across[8];
    vec2 total = vec2(0.0);
    for (int i = 0; i < taps; i += 2) {
        across[i / 2] = weights(center.x, first.x + float(i), uReach.x);
        total.x += across[i / 2].x + across[i / 2].y;
    }
    float sum = 0.0;
    for (int j = 0; j < taps; j += 2) {
        float y = first.y + float(j);
        vec2 down = weights(center.y, y, uReach.y);
        total.y += down.x + down.y;
        for (int i = 0; i < taps; i += 2) {
            // Counterclockwise from the bottom left.
            vec4 quad = textureGather(uPlaneY, (vec2(first.x + float(i), y) + 1.0) / uSize);
            sum += dot(quad, across[i / 2].xyyx * down.yyxx);
        }
    }
    return sum / (total.x * total.y);
}

float luma() {
    if (uTaps == 0) {
        return texture(uPlaneY, TexCoord).r;
    }
    // Constants let the compiler unroll the loops.
    if (uTaps == 4) {
        return scaled(4);
    }
    if (uTaps == 6) {
        return scaled(6);
    }
    if (uTaps == 8) {
        return scaled(8);
    }
    return scaled(uTaps);
}

void main() {
    vec2 chroma = TexCoord * uChroma.xy + uChroma.zw;
    vec4 yuv = vec4(
        luma(),
        dot(texture(uPlaneU, chroma), uPickU),
        dot(texture(uPlaneV, chroma), uPickV),
        1.0);
    FragColor = vec4(clamp((uYuvToRgb * yuv).rgb, 0.0, 1.0), 1.0);
}
