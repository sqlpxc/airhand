// Packed BT.709 limited-range NV12 in one R8 render target: Y rows, then UV rows.
Texture2D<float4> desktop : register(t0);
SamplerState linearClamp : register(s0);
cbuffer Dimensions : register(b0) {
    float2 outputSize;
    float2 sourceSize;
    float2 cropSize;
    uint rotation;
    float padding;
};

float4 vertex(uint id : SV_VertexID) : SV_Position {
    float2 uv = float2((id << 1) & 2, id & 2);
    return float4(uv * float2(2, -2) + float2(-1, 1), 0, 1);
}

float3 rgb(float2 at) {
    float2 p = at / outputSize * cropSize;
    if (rotation == 90) p = float2(p.y, sourceSize.y - p.x);
    else if (rotation == 180) p = sourceSize - p;
    else if (rotation == 270) p = float2(sourceSize.x - p.y, p.x);
    return desktop.SampleLevel(linearClamp, p / sourceSize, 0).rgb;
}

float pixel(float4 position : SV_Position) : SV_Target {
    if (position.y < outputSize.y) {
        return (16 + 219 * dot(rgb(position.xy), float3(.2126, .7152, .0722))) / 255;
    }
    // Average four output luma samples for centered 4:2:0 chroma, including scaling.
    float2 topLeft = float2(floor(position.x / 2) * 2 + .5,
                           floor(position.y - outputSize.y) * 2 + .5);
    float3 color = (rgb(topLeft) + rgb(topLeft + float2(1, 0)) +
                    rgb(topLeft + float2(0, 1)) + rgb(topLeft + 1)) * .25;
    float3 coefficient = ((uint)position.x & 1) == 0
        ? float3(-.114572, -.385428, .5) : float3(.5, -.454153, -.045847);
    return (128 + 224 * dot(color, coefficient)) / 255;
}
