struct AspectUniform {
    scale: vec2<f32>,
    tex_size: vec2<f32>,
    is_nv12: f32,
    is_limited_range: f32,
    color_space: f32,
    is_srgb_surface: f32,
    use_bicubic: f32,
    sharpness: f32,
    _pad0: f32,
    _pad1: f32,
}

@group(0) @binding(0) var y_tex: texture_2d<f32>;
@group(0) @binding(1) var u_tex: texture_2d<f32>;
@group(0) @binding(2) var v_tex: texture_2d<f32>;
@group(0) @binding(3) var video_sampler: sampler;
@group(0) @binding(4) var<uniform> aspect: AspectUniform;

struct VertexOut {
    @builtin(position) position: vec4<f32>,
    @location(0) uv: vec2<f32>,
}

@vertex
fn vs_main(@builtin(vertex_index) idx: u32) -> VertexOut {
    var positions = array<vec2<f32>, 6>(
        vec2<f32>(-1.0,  1.0),
        vec2<f32>(-1.0, -1.0),
        vec2<f32>( 1.0,  1.0),
        vec2<f32>( 1.0,  1.0),
        vec2<f32>(-1.0, -1.0),
        vec2<f32>( 1.0, -1.0),
    );
    var uvs = array<vec2<f32>, 6>(
        vec2<f32>(0.0, 0.0),
        vec2<f32>(0.0, 1.0),
        vec2<f32>(1.0, 0.0),
        vec2<f32>(1.0, 0.0),
        vec2<f32>(0.0, 1.0),
        vec2<f32>(1.0, 1.0),
    );

    let pos = positions[idx] * aspect.scale;
    var out: VertexOut;
    out.position = vec4<f32>(pos, 0.0, 1.0);
    out.uv = uvs[idx];
    return out;
}

fn srgb_to_linear_channel(c: f32) -> f32 {
    if c <= 0.04045 {
        return c / 12.92;
    }
    return pow((c + 0.055) / 1.055, 2.4);
}

fn catmull_rom_weights(t: f32) -> vec4<f32> {
    let t2 = t * t;
    let t3 = t2 * t;
    return vec4<f32>(
        -0.5 * t + t2 - 0.5 * t3,
        1.0 - 2.5 * t2 + 1.5 * t3,
        0.5 * t + 2.0 * t2 - 1.5 * t3,
        -0.5 * t2 + 0.5 * t3,
    );
}

fn sample_y_bicubic(uv: vec2<f32>, tex_size: vec2<f32>) -> f32 {
    let safe_size = max(tex_size, vec2<f32>(1.0, 1.0));
    let inv_size = vec2<f32>(1.0, 1.0) / safe_size;
    let texel = uv * safe_size - vec2<f32>(0.5, 0.5);
    let base = floor(texel);
    let f = texel - base;

    let wx_vec = catmull_rom_weights(f.x);
    let wy_vec = catmull_rom_weights(f.y);

    var wx = array<f32, 4>(wx_vec.x, wx_vec.y, wx_vec.z, wx_vec.w);
    var wy = array<f32, 4>(wy_vec.x, wy_vec.y, wy_vec.z, wy_vec.w);

    var sum = 0.0;
    for (var j: u32 = 0u; j < 4u; j = j + 1u) {
        let oy = f32(j) - 1.0;
        let v = (base.y + oy + 0.5) * inv_size.y;
        var row_sum = 0.0;
        for (var i: u32 = 0u; i < 4u; i = i + 1u) {
            let ox = f32(i) - 1.0;
            let u = (base.x + ox + 0.5) * inv_size.x;
            let s = textureSampleLevel(y_tex, video_sampler, vec2<f32>(u, v), 0.0).r;
            row_sum = row_sum + s * wx[i];
        }
        sum = sum + row_sum * wy[j];
    }
    return clamp(sum, 0.0, 1.0);
}

fn apply_cas_luma(center: f32, uv: vec2<f32>, tex_size: vec2<f32>, sharpness: f32) -> f32 {
    let inv_size = vec2<f32>(1.0, 1.0) / max(tex_size, vec2<f32>(1.0, 1.0));
    let n = textureSampleLevel(y_tex, video_sampler, uv + vec2<f32>(0.0, -inv_size.y), 0.0).r;
    let s = textureSampleLevel(y_tex, video_sampler, uv + vec2<f32>(0.0, inv_size.y), 0.0).r;
    let w = textureSampleLevel(y_tex, video_sampler, uv + vec2<f32>(-inv_size.x, 0.0), 0.0).r;
    let e = textureSampleLevel(y_tex, video_sampler, uv + vec2<f32>(inv_size.x, 0.0), 0.0).r;

    let min_l = min(center, min(min(n, s), min(e, w)));
    let max_l = max(center, max(max(n, s), max(e, w)));

    let amp = sqrt(clamp(min(min_l, 1.0 - max_l) / max(max_l, 1e-5), 0.0, 1.0));
    let peak = -1.0 / mix(8.0, 5.0, clamp(sharpness, 0.0, 1.0));
    let weight = amp * peak;

    let sharpened = (center + (n + s + e + w) * weight) / (1.0 + 4.0 * weight);
    return clamp(sharpened, 0.0, 1.0);
}

@fragment
fn fs_main(in: VertexOut) -> @location(0) vec4<f32> {
    var y = 0.0;
    if aspect.use_bicubic > 0.5 {
        y = sample_y_bicubic(in.uv, aspect.tex_size);
    } else {
        y = textureSampleLevel(y_tex, video_sampler, in.uv, 0.0).r;
    }

    if aspect.sharpness > 0.001 {
        y = apply_cas_luma(y, in.uv, aspect.tex_size, aspect.sharpness);
    }

    var u = 0.0;
    var v = 0.0;

    if aspect.is_nv12 > 0.5 {
        let uv = textureSampleLevel(u_tex, video_sampler, in.uv, 0.0).rg;
        u = uv.x - 0.5;
        v = uv.y - 0.5;
    } else {
        u = textureSampleLevel(u_tex, video_sampler, in.uv, 0.0).r - 0.5;
        v = textureSampleLevel(v_tex, video_sampler, in.uv, 0.0).r - 0.5;
    }

    if aspect.is_limited_range > 0.5 {
        y = clamp((y - (16.0 / 255.0)) * (255.0 / 219.0), 0.0, 1.0);
        u = u * (255.0 / 224.0);
        v = v * (255.0 / 224.0);
    }

    var r = 0.0;
    var g = 0.0;
    var b = 0.0;
    if aspect.color_space < 0.5 {
        // BT.709 YUV -> gamma-encoded RGB conversion
        r = clamp(y + 1.5748 * v, 0.0, 1.0);
        g = clamp(y - 0.1873 * u - 0.4681 * v, 0.0, 1.0);
        b = clamp(y + 1.8556 * u, 0.0, 1.0);
    } else if aspect.color_space < 1.5 {
        // BT.601 YUV -> gamma-encoded RGB conversion
        r = clamp(y + 1.4020 * v, 0.0, 1.0);
        g = clamp(y - 0.344136 * u - 0.714136 * v, 0.0, 1.0);
        b = clamp(y + 1.7720 * u, 0.0, 1.0);
    } else {
        // BT.2020 YUV -> gamma-encoded RGB conversion
        r = clamp(y + 1.4746 * v, 0.0, 1.0);
        g = clamp(y - 0.16455 * u - 0.57135 * v, 0.0, 1.0);
        b = clamp(y + 1.8814 * u, 0.0, 1.0);
    }

    if aspect.is_srgb_surface > 0.5 {
        r = srgb_to_linear_channel(r);
        g = srgb_to_linear_channel(g);
        b = srgb_to_linear_channel(b);
    }

    return vec4<f32>(r, g, b, 1.0);
}
