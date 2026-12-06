#version 330 core

// Scales a picture along one axis: each pixel is a weighted sum of the texels around it
// (Catmull-Rom). The smaller the picture gets, the more of them, so no detail is skipped.

// OUTPUTS
out vec4 FragColor;

// UNIFORMS
uniform sampler2D uPicture;
uniform int uAxis;    // 0: across, 1: down
uniform float uStep;  // texels per pixel, 1 or more
uniform int uTaps;    // how many texels are taken in

float weight(float distance) {
    float t = abs(distance);
    if (t < 1.0) {
        return (1.5 * t - 2.5) * t * t + 1.0;
    }
    if (t < 2.0) {
        return ((2.5 - 0.5 * t) * t - 4.0) * t + 2.0;
    }
    return 0.0;
}

void main() {
    ivec2 pixel = ivec2(gl_FragCoord.xy);
    int along = pixel[uAxis];
    int last = textureSize(uPicture, 0)[uAxis] - 1;
    float center = (float(along) + 0.5) * uStep - 0.5;
    int first = int(floor(center)) + 1 - uTaps / 2;
    vec4 sum = vec4(0.0);
    for (int texel = first; texel < first + uTaps; texel++) {
        ivec2 spot = pixel;
        spot[uAxis] = clamp(texel, 0, last);
        sum += weight((center - float(texel)) / uStep) * vec4(texelFetch(uPicture, spot, 0).rgb, 1.0);
    }
    FragColor = vec4(clamp(sum.rgb / sum.w, 0.0, 1.0), 1.0);
}
