//! The colour combiner, `(A - B) * C + D` per channel group per cycle, and
//! WGSL generated from its settings.

use std::fmt::Write;

/// Decoded `SETCOMBINE` settings: for each of the two cycles, the colour
/// inputs `[a, b, c, d]` and the alpha inputs `[a, b, c, d]`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct Combiner {
    /// Colour inputs `[a, b, c, d]` of cycle 0 and cycle 1.
    pub color: [[u8; 4]; 2],
    /// Alpha inputs `[a, b, c, d]` of cycle 0 and cycle 1.
    pub alpha: [[u8; 4]; 2],
}

// Field positions in the 56 bits of a SETCOMBINE command, as
// (cycle, slot) -> (shift, width). Shifts count from bit 0 of the u64
// `(w0 & 0xFFFFFF) << 32 | w1`.
const COLOR: [[(u32, u32); 4]; 2] = [
    [(52, 4), (28, 4), (47, 5), (15, 3)],
    [(37, 4), (24, 4), (32, 5), (6, 3)],
];
const ALPHA: [[(u32, u32); 4]; 2] = [
    [(44, 3), (12, 3), (41, 3), (9, 3)],
    [(21, 3), (3, 3), (18, 3), (0, 3)],
];

impl Combiner {
    /// Decode the raw `SETCOMBINE` bits (`(w0 & 0xFFFFFF) << 32 | w1`).
    pub fn from_raw(raw: u64) -> Self {
        let f = |(sh, w): (u32, u32)| ((raw >> sh) & ((1 << w) - 1)) as u8;
        Self {
            color: COLOR.map(|c| c.map(f)),
            alpha: ALPHA.map(|c| c.map(f)),
        }
    }

    /// Encode back into the raw `SETCOMBINE` bits; the inverse of
    /// [`Combiner::from_raw`].
    pub const fn to_raw(self) -> u64 {
        let mut raw = 0u64;
        let mut cyc = 0;
        while cyc < 2 {
            let mut slot = 0;
            while slot < 4 {
                let (sh, w) = COLOR[cyc][slot];
                raw |= (self.color[cyc][slot] as u64 & ((1 << w) - 1)) << sh;
                let (sh, w) = ALPHA[cyc][slot];
                raw |= (self.alpha[cyc][slot] as u64 & ((1 << w) - 1)) << sh;
                slot += 1;
            }
            cyc += 1;
        }
        raw
    }

    /// Whether the cycles that run read texel 1 (colour or alpha): the draw
    /// blends two textures, as detail-textured floors do.
    pub fn reads_texel1(self, two_cycle: bool) -> bool {
        let cycles: &[usize] = if two_cycle { &[0, 1] } else { &[1] };
        cycles.iter().any(|&c| {
            self.color[c].contains(&TEXEL1)
                || self.color[c][2] == TEXEL1_ALPHA
                || self.alpha[c].contains(&TEXEL1)
        })
    }

    /// The same settings in both cycles.
    pub const fn both(color: [u8; 4], alpha: [u8; 4]) -> Self {
        Self {
            color: [color, color],
            alpha: [alpha, alpha],
        }
    }
}

// Input codes used by the built-in combiners below.
const PRIM: u8 = 3;
const TEXEL0: u8 = 1;
/// Texel 1, in any colour or alpha slot.
const TEXEL1: u8 = 2;
/// Texel 1's alpha, in colour slot C only.
const TEXEL1_ALPHA: u8 = 9;
const ZERO_A: u8 = 15;
const ZERO_C: u8 = 31;
const ZERO_D: u8 = 7;

/// Combiner settings that output one input unchanged.
const fn pass(input: u8) -> u64 {
    Combiner::both(
        [ZERO_A, ZERO_A, ZERO_C, input],
        [ZERO_D, ZERO_D, ZERO_D, input],
    )
    .to_raw()
}

/// Outputs the primitive colour; used for fill rectangles.
pub(crate) const PRIM_ONLY: u64 = pass(PRIM);
/// Outputs texel 0; used for copy-mode texture rectangles.
pub(crate) const TEXEL0_ONLY: u64 = pass(TEXEL0);

/// [`ShaderKey::alpha_test`]: no alpha test.
pub(crate) const ALPHA_TEST_NONE: u8 = 0;
/// [`ShaderKey::alpha_test`]: discard below the blend colour's alpha.
pub(crate) const ALPHA_TEST_COMPARE: u8 = 1;
/// [`ShaderKey::alpha_test`]: discard below one half (texture edge).
pub(crate) const ALPHA_TEST_EDGE: u8 = 2;
/// [`ShaderKey::alpha_test`]: both, discard below the larger.
pub(crate) const ALPHA_TEST_BOTH: u8 = 3;

/// Everything that changes the generated fragment shader.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(crate) struct ShaderKey {
    pub combine: u64,
    pub two_cycle: bool,
    /// One of the `ALPHA_TEST_*` values.
    pub alpha_test: u8,
    pub flat: bool,
    /// Magnified textures keep crisp texel edges (see [`shader`]).
    pub sharp: bool,
    /// The first blender cycle mixes in the fog colour by shade alpha (the
    /// fog factor), as the games' fogged surfaces do.
    pub fog: bool,
}

fn color_input(slot: usize, code: u8) -> &'static str {
    match (slot, code) {
        (_, 0) => "comb.rgb",
        (_, 1) => "t0.rgb",
        (_, 2) => "t1.rgb",
        (_, 3) => "u.prim.rgb",
        (_, 4) => "shade.rgb",
        (_, 5) => "u.env.rgb",
        (0, 6) | (3, 6) => "vec3f(1.0)",
        (0, 7) => "vec3f(noise)",
        (2, 7) => "vec3f(comb.a)",
        (2, 8) => "vec3f(t0.a)",
        (2, 9) => "vec3f(t1.a)",
        (2, 10) => "vec3f(u.prim.a)",
        (2, 11) => "vec3f(shade.a)",
        (2, 12) => "vec3f(u.env.a)",
        (2, 14) => "vec3f(u.misc.x)",
        (2, 15) => "vec3f(u.misc.y)",
        // Chroma key, K4 and LOD fraction: zero.
        // shortcut: LOD fraction is zero (no mipmapping); add it with mipmaps.
        _ => "vec3f(0.0)",
    }
}

fn alpha_input(slot: usize, code: u8) -> &'static str {
    match (slot, code) {
        (2, 0) => "0.0", // LOD fraction
        (_, 0) => "comb.a",
        (_, 1) => "t0.a",
        (_, 2) => "t1.a",
        (_, 3) => "u.prim.a",
        (_, 4) => "shade.a",
        (_, 5) => "u.env.a",
        (2, 6) => "u.misc.x",
        (_, 6) => "1.0",
        _ => "0.0",
    }
}

/// WGSL for one combiner setting: vertex stage `vs`, fragment stage `fs`.
///
/// One-cycle mode uses the second cycle's settings, as the hardware does;
/// two-cycle mode runs the first cycle, then the second with its output as
/// `COMBINED`.
pub fn fragment_shader(combine: u64, two_cycle: bool) -> String {
    shader(
        ShaderKey {
            combine,
            two_cycle,
            alpha_test: ALPHA_TEST_NONE,
            flat: false,
            sharp: false,
            fog: false,
        },
        1,
    )
}

/// Vertex flag: the position is in object space, for the shader to move to
/// clip space with its transform; without it the vertex is already final
/// (moved on the CPU).
pub(crate) const VF_RAW: u32 = 1;
/// Vertex flag: the shade alpha becomes the fog factor from the depth.
pub(crate) const VF_FOG: u32 = 2;
/// Vertex flag: part of a backdrop or overlay, not narrowed in widescreen.
pub(crate) const VF_BACKDROP: u32 = 4;
/// Vertex flag: a background rectangle stretched across the pixel span in
/// `extra.zw`.
pub(crate) const VF_STRETCH: u32 = 8;

/// The vertex stage. A raw vertex (`VF_RAW`) is moved to clip space here:
/// its transform (`xf`, a window of `transforms` from `u.misc.w` on), the
/// flat-depth clamp, the fog factor (multiplier and offset in `extra.xy`)
/// and the widescreen step: stretched (`VF_STRETCH`), kept (`VF_BACKDROP`),
/// or narrowed by `u.misc.z` and shifted by `extra.z` (a HUD piece). The
/// operations follow the CPU path's order so both round alike.
fn vertex_stage(transforms: u32) -> String {
    format!(
        "struct Xf {{ m: mat4x4f, flat: vec4f }}
@group(0) @binding(1) var<uniform> xf: array<Xf, {transforms}>;

@vertex
fn vs(@location(0) pos: vec4f, @location(1) color: vec4f, @location(2) uv0: vec2f, @location(3) uv1: vec2f, @location(4) extra: vec4f, @location(5) info: vec2u) -> VOut {{
    if ((info.y & {VF_RAW}u) == 0u) {{
        return VOut(pos, color, uv0, uv1);
    }}
    let t = xf[info.x - u32(u.misc.w)];
    var p = t.m[0] * pos.x + t.m[1] * pos.y + t.m[2] * pos.z + t.m[3];
    if (t.flat.x != 0.0 && p.w > 0.0) {{
        p.z = clamp(p.z, 0.0, p.w);
    }}
    var c = color;
    if ((info.y & {VF_FOG}u) != 0u && p.w > 0.0) {{
        // Back from wgpu's 0 to 1 depth to the console's -1 to 1.
        let z = 2.0 * p.z / p.w - 1.0;
        c.a = clamp(z * extra.x + extra.y, 0.0, 255.0) / 255.0;
    }}
    if ((info.y & {VF_STRETCH}u) != 0u) {{
        p.x = 2.0 * (pos.x - extra.z) / (extra.w - extra.z) - 1.0;
    }} else if ((info.y & {VF_BACKDROP}u) == 0u) {{
        p.x = p.x / u.misc.z + extra.z * p.w;
    }}
    return VOut(p, c, uv0, uv1);
}}
"
    )
}

/// WGSL for one combiner setting, with room for `transforms` transforms
/// in the vertex stage's window.
pub(crate) fn shader(key: ShaderKey, transforms: u32) -> String {
    let c = Combiner::from_raw(key.combine);
    let interp = if key.flat { "@interpolate(flat)" } else { "" };
    let sample = if key.sharp { "sharp" } else { "textureSample" };
    let vertex = vertex_stage(transforms);
    let mut s = format!(
        "// misc: prim LOD, K5, widescreen narrowing, first transform of the window.
struct U {{ prim: vec4f, env: vec4f, blend: vec4f, misc: vec4f, fog: vec4f }}
@group(0) @binding(0) var<uniform> u: U;
@group(1) @binding(0) var tex0: texture_2d<f32>;
@group(1) @binding(1) var smp0: sampler;
@group(1) @binding(2) var tex1: texture_2d<f32>;
@group(1) @binding(3) var smp1: sampler;

struct VOut {{
    // Invariant: each combiner has its own vertex shader, and the same
    // geometry must land at the same depth in all of them.
    @builtin(position) @invariant pos: vec4f,
    @location(0) {interp} color: vec4f,
    @location(1) uv0: vec2f,
    @location(2) uv1: vec2f,
}}

{vertex}
// Sharp sampling: inside a magnified texel the colour stays flat and the
// blend between texels narrows to one screen pixel, so low resolution
// textures stay crisp when upscaled, with smooth edges instead of the
// jagged shimmer of point sampling. Minified textures sample as usual
// (same mip choice).
fn sharp(t: texture_2d<f32>, s: sampler, uv: vec2f) -> vec4f {{
    let size = vec2f(textureDimensions(t, 0));
    let texel = uv * size;
    // The nearest edge between two texels (texel centres sit at .5).
    let seam = floor(texel + 0.5);
    let per_px = max(fwidth(texel), vec2f(1e-6));
    // Blend over one screen pixel (never wider than plain filtering).
    let k = max(vec2f(1.0) / per_px, vec2f(1.0));
    let o = clamp((texel - seam) * k, vec2f(-0.5), vec2f(0.5));
    return textureSampleGrad(t, s, (seam + o) / size, dpdx(uv), dpdy(uv));
}}

@fragment
fn fs(v: VOut) -> @location(0) vec4f {{
    let shade = v.color;
    let t0 = {sample}(tex0, smp0, v.uv0);
    let t1 = {sample}(tex1, smp1, v.uv1);
    let noise = fract(sin(dot(v.pos.xy, vec2f(12.9898, 78.233))) * 43758.5453);
    var comb = vec4f(0.0);
"
    );
    let cycles: &[usize] = if key.two_cycle { &[0, 1] } else { &[1] };
    for &cyc in cycles {
        let [a, b, cc, d] = [0, 1, 2, 3].map(|k| color_input(k, c.color[cyc][k]));
        let [aa, ab, ac, ad] = [0, 1, 2, 3].map(|k| alpha_input(k, c.alpha[cyc][k]));
        let _ = writeln!(
            s,
            "    comb = clamp(vec4f(({a} - {b}) * {cc} + {d}, ({aa} - {ab}) * {ac} + {ad}), vec4f(0.0), vec4f(1.0));"
        );
    }
    match key.alpha_test {
        ALPHA_TEST_COMPARE => s.push_str("    if (comb.a < u.blend.a) { discard; }\n"),
        ALPHA_TEST_EDGE => s.push_str("    if (comb.a < 0.5) { discard; }\n"),
        ALPHA_TEST_BOTH => s.push_str("    if (comb.a < max(u.blend.a, 0.5)) { discard; }\n"),
        _ => {}
    }
    if key.fog {
        s.push_str("    comb = vec4f(mix(comb.rgb, u.fog.rgb, shade.a), comb.a);\n");
    }
    s.push_str("    return comb;\n}\n");
    s
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn raw_round_trip() {
        let c = Combiner {
            color: [[1, 2, 3, 4], [5, 6, 7, 0]],
            alpha: [[1, 2, 3, 4], [5, 6, 7, 0]],
        };
        assert_eq!(Combiner::from_raw(c.to_raw()), c);
        assert_eq!(c.to_raw() >> 56, 0);
    }

    #[test]
    fn builtins_pass_one_input() {
        let p = Combiner::from_raw(PRIM_ONLY);
        assert_eq!(p.color[1], [15, 15, 31, 3]);
        assert_eq!(p.alpha[1], [7, 7, 7, 3]);
        assert!(shader(
            ShaderKey {
                combine: PRIM_ONLY,
                two_cycle: false,
                alpha_test: ALPHA_TEST_NONE,
                flat: false,
                sharp: false,
                fog: false,
            },
            1
        )
        .contains("(vec3f(0.0) - vec3f(0.0)) * vec3f(0.0) + u.prim.rgb"));
    }

    #[test]
    fn modulate_texture_by_shade() {
        // (TEXEL0 - 0) * SHADE + 0, alpha the same.
        let raw = Combiner::both([1, 15, 4, 7], [1, 7, 4, 7]).to_raw();
        let s = fragment_shader(raw, false);
        assert!(s.contains("(t0.rgb - vec3f(0.0)) * shade.rgb + vec3f(0.0)"));
        assert!(s.contains("(t0.a - 0.0) * shade.a + 0.0"));
    }

    #[test]
    fn texel1_is_read_from_the_cycles_that_run() {
        let none = Combiner::both([ZERO_A, ZERO_A, ZERO_C, PRIM], [ZERO_D; 4]);
        let mut alpha_c = none;
        alpha_c.color[1][2] = TEXEL1_ALPHA;
        assert!(alpha_c.reads_texel1(false), "texel 1 alpha as colour C");
        let mut alpha_only = none;
        alpha_only.alpha[1][3] = TEXEL1;
        assert!(alpha_only.reads_texel1(false), "texel 1 in alpha only");
        let mut first_cycle = none;
        first_cycle.color[0][0] = TEXEL1;
        assert!(
            !first_cycle.reads_texel1(false),
            "one cycle runs cycle 1 only"
        );
        assert!(first_cycle.reads_texel1(true), "two cycles run both");
        assert!(!none.reads_texel1(true));
    }

    #[test]
    fn k5_is_a_factor_from_the_uniforms() {
        // (SHADE - ENV) * K5 + PRIM.
        let raw = Combiner::both([4, 5, 15, 3], [7, 7, 7, 4]).to_raw();
        let s = fragment_shader(raw, false);
        assert!(s.contains("(shade.rgb - u.env.rgb) * vec3f(u.misc.y) + u.prim.rgb"));
    }
}
