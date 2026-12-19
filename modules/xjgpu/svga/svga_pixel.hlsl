// Original fixed product program. Integer divisions and byte wrap match graphics2d/cpu.cpp.
// Regenerate svga_pixel_program.h with tools/gen_svga_shaders.py on a Windows SDK host.
cbuffer Operation : register(b0)
{
    int4 source_origin;
    int4 background_origin;
    uint4 operation; // type, mode, alpha threshold, opaque display output
    uint4 solid;
};

Texture2D<float4> source_image : register(t0);
Texture2D<float4> background_image : register(t1);

float4 vertex_main(uint id : SV_VertexID) : SV_Position
{
    float2 vertex_position = float2((id << 1) & 2, id & 2);
    return float4(vertex_position * float2(2, -2) + float2(-1, 1), 0, 1);
}

uint4 blend_pixel(uint4 s, uint4 d)
{
    if (operation.x == 1) return solid;
    if (operation.x == 2)
    {
        if (operation.y == 1 && s.a <= operation.z) return d;
        if (operation.y == 2) s.a = 0;
        if (operation.y == 3) s.a = 255;
        return s;
    }
    if (operation.y == 1 || operation.y >= 3)
    {
        uint alpha = d.a;
        if (operation.y == 1 || operation.y == 4)
        {
            if (s.a == 0) return d;
            if (s.a == 255) return s;
            if (operation.y == 4) alpha = d.a >= 128 ? 254 : 1;
        }
        if (operation.y == 5)
        {
            if (d.a != 1 && d.a != 254) return d;
            alpha = d.a ^ 1;
        }
        return uint4((s.rgb * s.a + d.rgb * (255 - s.a)) >> 8, alpha);
    }
    uint a = operation.y == 2 ? (s.a * s.a + 127) / 255 : s.a;
    if (a == 0) return d;
    if (a == 255) return s;
    uint inv = 255 - a;
    uint oa = a + (d.a * inv + 127) / 255;
    if (oa == 0) return 0;
    uint3 numerator = s.rgb * a + d.rgb * d.a * inv / 255 + oa / 2;
    return uint4(numerator / oa, oa) & 255;
}

float4 pixel_main(float4 position : SV_Position) : SV_Target0
{
    int2 pixel = int2(position.xy);
    uint4 source = uint4(source_image.Load(int3(pixel + source_origin.xy, 0)) * 255.0 + 0.5);
    uint4 background = uint4(background_image.Load(int3(pixel + background_origin.xy, 0)) * 255.0 + 0.5);
    uint4 result = blend_pixel(source, background);
    if (operation.w) result.a = 255;
    return float4(result) / 255.0;
}
