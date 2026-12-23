struct OverlayUniform {
    // (x, y, width, height) in framebuffer physical pixels.
    pill: vec4<f32>,
    mute_btn: vec4<f32>,
    slider_track: vec4<f32>,
    vu_meter: vec4<f32>,
    // (volume 0..1, is_muted 0/1, peak_level 0..1, opacity 0..1)
    state: vec4<f32>,
    // (is_srgb_surface 0/1, unused, unused, unused)
    flags: vec4<f32>,
}

@group(0) @binding(0) var<uniform> ov: OverlayUniform;

struct VertexOut {
    @builtin(position) position: vec4<f32>,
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
    var out: VertexOut;
    out.position = vec4<f32>(positions[idx], 0.0, 1.0);
    return out;
}

fn srgb_to_linear_channel(c: f32) -> f32 {
    if c <= 0.04045 {
        return c / 12.92;
    }
    return pow((c + 0.055) / 1.055, 2.4);
}

fn srgb_to_linear(rgb: vec3<f32>) -> vec3<f32> {
    return vec3<f32>(
        srgb_to_linear_channel(rgb.x),
        srgb_to_linear_channel(rgb.y),
        srgb_to_linear_channel(rgb.z),
    );
}

fn sd_rounded_box(p: vec2<f32>, center: vec2<f32>, half_size: vec2<f32>, radius: f32) -> f32 {
    let r = min(radius, min(half_size.x, half_size.y));
    let q = abs(p - center) - (half_size - vec2<f32>(r, r));
    return length(max(q, vec2<f32>(0.0, 0.0))) + min(max(q.x, q.y), 0.0) - r;
}

fn sd_segment(p: vec2<f32>, a: vec2<f32>, b: vec2<f32>) -> f32 {
    let pa = p - a;
    let ba = b - a;
    let h = clamp(dot(pa, ba) / max(dot(ba, ba), 1e-6), 0.0, 1.0);
    return length(pa - ba * h);
}

fn blend_over(dst: vec4<f32>, src_rgb: vec3<f32>, src_a: f32) -> vec4<f32> {
    let a = clamp(src_a, 0.0, 1.0);
    let out_a = a + dst.a * (1.0 - a);
    if out_a <= 1e-5 {
        return vec4<f32>(0.0, 0.0, 0.0, 0.0);
    }
    let out_rgb = (src_rgb * a + dst.rgb * dst.a * (1.0 - a)) / out_a;
    return vec4<f32>(out_rgb, out_a);
}

@fragment
fn fs_main(in: VertexOut) -> @location(0) vec4<f32> {
    let opacity = ov.state.w;
    if opacity <= 0.001 {
        discard;
    }

    let p = in.position.xy;
    let pill_half = ov.pill.zw * 0.5;
    let pill_center = ov.pill.xy + pill_half;
    let pill_d = sd_rounded_box(p, pill_center, pill_half, pill_half.y);

    // Quick reject outside the pill and its soft shadow halo.
    if pill_d > 5.0 {
        discard;
    }

    var color = vec4<f32>(0.0, 0.0, 0.0, 0.0);

    // Soft outer shadow.
    let shadow_a = (1.0 - smoothstep(0.0, 5.0, pill_d)) * 0.30;
    color = blend_over(color, vec3<f32>(0.0, 0.0, 0.0), shadow_a);

    // Translucent obsidian pill body.
    let pill_mask = 1.0 - smoothstep(-0.75, 0.75, pill_d);
    color = blend_over(color, vec3<f32>(0.09, 0.10, 0.13), pill_mask * 0.86);

    // Subtle 1px frosted border.
    let border_ring = (1.0 - smoothstep(0.0, 1.25, abs(pill_d + 0.6))) * pill_mask;
    color = blend_over(color, vec3<f32>(0.55, 0.62, 0.75), border_ring * 0.35);

    let volume = clamp(ov.state.x, 0.0, 1.0);
    let is_muted = ov.state.y > 0.5 || volume <= 0.001;
    let peak = clamp(ov.state.z, 0.0, 1.0);

    // Mute button circular chip + SDF speaker icon.
    let btn_half = ov.mute_btn.zw * 0.5;
    let btn_center = ov.mute_btn.xy + btn_half;
    let btn_r = min(btn_half.x, btn_half.y);
    let btn_d = length(p - btn_center) - btn_r;
    let btn_mask = 1.0 - smoothstep(-0.75, 0.75, btn_d);
    let btn_bg = select(vec3<f32>(1.0, 1.0, 1.0), vec3<f32>(0.95, 0.32, 0.32), is_muted);
    let btn_bg_a = select(0.09, 0.18, is_muted);
    color = blend_over(color, btn_bg, btn_mask * btn_bg_a);

    // Speaker glyph in local coordinates centered at btn_center.
    let lp = p - btn_center;
    let body_d = sd_rounded_box(lp, vec2<f32>(-5.5, 0.0), vec2<f32>(2.4, 3.0), 0.8);
    // Speaker cone approximated by tapered vertical bounds over x in [-3.5, 1.8].
    let cone_t = clamp((lp.x + 3.5) / 5.3, 0.0, 1.0);
    let cone_half_h = mix(3.0, 6.6, cone_t);
    let cone_dx = max(-3.5 - lp.x, lp.x - 1.8);
    let cone_dy = abs(lp.y) - cone_half_h;
    let cone_d = max(cone_dx, cone_dy);
    var icon_d = min(body_d, cone_d);

    let icon_rgb = select(vec3<f32>(0.93, 0.96, 1.0), vec3<f32>(0.98, 0.42, 0.42), is_muted);

    if is_muted {
        let slash_d = sd_segment(lp, vec2<f32>(-7.5, -7.5), vec2<f32>(7.5, 7.5)) - 1.25;
        icon_d = min(icon_d, slash_d);
    } else {
        // Sound wave arcs on the right side of the speaker.
        let wave_origin = vec2<f32>(0.5, 0.0);
        let wp = lp - wave_origin;
        let wr = length(wp);
        if wp.x > 0.5 && abs(wp.y) < wp.x * 1.05 {
            if volume > 0.05 {
                let arc1 = abs(wr - 5.0) - 0.85;
                icon_d = min(icon_d, arc1);
            }
            if volume > 0.50 {
                let arc2 = abs(wr - 8.2) - 0.85;
                icon_d = min(icon_d, arc2);
            }
        }
    }
    let icon_mask = 1.0 - smoothstep(-0.6, 0.6, icon_d);
    color = blend_over(color, icon_rgb, icon_mask * 0.96);

    // Volume slider track.
    let tr_half = ov.slider_track.zw * 0.5;
    let tr_center = ov.slider_track.xy + tr_half;
    let tr_d = sd_rounded_box(p, tr_center, tr_half, tr_half.y);
    let tr_mask = 1.0 - smoothstep(-0.6, 0.6, tr_d);
    color = blend_over(color, vec3<f32>(0.25, 0.28, 0.35), tr_mask * 0.92);

    // Active volume fill inside slider track.
    let fill_w = ov.slider_track.z * volume;
    if fill_w > 0.5 {
        let fill_half = vec2<f32>(fill_w * 0.5, tr_half.y);
        let fill_center = vec2<f32>(ov.slider_track.x + fill_half.x, tr_center.y);
        let fill_d = sd_rounded_box(p, fill_center, fill_half, tr_half.y);
        let fill_mask = (1.0 - smoothstep(-0.6, 0.6, fill_d)) * tr_mask;
        let fill_rgb = select(vec3<f32>(0.24, 0.66, 1.0), vec3<f32>(0.48, 0.51, 0.58), is_muted);
        color = blend_over(color, fill_rgb, fill_mask);
    }

    // Slider thumb knob.
    let thumb_center = vec2<f32>(ov.slider_track.x + ov.slider_track.z * volume, tr_center.y);
    let thumb_d = length(p - thumb_center) - 6.8;
    let thumb_ring = 1.0 - smoothstep(-0.6, 0.6, thumb_d - 1.0);
    let thumb_fill = 1.0 - smoothstep(-0.6, 0.6, thumb_d);
    color = blend_over(color, vec3<f32>(0.05, 0.06, 0.09), thumb_ring * 0.65);
    let thumb_rgb = select(vec3<f32>(0.97, 0.98, 1.0), vec3<f32>(0.76, 0.78, 0.82), is_muted);
    color = blend_over(color, thumb_rgb, thumb_fill);

    // Live VU meter strip below the slider track.
    let vu_half = ov.vu_meter.zw * 0.5;
    let vu_center = ov.vu_meter.xy + vu_half;
    let vu_d = sd_rounded_box(p, vu_center, vu_half, vu_half.y);
    let vu_mask = 1.0 - smoothstep(-0.6, 0.6, vu_d);
    color = blend_over(color, vec3<f32>(0.16, 0.18, 0.23), vu_mask * 0.92);

    let vu_fill_w = ov.vu_meter.z * peak;
    if vu_fill_w > 0.5 {
        let vu_t = clamp((p.x - ov.vu_meter.x) / max(ov.vu_meter.z, 1.0), 0.0, 1.0);
        let green = vec3<f32>(0.18, 0.85, 0.45);
        let yellow = vec3<f32>(0.98, 0.82, 0.18);
        let red = vec3<f32>(0.96, 0.25, 0.25);
        var vu_rgb = green;
        if vu_t < 0.65 {
            vu_rgb = mix(green, yellow, vu_t / 0.65);
        } else {
            vu_rgb = mix(yellow, red, (vu_t - 0.65) / 0.35);
        }
        let vf_half = vec2<f32>(vu_fill_w * 0.5, vu_half.y);
        let vf_center = vec2<f32>(ov.vu_meter.x + vf_half.x, vu_center.y);
        let vf_d = sd_rounded_box(p, vf_center, vf_half, vu_half.y);
        let vf_mask = (1.0 - smoothstep(-0.6, 0.6, vf_d)) * vu_mask;
        color = blend_over(color, vu_rgb, vf_mask * 0.95);
    }

    var final_rgb = color.rgb;
    if ov.flags.x > 0.5 {
        final_rgb = srgb_to_linear(final_rgb);
    }
    return vec4<f32>(final_rgb, color.a * opacity);
}
