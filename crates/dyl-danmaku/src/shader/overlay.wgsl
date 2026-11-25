// RG8 Alpha Mask overlay shader — 弹幕叠加层（单 pass 描边+填充合成）
//
// 纹理采样 RG8 (双通道 alpha mask)：R = fill alpha, G = outline alpha
// 颜色由实例属性传入：fill_color 和 outline_color 各一个 vec4
// 每个实例是一个 glyph：一次 draw call 同时合成描边和填充，
// 消除两遍 alpha blending 的颜色污染问题。

struct FrameUniforms {
    viewport: vec2<f32>,   // surface 尺寸 [w, h]
    _pad: vec2<f32>,
};

@group(0) @binding(0) var overlay_tex: texture_2d<f32>;
@group(0) @binding(1) var overlay_sampler: sampler;
@group(0) @binding(2) var<uniform> frame: FrameUniforms;

struct VertexOutput {
    @builtin(position) position: vec4<f32>,
    @location(0) tex_coord: vec2<f32>,
    @location(1) fill_color: vec4<f32>,
    @location(2) outline_color: vec4<f32>,
};

// @location(0..3) 为 instance-rate 属性，与 renderer::GpuGlyph 的内存布局一一对应
@vertex
fn vs_main(
    @builtin(vertex_index) vertex_id: u32,
    @location(0) rect: vec4<f32>,
    @location(1) tex_rect: vec4<f32>,
    @location(2) fill_color: vec4<f32>,
    @location(3) outline_color: vec4<f32>,
) -> VertexOutput {
    // 单位 quad 的四个角（TriangleStrip 顺序），同时用作 UV 角
    let unit = vec2<f32>(
        f32(vertex_id & 1u),
        f32((vertex_id >> 1u) & 1u),
    );

    // 像素坐标 → NDC（Y 轴翻转，与 wgpu 纹理坐标一致）
    let pixel = rect.xy + unit * rect.zw;
    let vp = vec2<f32>(max(frame.viewport.x, 1.0), max(frame.viewport.y, 1.0));
    let ndc = vec2<f32>(
        pixel.x / vp.x * 2.0 - 1.0,
        1.0 - pixel.y / vp.y * 2.0,
    );

    var out: VertexOutput;
    out.position = vec4<f32>(ndc, 0.0, 1.0);
    // tex_rect: [u, v, uw, vh] → 映射到 atlas UV
    out.tex_coord = tex_rect.xy + unit * tex_rect.zw;
    out.fill_color = fill_color;
    out.outline_color = outline_color;
    return out;
}

@fragment
fn fs_main(in: VertexOutput) -> @location(0) vec4<f32> {
    // RG8 纹理：R = fill alpha, G = outline alpha
    let sampled = textureSample(overlay_tex, overlay_sampler, in.tex_coord);
    let fill_alpha = sampled.r;
    let outline_alpha = sampled.g;

    // 描边独占区域 = outline 有但 fill 没有
    let stroke_only = clamp(outline_alpha - fill_alpha, 0.0, 1.0);

    // 单 pass 合成：填充区域用填充色，描边独占区域用描边色
    // 在 fill_alpha 过渡区（抗锯齿边缘），颜色平滑混合 — 不再有两遍 blending 的污染
    let rgb = mix(in.outline_color.rgb, in.fill_color.rgb, fill_alpha);
    let a = max(fill_alpha * in.fill_color.a, stroke_only * in.outline_color.a);

    return vec4<f32>(rgb, a);
}
