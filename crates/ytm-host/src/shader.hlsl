cbuffer Screen : register(b0) { float2 size; float2 pad; };
Texture2D tex : register(t0);
SamplerState smp : register(s0);
struct VsIn { float2 pos : POSITION; float2 uv : TEXCOORD0; float4 color : COLOR0; };
struct PsIn { float4 pos : SV_Position; float2 uv : TEXCOORD0; float4 color : COLOR0; };
PsIn vs(VsIn i) {
    PsIn o;
    o.pos = float4(2.0 * i.pos.x / size.x - 1.0, 1.0 - 2.0 * i.pos.y / size.y, 0.0, 1.0);
    o.uv = i.uv;
    o.color = i.color;
    return o;
}
float4 ps(PsIn i) : SV_Target {
    float4 c = i.color * tex.Sample(smp, i.uv);
    float noise = frac(52.9829189 * frac(dot(i.pos.xy, float2(0.06711056, 0.00583715))));
    c.rgb += (noise - 0.5) * 0.95 / 255.0;
    return c;
}
// Font atlas, raw coverage: text_curve.rs has the same sum. Colour glyphs
// (emoji) pass through.
float4 ps_text(PsIn i) : SV_Target {
    float4 t = tex.Sample(smp, i.uv);
    float4 c = i.color * t;
    if (all(abs(t.rgb - t.a) < 0.002)) {
        float3 col = i.color.rgb / max(i.color.a, 0.004);
        float k = saturate(3.0 - 4.0 * dot(col, float3(0.30, 0.59, 0.11)));
        float f = dot(col, float3(0.25, 0.5, 0.25));
        float a = t.a * (k + 1.0) / (t.a * k + 1.0);
        a += a * (1.0 - a) * ((0.148 * f - 0.894) * a + (1.476 * f - 0.324));
        c = i.color * a;
    }
    float noise = frac(52.9829189 * frac(dot(i.pos.xy, float2(0.06711056, 0.00583715))));
    c.rgb += (noise - 0.5) * 0.95 / 255.0 * step(0.001, c.a);
    return c;
}
