cbuffer Frame : register(b0) {
    float4 video_area; // left, top, width, height
    float video_radius;
    float video_opacity;
    float2 card_size;
    float4 hands[2]; // x, y, opacity, pressed
};

Texture2D ui : register(t0);
Texture2D video : register(t1);
SamplerState linear_clamp : register(s0);

float4 vertex(uint id : SV_VertexID) : SV_Position {
    float2 corner = float2((id << 1) & 2, id & 2);
    return float4(corner * float2(2, -2) + float2(-1, 1), 0, 1);
}

// Alpha is premultiplied everywhere.
float4 over(float4 top, float4 bottom) {
    return top + bottom * (1 - top.a);
}

float disc(float distance, float radius) {
    return saturate(radius - distance + 0.5);
}

float4 pixel(float4 position : SV_Position) : SV_Target {
    float2 at = position.xy;
    float4 color = 0;

    // The card starts at the video's top left corner. Its shadow falls a little below it.
    float2 card = card_size / 2;
    float2 outside = abs(at - video_area.xy - card - float2(0, 8)) - card + video_radius;
    float away = length(max(outside, 0)) - video_radius;
    float dark = saturate(1 - away / 40);
    color = float4(0, 0, 0, 0.6 * dark * dark);

    float2 half_size = video_area.zw / 2;
    float2 from_centre = at - video_area.xy - half_size;
    // Only the top corners are round. The bottom edge meets the rest of the card.
    float radius = from_centre.y < 0 ? video_radius : 0;
    float2 corner = abs(from_centre) - half_size + radius;
    float edge = length(max(corner, 0)) + min(max(corner.x, corner.y), 0) - radius;
    float coverage = saturate(0.5 - edge) * video_opacity;
    if (coverage > 0) {
        float2 uv = (at - video_area.xy) / video_area.zw;
        color = over(float4(video.SampleLevel(linear_clamp, uv, 0).rgb, 1) * coverage, color);
    }

    color = over(ui.Load(int3(at, 0)), color);

    for (int i = 0; i < 2; i++) {
        float4 hand = hands[i];
        float distance = length(at - hand.xy);
        float size = lerp(11, 8, hand.w);
        float shadow = 0.55 * smoothstep(size + 14, size - 2, distance);
        float ring = disc(distance, size + 3);
        float core = disc(distance, size);
        float3 tint = lerp(float3(1, 1, 1), float3(0.545, 0.612, 0.969), hand.w);
        float4 mark = over(float4(tint, 1) * core, over(float4(0.03, 0.05, 0.1, 1) * ring, float4(0, 0, 0, shadow)));
        color = over(mark * hand.z, color);
    }
    return color;
}
