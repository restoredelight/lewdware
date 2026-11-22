struct VertexOutput {
    @builtin(position) position: vec4<f32>,
    @location(0) uv: vec2<f32>,
}

@vertex
fn vs_main(@builtin(vertex_index) in_vertex_index: u32) -> VertexOutput {
    var out: VertexOutput;
    var pos = array<vec2<f32>, 4>(
        vec2<f32>(-1.0, 1.0),
        vec2<f32>(-1.0, -1.0),
        vec2<f32>(1.0, 1.0),
        vec2<f32>(1.0, -1.0)
    );
    var uvs = array<vec2<f32>, 4>(
        vec2<f32>(0.0, 0.0),
        vec2<f32>(0.0, 1.0),
        vec2<f32>(1.0, 0.0),
        vec2<f32>(1.0, 1.0)
    );

    out.position = vec4<f32>(pos[in_vertex_index], 0.0, 1.0);
    out.uv = uvs[in_vertex_index];
    return out;
}

@group(0) @binding(0) var t_diffuse: texture_2d<f32>;
@group(0) @binding(1) var s_diffuse: sampler;

struct WindowOptions {
    opacity: f32,
    // Non-zero when the surface is CompositeAlphaMode::PreMultiplied, in which case rgb must
    // be pre-scaled by alpha. Otherwise (PostMultiplied, or Opaque where alpha is ignored by
    // the compositor entirely) rgb is emitted straight.
    premultiply: u32,
    // Non-zero when the window was created non-transparent. Forces alpha = 1.0 in the output so
    // that compositors which ignore CompositeAlphaMode::Opaque (e.g. some X11 compositors) cannot
    // accidentally show the desktop through transparent pixels.
    force_opaque: u32,
    // Non-zero when the texture holds premultiplied alpha (egui's output, the decoration
    // overlay). Zero for straight textures (decoded images). Premultiplied texels are turned back
    // into straight colour first, so the rest of the shader has a single case to handle.
    source_premultiplied: u32,
}
@group(1) @binding(0) var<uniform> options: WindowOptions;

fn srgb_to_linear(c: vec3<f32>) -> vec3<f32> {
    return select(pow((c + vec3<f32>(0.055)) / 1.055, vec3<f32>(2.4)), c / 12.92, c <= vec3<f32>(0.04045));
}

fn linear_to_srgb(c: vec3<f32>) -> vec3<f32> {
    return select(1.055 * pow(c, vec3<f32>(1.0 / 2.4)) - vec3<f32>(0.055), c * 12.92, c <= vec3<f32>(0.0031308));
}

// Straight linear colour from a sample of a premultiplied texture. The texture was premultiplied
// in its stored (sRGB-encoded) values, and the sampler has decoded those to linear per channel,
// so the division has to happen in the encoded space.
fn unpremultiply(linear: vec3<f32>, a: f32) -> vec3<f32> {
    if a <= 0.0 {
        return vec3<f32>(0.0);
    }
    return srgb_to_linear(min(linear_to_srgb(linear) / a, vec3<f32>(1.0)));
}

@fragment
fn fs_main(in: VertexOutput) -> @location(0) vec4<f32> {
    let color = textureSample(t_diffuse, s_diffuse, in.uv);
    var rgb = color.rgb;
    if options.source_premultiplied != 0u {
        rgb = unpremultiply(rgb, color.a);
    }
    let alpha = color.a * options.opacity;
    if options.force_opaque != 0u {
        // Composite against the black clear colour and output a fully-opaque pixel.
        return vec4<f32>(rgb * alpha, 1.0);
    }
    if options.premultiply != 0u {
        return vec4<f32>(rgb * alpha, alpha);
    }
    return vec4<f32>(rgb, alpha);
}
