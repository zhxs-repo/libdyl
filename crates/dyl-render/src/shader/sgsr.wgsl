// SGSR 1.0 (Snapdragon Game Super Resolution) — 单 pass 边沿自适应上采样
//
// 算法移植自 Qualcomm SnapdragonStudios/snapdragon-gsr
// (Copyright (c) 2023-2025 Qualcomm Innovation Center, Inc.，BSD-3-Clause)。
//
// 与 FSR 1 的关键差异：单 pass（非边缘像素走快速路径直接返回双线性采样），
// 仅用绿色通道做边缘检测，边缘像素才做 12 邻域自适应 Lanczos2 加权。
// 锐度参数 EdgeSharpness（1.0~2.0）直接乘到加权结果上。
//
// 坐标约定：与 fsr.wgsl 的输出 uv 一致，uv=(0,0) 在左上角，像素 i 的中心在
// uv = (i + 0.5) / size。
//
// 本实现按上游 GLSL 的数值逐行对齐。上游在 OpenGL 坐标系工作（v=0 在底部）：
//   imgCoord = uv_gl * size + vec2(-0.5, +0.5)
// 这里 in.uv 的 v=0 在顶部，因此把 Y 换成 (1.0 - in.uv.y) * H + 0.5 以保持
// 完全相同的数值；gather 的 texel 索引也按 GL 帧（v=0 底部）解释，
// 取纹素时映射到顶部优先的纹理坐标。

struct SgsrParams {
    edge_sharpness: f32,
    _pad0: f32,
    _pad1: f32,
    _pad2: f32,
};

@group(0) @binding(0) var src_tex: texture_2d<f32>;
@group(0) @binding(1) var src_sampler: sampler;
@group(0) @binding(2) var<uniform> params: SgsrParams;

struct VertexOutput {
    @builtin(position) position: vec4<f32>,
    @location(0) uv: vec2<f32>,
};

@vertex
fn vs_main(@builtin(vertex_index) idx: u32) -> VertexOutput {
    var pos = array<vec2<f32>, 4>(
        vec2<f32>(-1.0, -1.0),
        vec2<f32>( 1.0, -1.0),
        vec2<f32>(-1.0,  1.0),
        vec2<f32>( 1.0,  1.0),
    );
    var uv = array<vec2<f32>, 4>(
        vec2<f32>(0.0, 1.0),
        vec2<f32>(1.0, 1.0),
        vec2<f32>(0.0, 0.0),
        vec2<f32>(1.0, 0.0),
    );
    var out: VertexOutput;
    out.position = vec4<f32>(pos[idx], 0.0, 1.0);
    out.uv = uv[idx];
    return out;
}

fn src_size() -> vec2<f32> {
    return vec2<f32>(textureDimensions(src_tex, 0));
}

/// 上游 GLSL 的 texel 索引（v=0 在底部）→ 本纹理 uv（v=0 在顶部）。
/// 取 texel 中心，等价于 textureGather 的无过滤取点。
fn tex_g(p: vec2<f32>) -> f32 {
    let size = src_size();
    let uv = vec2<f32>((p.x + 0.5) / size.x, 1.0 - (p.y + 0.5) / size.y);
    return textureSampleLevel(src_tex, src_sampler, uv, 0.0).g;
}

/// 模拟 GLSL textureGather：base = floor(p * size - 0.5)，
/// 返回 (base, base+(1,0), base+(1,1), base+(0,1)) 的 G 分量。
fn gather_g(coord: vec2<f32>) -> vec4<f32> {
    let base = floor(coord * src_size() - vec2<f32>(0.5));
    return vec4<f32>(
        tex_g(base),
        tex_g(base + vec2<f32>(1.0, 0.0)),
        tex_g(base + vec2<f32>(1.0, 1.0)),
        tex_g(base + vec2<f32>(0.0, 1.0)),
    );
}

fn fast_lanczos2(x: f32) -> f32 {
    let wA = x - 4.0;
    let wB = x * wA - wA;
    let wA2 = wA * wA;
    return wB * wA2;
}

fn weight_y(dx: f32, dy: f32, c: f32, stdv: f32) -> vec2<f32> {
    let x = ((dx * dx) + (dy * dy)) * 0.55 + clamp(abs(c) * stdv, 0.0, 1.0);
    let w = fast_lanczos2(x);
    return vec2<f32>(w, w * c);
}

const EDGE_THRESHOLD: f32 = 8.0 / 255.0;

@fragment
fn fs_sgsr(in: VertexOutput) -> @location(0) vec4<f32> {
    let color = textureSampleLevel(src_tex, src_sampler, in.uv, 0.0);
    let alpha = color.a;

    let size = src_size();
    // 上游在 GL 坐标系（v=0 底部）里算 imgCoord = uv*size + (-0.5, +0.5)；
    // in.uv 的 v=0 在顶部，故 Y 用 (1 - uv.y)*H + 0.5 保持数值一致。
    let img_coord = vec2<f32>(in.uv.x * size.x - 0.5, (1.0 - in.uv.y) * size.y + 0.5);
    let img_coord_pixel = floor(img_coord);
    let coord = img_coord_pixel / size;
    let pl = img_coord - img_coord_pixel;

    let left = gather_g(coord);
    let edge_vote = abs(left.z - left.y) + abs(color.g - left.y) + abs(color.g - left.z);

    if (edge_vote > EDGE_THRESHOLD) {
        let pt = 1.0 / size;

        let right = gather_g(coord + vec2<f32>(2.0 * pt.x, 0.0));

        // 上游：coord.x += pt.x 之后，上下各再取一行的 gather。
        // 这里直接在 coord 上加 (pt.x, ∓pt.y)，与上游逐行等价。
        let ud_below = gather_g(coord + vec2<f32>(pt.x, -pt.y));
        let ud_above = gather_g(coord + vec2<f32>(pt.x, pt.y));
        let up_down = vec4<f32>(ud_below.w, ud_below.z, ud_above.y, ud_above.x);

        let mean = (left.y + left.z + right.x + right.w) * 0.25;

        let left_c = left - vec4<f32>(mean);
        let right_c = right - vec4<f32>(mean);
        let up_down_c = up_down - vec4<f32>(mean);

        let cw = color.g - mean;

        let sum = abs(left_c.x) + abs(left_c.y) + abs(left_c.z) + abs(left_c.w) +
                  abs(right_c.x) + abs(right_c.y) + abs(right_c.z) + abs(right_c.w) +
                  abs(up_down_c.x) + abs(up_down_c.y) + abs(up_down_c.z) + abs(up_down_c.w);
        let stdv = 2.181818 / max(sum, 1.0e-6);

        var aWY = weight_y(pl.x, pl.y + 1.0, up_down_c.x, stdv);
        aWY += weight_y(pl.x - 1.0, pl.y + 1.0, up_down_c.y, stdv);
        aWY += weight_y(pl.x - 1.0, pl.y - 2.0, up_down_c.z, stdv);
        aWY += weight_y(pl.x, pl.y - 2.0, up_down_c.w, stdv);
        aWY += weight_y(pl.x + 1.0, pl.y - 1.0, left_c.x, stdv);
        aWY += weight_y(pl.x, pl.y - 1.0, left_c.y, stdv);
        aWY += weight_y(pl.x, pl.y, left_c.z, stdv);
        aWY += weight_y(pl.x + 1.0, pl.y, left_c.w, stdv);
        aWY += weight_y(pl.x - 1.0, pl.y - 1.0, right_c.x, stdv);
        aWY += weight_y(pl.x - 2.0, pl.y - 1.0, right_c.y, stdv);
        aWY += weight_y(pl.x - 2.0, pl.y, right_c.z, stdv);
        aWY += weight_y(pl.x - 1.0, pl.y, right_c.w, stdv);

        let final_y = aWY.y / aWY.x;
        // 上游在 left/right/upDown 减去 mean 之后才取 min/max，
        // 与 centered 的 final_y 同域；用绝对值会让亮区所有边统统被顶到上限。
        let max_y = max(max(left_c.y, left_c.z), max(right_c.x, right_c.w));
        let min_y = min(min(left_c.y, left_c.z), min(right_c.x, right_c.w));
        let final_clamped = clamp(params.edge_sharpness * final_y, min_y, max_y);
        let delta_y = clamp(final_clamped - cw, -23.0 / 255.0, 23.0 / 255.0);

        return vec4<f32>(clamp(color.rgb + vec3<f32>(delta_y), vec3<f32>(0.0), vec3<f32>(1.0)), alpha);
    }

    return vec4<f32>(color.rgb, alpha);
}