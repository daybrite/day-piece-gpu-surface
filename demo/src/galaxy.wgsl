// Copyright © The Daybrite Project
// SPDX-License-Identifier: MPL-2.0

// The galaxy: stars around a central mass and two orbiting satellites, simulated in a compute
// shader. Another compute pass splats each star's light into a per-pixel buffer with atomic
// adds; a full-screen pass folds that into an HDR trail buffer, and the last pass tone-maps it.
//
// The stars skip the rasterizer on purpose. Drawn as millions of tiny triangles, they make a
// tile-based GPU (every Apple GPU) store each vertex's outputs for the frame, which costs
// hundreds of megabytes at these counts; the splat costs one buffer the size of the screen.

struct Particle {
    // xyz position; w = when the star was born, in galaxy seconds (IMMORTAL for the core's).
    pos: vec4<f32>,
    // xyz velocity; w = the star's brightness, fixed at birth.
    vel: vec4<f32>,
}

// The birth time of a core star, which never dies.
const IMMORTAL: f32 = -1.0e6;

// How fast the arm pattern turns, in radians per galaxy second. The pattern turns as one piece,
// slower than the inner stars and faster than the outer ones.
const PATTERN_SPEED: f32 = 0.3;

// How quickly a young star dims, in galaxy seconds.
const YOUTH: f32 = 1.4;

struct Params {
    view_proj: mat4x4<f32>,
    // xyz position and mass of each attractor.
    attract: array<vec4<f32>, 3>,
    // xyz of the pointer's gravity well, and its strength (0 when off).
    well: vec4<f32>,
    // xyz of the last shockwave's center, and its age in seconds (negative when none).
    shock: vec4<f32>,
    // The palette: core, arm, rim, and the color hot (fast) stars shift toward.
    palette: array<vec4<f32>, 4>,
    // x = simulation step in seconds, y = simulation time, z = star count, w = spawn salt.
    sim: vec4<f32>,
    // x, y = viewport in pixels; z = glow reach in pixels; w = brightness per star.
    view: vec4<f32>,
    // x = how much of the trail buffer this frame replaces (0 to 1), y = exposure, z = 1 to
    // splat each star into one pixel rather than four.
    post: vec4<f32>,
}

@group(0) @binding(0) var<uniform> P: Params;
@group(0) @binding(1) var<storage, read_write> stars: array<Particle>;
// This frame's starlight, three fixed-point channels per pixel, summed with atomics. A fourth,
// unused channel pads each pixel to 16 bytes, the element size OpenGL ES devices without
// unaligned buffer bindings require.
struct Light {
    r: atomic<u32>,
    g: atomic<u32>,
    b: atomic<u32>,
    pad: u32,
}
@group(0) @binding(2) var<storage, read_write> light: array<Light>;
@group(1) @binding(0) var<storage, read> light_in: array<vec4<u32>>;
@group(1) @binding(1) var accum: texture_2d<f32>;

// The fixed-point scale of `light`.
const FIXED: f32 = 16384.0;

const TAU: f32 = 6.2831853;
// Softening keeps gravity finite near a mass, so close passes fling stars instead of exploding.
const SOFT: f32 = 0.08;

// --- Random numbers --------------------------------------------------------------------------

fn pcg(v: u32) -> u32 {
    let s = v * 747796405u + 2891336453u;
    let w = ((s >> ((s >> 28u) + 4u)) ^ s) * 277803737u;
    return (w >> 22u) ^ w;
}

fn rand(seed: ptr<function, u32>) -> f32 {
    *seed = pcg(*seed);
    return f32(*seed) * (1.0 / 4294967296.0);
}

fn gauss(seed: ptr<function, u32>) -> f32 {
    let u = max(rand(seed), 1e-7);
    let v = rand(seed);
    return sqrt(-2.0 * log(u)) * cos(TAU * v);
}

// --- Spawning --------------------------------------------------------------------------------

// The speed of a circular orbit at radius r around the central mass, with the same softening
// the simulation uses, so a fresh disc starts close to equilibrium.
fn orbit_speed(r: f32) -> f32 {
    let m = P.attract[0].w;
    let r2 = r * r;
    return sqrt(m * r2 / pow(r2 + SOFT, 1.5));
}

// How long star `i` of the disc lives, in galaxy seconds. Each slot keeps its lifetime from one
// generation to the next, so nothing needs storing.
fn lifetime(i: u32) -> f32 {
    return 2.5 + 5.0 * f32(pcg(i ^ 0x9e3779b9u) >> 8u) / 16777216.0;
}

// A new star for slot `i`.
//
// Spiral arms are not things that stay put: stars move through them. They last because new stars
// keep forming along them, bright and blue, and dim as they drift off and age. So disc stars are
// born on three logarithmic arms that turn as a pattern, live a few seconds, and are born again.
// Without that, the inner stars' faster orbits wind the arms into rings within seconds.
fn spawn(i: u32, salt: u32, now: f32, fresh: bool) -> Particle {
    var s = pcg(i * 9781u + salt * 6271u + 17u);
    var p: Particle;
    let core = (pcg(i * 2654435761u) & 1023u) < 140u;
    var r: f32;
    var theta: f32;
    var y: f32;
    var birth: f32;
    var glow: f32;
    if core {
        // A small, dense, round core of old stars, bright enough to glow through the disc.
        r = abs(gauss(&s)) * 0.9 + 0.02;
        theta = rand(&s) * TAU;
        y = gauss(&s) * 0.35 * exp(-r * 0.8);
        birth = IMMORTAL;
        glow = 2.6;
    } else {
        // An exponential disc that thins out toward the middle, where the core takes over.
        r = 0.25 - log(1.0 - rand(&s) * 0.985) * 2.7;
        let arm = floor(rand(&s) * 3.0);
        let spread = gauss(&s) * (0.1 + 0.3 / (r + 1.0));
        // Trailing arms: the outer end lags the rotation.
        theta = arm * (TAU / 3.0) - log(r) * 2.4 + spread + now * PATTERN_SPEED;
        y = gauss(&s) * (0.04 + 0.02 * r);
        birth = now;
        if fresh {
            // The first generation starts at every age, so they do not all die at once. Older
            // stars have had time to drift from the arm they were born on.
            let age = rand(&s) * lifetime(i);
            birth = now - age;
            theta += age * (orbit_speed(r) / r - PATTERN_SPEED);
        }
        glow = 1.0;
    }
    let pos = vec3<f32>(cos(theta) * r, y, sin(theta) * r);
    let tangent = vec3<f32>(-sin(theta), 0.0, cos(theta));
    let v = orbit_speed(r) * (0.98 + rand(&s) * 0.04);
    let jitter = vec3<f32>(gauss(&s), gauss(&s) * 0.3, gauss(&s)) * 0.03;
    p.pos = vec4<f32>(pos, birth);
    p.vel = vec4<f32>(tangent * v + jitter, glow * (0.7 + rand(&s) * 0.6));
    return p;
}

@compute @workgroup_size(256)
fn init(@builtin(global_invocation_id) id: vec3<u32>) {
    let i = id.x;
    if i >= u32(P.sim.z) {
        return;
    }
    stars[i] = spawn(i, u32(P.sim.w), P.sim.y, true);
}

// --- Simulation ------------------------------------------------------------------------------

@compute @workgroup_size(256)
fn simulate(@builtin(global_invocation_id) id: vec3<u32>) {
    let i = id.x;
    if i >= u32(P.sim.z) {
        return;
    }
    var p = stars[i];
    let dt = P.sim.x;
    var pos = p.pos.xyz;
    var vel = p.vel.xyz;
    var acc = vec3<f32>(0.0);
    for (var k = 0u; k < 3u; k = k + 1u) {
        let d = P.attract[k].xyz - pos;
        let r2 = dot(d, d) + SOFT;
        acc += d * (P.attract[k].w * inverseSqrt(r2 * r2 * r2));
    }
    if P.well.w > 0.0 {
        // The pointer's well pulls, and swirls what it pulls so the stars orbit it.
        let d = P.well.xyz - pos;
        let r2 = dot(d, d) + 0.6;
        let pull = d * (P.well.w * inverseSqrt(r2 * r2 * r2));
        let swirl = cross(vec3<f32>(0.0, 1.0, 0.0), d) * (P.well.w * 0.35 / r2);
        acc += pull + swirl;
    }
    if P.shock.w >= 0.0 && P.shock.w < 3.0 {
        // An expanding ring that shoves stars outward as it passes.
        let d = pos - P.shock.xyz;
        let dist = length(d) + 1e-4;
        let ring = P.shock.w * 7.0;
        let band = exp(-pow((dist - ring) / 0.9, 2.0));
        acc += (d / dist) * band * 40.0 * (1.0 - P.shock.w / 3.0);
    }
    vel += acc * dt;
    pos += vel * dt;
    let r = length(pos);
    let now = P.sim.y;
    let lost = r > 60.0 || r != r;
    let died = p.pos.w != IMMORTAL && now - p.pos.w > lifetime(i);
    // Stars that wander off or die are born again, so the galaxy keeps its shape.
    if lost || died {
        p = spawn(i, u32(P.sim.w) + u32(now * 240.0) + 1u, now, false);
    } else {
        p.pos = vec4<f32>(pos, p.pos.w);
        p.vel = vec4<f32>(vel, p.vel.w);
    }
    stars[i] = p;
}

// --- Stars ---------------------------------------------------------------------------------

fn palette(t: f32) -> vec3<f32> {
    let x = clamp(t, 0.0, 1.0) * 2.0;
    if x < 1.0 {
        return mix(P.palette[0].rgb, P.palette[1].rgb, x);
    }
    return mix(P.palette[1].rgb, P.palette[2].rgb, x - 1.0);
}

fn deposit(px: vec2<i32>, c: vec3<f32>) {
    let size = vec2<i32>(P.view.xy);
    if px.x < 0 || px.y < 0 || px.x >= size.x || px.y >= size.y {
        return;
    }
    let q = vec3<u32>(c * FIXED);
    if q.r + q.g + q.b == 0u {
        return;
    }
    let i = u32(px.y * size.x + px.x);
    atomicAdd(&light[i].r, q.r);
    atomicAdd(&light[i].g, q.g);
    atomicAdd(&light[i].b, q.b);
}

@compute @workgroup_size(256)
fn splat(@builtin(global_invocation_id) id: vec3<u32>) {
    let i = id.x;
    if i >= u32(P.sim.z) {
        return;
    }
    let p = stars[i];
    let clip = P.view_proj * vec4<f32>(p.pos.xyz, 1.0);
    if clip.w <= 0.05 {
        return;
    }
    let ndc = clip.xyz / clip.w;
    if abs(ndc.x) > 1.01 || abs(ndc.y) > 1.01 || ndc.z > 1.0 {
        return;
    }
    let speed = length(p.vel.xyz);
    let hot = smoothstep(1.2, 4.5, speed);
    // Young stars are bright and take the rim's color; they dim and warm as they age. A new star
    // fades in rather than popping into view.
    let age = P.sim.y - p.pos.w;
    let youth = exp(-age / YOUTH) * smoothstep(0.0, 0.3, age);
    let r = length(p.pos.xz);
    let key = clamp(0.05 + r / 16.0 + 0.85 * youth, 0.0, 1.0);
    // Nearer stars are brighter, within limits.
    let near = clamp(9.0 / clip.w, 0.7, 2.2);
    let c = mix(palette(key), P.palette[3].rgb, hot)
        * (P.view.w * p.vel.w * (0.35 + 2.2 * youth) * (1.0 + 2.0 * hot) * near);
    let at = vec2<f32>(ndc.x * 0.5 + 0.5, 0.5 - ndc.y * 0.5) * P.view.xy - 0.5;
    if P.post.z > 0.5 {
        // Dense galaxies: one pixel per star. Neighbors cover the gaps, and it costs a quarter
        // of the atomic adds.
        deposit(vec2<i32>(round(at)), c);
        return;
    }
    // Spread the star over its four nearest pixels, so it moves smoothly between them.
    let base = floor(at);
    let f = at - base;
    let b = vec2<i32>(base);
    deposit(b, c * ((1.0 - f.x) * (1.0 - f.y)));
    deposit(b + vec2<i32>(1, 0), c * (f.x * (1.0 - f.y)));
    deposit(b + vec2<i32>(0, 1), c * ((1.0 - f.x) * f.y));
    deposit(b + vec2<i32>(1, 1), c * (f.x * f.y));
}

// --- Full-screen passes ----------------------------------------------------------------------

struct ScreenOut {
    @builtin(position) clip: vec4<f32>,
    @location(0) uv: vec2<f32>,
}

@vertex
fn screen_vs(@builtin(vertex_index) v: u32) -> ScreenOut {
    // One triangle that covers the screen.
    let uv = vec2<f32>(f32((v << 1u) & 2u), f32(v & 2u));
    var out: ScreenOut;
    out.clip = vec4<f32>(uv * 2.0 - 1.0, 0.0, 1.0);
    out.uv = vec2<f32>(uv.x, 1.0 - uv.y);
    return out;
}

// Folds this frame's light into the trail buffer. The pipeline blends with the constant
// `post.x`: trail = trail * (1 - post.x) + light, and the light was already scaled by post.x.
@fragment
fn resolve_fs(in: ScreenOut) -> @location(0) vec4<f32> {
    let p = vec2<i32>(in.clip.xy);
    let i = u32(p.y * i32(P.view.x) + p.x);
    let c = vec3<f32>(light_in[i].rgb);
    return vec4<f32>(c / FIXED, 1.0);
}

fn aces(x: vec3<f32>) -> vec3<f32> {
    return clamp((x * (2.51 * x + 0.03)) / (x * (2.43 * x + 0.59) + 0.14), vec3<f32>(0.0), vec3<f32>(1.0));
}

fn load(p: vec2<i32>, size: vec2<i32>) -> vec3<f32> {
    return textureLoad(accum, clamp(p, vec2<i32>(0), size - 1), 0).rgb;
}

// Tone-maps the trail buffer onto the screen, with a soft glow from a ring of samples.
@fragment
fn composite_fs(in: ScreenOut) -> @location(0) vec4<f32> {
    // The trail buffer may be smaller than the screen: sample it bilinearly at this pixel.
    let size = vec2<i32>(textureDimensions(accum));
    let at = in.uv * vec2<f32>(size) - 0.5;
    let p = vec2<i32>(floor(at));
    let f = at - floor(at);
    var c = mix(
        mix(load(p, size), load(p + vec2<i32>(1, 0), size), f.x),
        mix(load(p + vec2<i32>(0, 1), size), load(p + vec2<i32>(1, 1), size), f.x),
        f.y,
    );
    var glow = vec3<f32>(0.0);
    let reach = max(P.view.z * 2.5, 2.0);
    for (var k = 0; k < 8; k = k + 1) {
        let a = f32(k) * (TAU / 8.0);
        let o = vec2<f32>(cos(a), sin(a));
        glow += load(p + vec2<i32>(o * reach), size);
        glow += load(p + vec2<i32>(o * reach * 2.6), size) * 0.5;
    }
    c += glow * (0.25 / 12.0);
    // A faint deep-space gradient behind the stars.
    let sky = mix(vec3<f32>(0.004, 0.006, 0.016), vec3<f32>(0.012, 0.008, 0.03), in.uv.y);
    let vignette = 1.0 - 0.35 * dot(in.uv - 0.5, in.uv - 0.5) * 2.0;
    return vec4<f32>(aces(c * P.post.y + sky) * vignette, 1.0);
}
