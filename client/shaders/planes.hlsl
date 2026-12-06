// Copies a plane of a decoded picture into a texture of its own, for OpenGL to read: the
// luma plane of an NV12 picture seen as R8, or its chroma plane seen as R8G8. Texel for
// texel, so the target must be as large as the plane (or smaller).

Texture2D<float4> plane : register(t0);

// One triangle that covers everything. (It must be clockwise.)
float4 cover(uint id : SV_VertexID) : SV_Position {
    float2 corner = float2(id >> 1, id & 1);
    return float4(corner * 4.0 - 1.0, 0.0, 1.0);
}

// (R8 gives (Y, 0, 0, 1), and R8G8 (U, V, 0, 1).)
float4 copy(float4 position : SV_Position) : SV_Target {
    return plane.Load(int3(position.xy, 0));
}
