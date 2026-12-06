// Glyphs and solid quads of text and char grids (`text.rs`), one instance each

struct InstanceInput {
    // x, y, width, height (surface px)
    @location(0) rect: vec4<f32>,
    // x, y, width, height (atlas px)
    @location(1) uv: vec4<f32>,
    // left, top, right, bottom (surface px): nothing drawn outside
    @location(2) bounds: vec4<f32>,
    // sRGB, packed RGBA
    @location(3) color: u32,
    // 0: mask tinted by `color`, 1: color glyph, 2: solid quad
    @location(4) kind: u32,
    @location(5) clip_origin: vec2<f32>,
    @location(6) clip_size: vec2<f32>,
    @location(7) clip_radius: f32,
}

struct VertexOutput {
    @builtin(position) position: vec4<f32>,
    @location(0) uv: vec2<f32>,
    @location(1) @interpolate(flat) color: u32,
    @location(2) @interpolate(flat) kind: u32,
    @location(3) @interpolate(flat) clip_origin: vec2<f32>,
    @location(4) @interpolate(flat) clip_size: vec2<f32>,
    @location(5) @interpolate(flat) clip_radius: f32,
}

@group(0) @binding(0)
var atlas: texture_2d<f32>;
@group(0) @binding(1)
var atlas_sampler: sampler;
// xy: the surface's size (px)
@group(0) @binding(2)
var<uniform> surface: vec4<f32>;

@vertex
fn vs_main(@builtin(vertex_index) index: u32, in: InstanceInput) -> VertexOutput {
    var corners = array<vec2<f32>, 6>(
        vec2<f32>(0.0, 0.0), vec2<f32>(1.0, 0.0), vec2<f32>(0.0, 1.0),
        vec2<f32>(0.0, 1.0), vec2<f32>(1.0, 0.0), vec2<f32>(1.0, 1.0),
    );
    // cut to the bounds here, so no fragment outside them is shaded
    let p = clamp(in.rect.xy + corners[index] * in.rect.zw, in.bounds.xy, max(in.bounds.zw, in.bounds.xy));
    let along = (p - in.rect.xy) / max(in.rect.zw, vec2<f32>(1e-6));

    var out: VertexOutput;
    out.position = vec4<f32>(p.x / surface.x * 2.0 - 1.0, 1.0 - p.y / surface.y * 2.0, 0.0, 1.0);
    out.uv = in.uv.xy + along * in.uv.zw;
    out.color = in.color;
    out.kind = in.kind;
    out.clip_origin = in.clip_origin;
    out.clip_size = in.clip_size;
    out.clip_radius = in.clip_radius;
    return out;
}

/// How much of the pixel centered at `p` is inside the rounded box (see `rectangle_shader.wgsl`)
fn coverage(p: vec2<f32>, origin: vec2<f32>, size: vec2<f32>, radius: f32) -> f32 {
    let half = max(size, vec2<f32>(0.0)) * 0.5;
    let r = min(radius, min(half.x, half.y));
    let q = abs(p - origin - half) - half + vec2<f32>(r);
    let sdf = length(max(q, vec2<f32>(0.0))) + min(max(q.x, q.y), 0.0) - r;
    return clamp(0.5 - sdf, 0.0, 1.0);
}

/// Colors are given as sRGB, but the surface wants linear
fn srgb_to_linear(c: vec4<f32>) -> vec4<f32> {
    let low = c.rgb / 12.92;
    let high = pow((c.rgb + 0.055) / 1.055, vec3<f32>(2.4));
    return vec4<f32>(select(high, low, c.rgb <= vec3<f32>(0.04045)), c.a);
}

@fragment
fn fs_main(in: VertexOutput) -> @location(0) vec4<f32> {
    let texel = textureSampleLevel(atlas, atlas_sampler, in.uv / vec2<f32>(textureDimensions(atlas)), 0.0);
    var color = srgb_to_linear(unpack4x8unorm(in.color));
    if in.kind == 0u {
        color.a *= texel.a;
    } else if in.kind == 1u {
        color = srgb_to_linear(texel);
    }
    // premultiplied, like the other pipelines' blending expects
    let cover = coverage(in.position.xy, in.clip_origin, in.clip_size, in.clip_radius);
    return vec4<f32>(color.rgb * color.a, color.a) * cover;
}
