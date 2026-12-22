#version 450
// Linear-light VR room for kaijutsu-xr.
// Push constants stay strictly within Vulkan's 128-byte guaranteed minimum:
//   corner[0..4].xyz = TL, TR, BL, BR world ray directions (after recenter)
//   corner[0].w      = score texture aspect (width / height)
//   corner[1].w      = signed/encoded reaction ring (0 none; (0..=1] good, (1..=2] neutral, (2..=3] bad)
//   corner[2].w      = stand half-width factor (dist_m * width_scale)
//   corner[3].w      = stand y offset (m)

layout(location = 0) in vec2 uv;
layout(location = 0) out vec4 outColor;

layout(set = 0, binding = 0) uniform sampler2D scoreTex;

layout(push_constant) uniform Push {
    vec4 corner[4];
    vec4 origin;    // xyz: eye offset (m), w: beat phase (0..1)
    vec4 state;     // x: time (s), y: dist_m, z: calm (0..1), w: mic_open (0..1)
    vec4 head;      // head quaternion in recentered frame (x, y, z, w)
    vec4 cursor;    // x: u, y: v_top, z: v_bottom, w: active (0 or 1)
} pc;

vec3 qrotate_inv(vec4 q, vec3 v) {
    vec3 u = -q.xyz;
    float s = q.w;
    return 2.0 * dot(u, v) * u + (s * s - dot(u, u)) * v + 2.0 * s * cross(u, v);
}

void main() {
    vec3 top = mix(pc.corner[0].xyz, pc.corner[1].xyz, uv.x);
    vec3 bot = mix(pc.corner[2].xyz, pc.corner[3].xyz, uv.x);
    vec3 dir = normalize(mix(top, bot, uv.y));
    vec3 eye = pc.origin.xyz;

    float time = pc.state.x;
    float dist_m = max(pc.state.y, 0.6);
    float calm = pc.state.z;
    float mic = pc.state.w;
    float beat_phase = pc.origin.w;
    float beat_env = exp(-beat_phase * 4.5);
    float aspect = max(pc.corner[0].w, 0.2);
    float react_code = pc.corner[1].w;
    float width_scale = max(pc.corner[2].w, 0.4);
    float y_offset = pc.corner[3].w;

    // Base dark dome gradient (linear light; swapchain is sRGB).
    float elev = clamp(dir.y, -1.0, 1.0);
    vec3 zenith = mix(vec3(0.008, 0.011, 0.018), vec3(0.006, 0.012, 0.016), calm);
    vec3 floor_col = vec3(0.012, 0.010, 0.014);
    vec3 horizon_col = mix(vec3(0.024, 0.027, 0.036), vec3(0.018, 0.030, 0.036), calm);
    vec3 col = mix(horizon_col, elev >= 0.0 ? zenith : floor_col, smoothstep(0.0, 0.65, abs(elev)));

    // Subtle horizon ring and 30-degree bearing ticks.
    float horiz = exp(-abs(dir.y) * 160.0);
    col += vec3(0.04, 0.05, 0.065) * horiz * (1.0 - 0.35 * calm);
    float az = atan(dir.x, -dir.z);
    float tick_spacing = 3.14159265 / 6.0;
    float tick_dist = abs(mod(az + tick_spacing * 0.5, tick_spacing) - tick_spacing * 0.5);
    float tick_mask = exp(-tick_dist * 260.0) * smoothstep(0.045, 0.0, abs(dir.y));
    col += vec3(0.08, 0.095, 0.12) * tick_mask;

    // Floor beat ring anchored at dist_m.
    if (dir.y < -0.005) {
        float floor_y = -1.25;
        float t = (floor_y - eye.y) / dir.y;
        if (t > 0.0 && t < 120.0) {
            vec3 p = eye + dir * t;
            float r = length(p.xz);
            float ring = exp(-abs(r - dist_m) * 4.5);
            float grid_r = exp(-abs(fract(r / 2.0 + 0.5) - 0.5) * 42.0) * exp(-r * 0.06);
            vec3 beat_hue = mix(vec3(0.75, 0.42, 0.14), vec3(0.18, 0.42, 0.52), calm);
            col += beat_hue * ring * (0.14 + 0.45 * beat_env * (1.0 - calm));
            col += vec3(0.022, 0.028, 0.038) * grid_r;
        }
    }

    // Forward music stand panel textured directly from the engraved `lay_out` SVG.
    if (dir.z < -0.01) {
        float t = (-dist_m - eye.z) / dir.z;
        if (t > 0.0) {
            vec3 p = eye + dir * t;
            float half_w = dist_m * width_scale;
            float half_h = half_w / aspect;
            float py = p.y - y_offset;
            float dx = abs(p.x) - half_w;
            float dy = abs(py) - half_h;
            float box_dist = length(max(vec2(dx, dy), 0.0)) + min(max(dx, dy), 0.0);
            float border = exp(-abs(box_dist) * (70.0 / dist_m));
            if (box_dist <= 0.0) {
                vec2 suv = vec2(
                    (p.x + half_w) / (2.0 * half_w),
                    (half_h - py) / (2.0 * half_h)
                );
                vec3 score_rgb = texture(scoreTex, suv).rgb;
                score_rgb *= mix(1.0, 0.55, calm);
                col = score_rgb;

                // Live `lay_out` beat cursor sweeping directly over the notes.
                if (pc.cursor.w > 0.5 && suv.y >= pc.cursor.y && suv.y <= pc.cursor.z) {
                    float du = abs(suv.x - pc.cursor.x);
                    float core = smoothstep(0.0042, 0.0012, du);
                    float glow = exp(-du * 120.0) * 0.25;
                    vec3 cur_col = mix(vec3(0.95, 0.30, 0.06), vec3(0.28, 0.65, 0.78), calm);
                    col = mix(col, cur_col, clamp(core * 0.92 + glow, 0.0, 1.0));
                }
            }
            col += mix(vec3(0.18, 0.19, 0.22), vec3(0.10, 0.22, 0.28), calm) * border * 0.45;
        }
    }

    // Reticle, mic-open halo, and reaction ring anchored at stand depth (`dist_m`)
    // along the head-forward ray so both eyes converge cleanly without diplopia.
    vec3 head_fwd = qrotate_inv(vec4(-pc.head.xyz, pc.head.w), vec3(0.0, 0.0, -1.0));
    float denom = dot(dir, head_fwd);
    if (denom > 0.1) {
        float t_ret = dist_m / denom;
        vec3 target = head_fwd * dist_m;
        vec3 hit = eye + dir * t_ret;
        // Angular offset as seen from the stand-depth convergence point.
        float angle = length(hit - target) / dist_m;
        float dot_reticle = smoothstep(0.0055, 0.0022, angle);
        col = mix(col, vec3(0.55, 0.62, 0.70), dot_reticle * 0.55);

        if (mic > 0.01) {
            float pulse = 0.75 + 0.25 * sin(time * 4.5);
            float halo = exp(-abs(angle - 0.032) * 240.0);
            col += vec3(0.95, 0.30, 0.12) * halo * mic * pulse;
        }

        if (react_code > 0.001) {
            float flash = fract(react_code);
            if (flash == 0.0) { flash = 1.0; }
            vec3 rcol = vec3(0.32, 0.78, 0.45); // :) good
            if (react_code > 2.001) {
                rcol = vec3(0.90, 0.28, 0.24); // :( bad
            } else if (react_code > 1.001) {
                rcol = vec3(0.88, 0.68, 0.24); // :| neutral
            }
            float ring = exp(-abs(angle - mix(0.02, 0.18, 1.0 - flash)) * 120.0);
            col += rcol * ring * flash * 0.8;
        }
    }

    col = clamp(col, 0.0, 1.0);
    outColor = vec4(col, 1.0);
}
