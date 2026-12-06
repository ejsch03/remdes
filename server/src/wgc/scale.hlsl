// Scales a picture along one axis: each pixel is a weighted sum of the texels around it
// (Catmull-Rom). The smaller the picture gets, the more of them, so no detail is skipped.

Texture2D<float4> picture : register(t0);

cbuffer Scale : register(b0) {
    int axis;    // 0: across, 1: down
    float scale; // texels per pixel, 1 or more
    int taps;    // how many texels are taken in
    int last;    // the picture's last texel along the axis
};

// One triangle that covers everything. (It must be clockwise.)
float4 cover(uint id : SV_VertexID) : SV_Position {
    float2 corner = float2(id >> 1, id & 1);
    return float4(corner * 4.0 - 1.0, 0.0, 1.0);
}

float weight(float from) {
    float t = abs(from);
    if (t < 1.0) {
        return (1.5 * t - 2.5) * t * t + 1.0;
    }
    if (t < 2.0) {
        return ((2.5 - 0.5 * t) * t - 4.0) * t + 2.0;
    }
    return 0.0;
}

float4 resize(float4 position : SV_Position) : SV_Target {
    int2 pixel = int2(position.xy);
    int along = axis == 0 ? pixel.x : pixel.y;
    float center = (float(along) + 0.5) * scale - 0.5;
    int first = int(floor(center)) + 1 - taps / 2;
    float4 sum = 0.0;
    for (int i = 0; i < taps; i++) {
        int texel = clamp(first + i, 0, last);
        int2 spot = axis == 0 ? int2(texel, pixel.y) : int2(pixel.x, texel);
        float w = weight((center - float(first + i)) / scale);
        sum += w * float4(picture.Load(int3(spot, 0)).rgb, 1.0);
    }
    return float4(saturate(sum.rgb / sum.w), 1.0);
}
