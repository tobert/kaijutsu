#version 450
// Lean linear-light VR room for kaijutsu-xr:
// - Calm dark dome with subtle horizon line and bearing ticks (no vection).
// - Beat-synced pulse ring at the active distance scale (1..9).
// - Crisp subtle gaze reticle fixed in head view.
// - Unmistakable warm halo when the voice mic is open; cool dim tint in calm mode.

layout(location = 0) in vec2 uv;
layout(location = 0) out vec4 outColor;

layout(push_constant) uniform Push {
    vec4 corner[4]; // TL, TR, BL, BR world ray directions (after recenter)
    vec4 origin;    // xyz: eye offset (m), w: beat phase (0..1)
    vec4 state;     // x: time (s), y: dist_m, z: calm (0..1), w: mic_open (0..1)
    vec4 head;      // head quaternion in recentered frame (x, y, z, w)
    vec4 view;      // x: bar_norm (0..1), y: eye_index, z: selected_part, w: react_flash (0..1)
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
    float react_flash = pc.view.w;

    // Base dark dome gradient (linear light; swapchain is sRGB).
    float elev = clamp(dir.y, -1.0, 1.0);
    vec3 zenith = mix(vec3(0.008, 0.011, 0.018), vec3(0.006, 0.012, 0.016), calm);
    vec3 floor_col = vec3(0.012, 0.010, 0.014);
    vec3 horizon_col = mix(vec3(0.025, 0.028, 0.036), vec3(0.018, 0.030, 0.036), calm);
    vec3 col = mix(horizon_col, elev >= 0.0 ? zenith : floor_col, smoothstep(0.0, 0.65, abs(elev)));

    // Subtle horizon ring and 30-degree bearing ticks so 3DoF orientation reads effortlessly.
    float horiz = exp(-abs(dir.y) * 160.0);
    col += vec3(0.04, 0.05, 0.065) * horiz * (1.0 - 0.35 * calm);
    float az = atan(dir.x, -dir.z);
    float tick_spacing = 3.14159265 / 6.0; // 30 deg
    float tick_dist = abs(mod(az + tick_spacing * 0.5, tick_spacing) - tick_spacing * 0.5);
    float tick_mask = exp(-tick_dist * 260.0) * smoothstep(0.045, 0.0, abs(dir.y));
    col += vec3(0.08, 0.095, 0.12) * tick_mask;

    // Floor beat ring anchored at the active distance scale (real stereo depth via eye origin).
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
            col += vec3(0.025, 0.032, 0.042) * grid_r;
        }
    }

    // Forward stand placeholder frame at dist_m showing current bar progress bar underneath.
    if (dir.z < -0.01) {
        float t = (-dist_m - eye.z) / dir.z;
        if (t > 0.0) {
            vec3 p = eye + dir * t;
            float half_w = dist_m * 0.48;
            float half_h = half_w * 0.38;
            float dx = abs(p.x) - half_w;
            float dy = abs(p.y) - half_h;
            float box_dist = length(max(vec2(dx, dy), 0.0)) + min(max(dx, dy), 0.0);
            float border = exp(-abs(box_dist) * (60.0 / dist_m));
            float inside = smoothstep(0.01, -0.01, box_dist);
            col = mix(col, col + vec3(0.014, 0.013, 0.011), inside * 0.85);
            col += mix(vec3(0.12, 0.14, 0.17), vec3(0.10, 0.22, 0.28), calm) * border * 0.55;

            // Five subtle staff lines inside the frame.
            if (inside > 0.5 && abs(p.x) < half_w * 0.88) {
                float spacing = half_h * 0.18;
                float y_rel = p.y / spacing;
                if (abs(y_rel) < 2.2) {
                    float line = exp(-abs(fract(y_rel + 0.5) - 0.5) * 24.0);
                    col += vec3(0.12, 0.13, 0.15) * line;
                }
                // Live beat cursor sweeping across the staff.
                float cursor_x = mix(-half_w * 0.85, half_w * 0.85, pc.view.x);
                float cur = exp(-abs(p.x - cursor_x) * (95.0 / dist_m)) * step(abs(p.y), half_h * 0.62);
                col += vec3(0.95, 0.32, 0.08) * cur * (1.0 - 0.5 * calm);
            }
        }
    }

    // Subtle gaze reticle + unmistakable mic-open halo in head-locked view space.
    vec3 vdir = normalize(qrotate_inv(pc.head, dir));
    float angle = acos(clamp(-vdir.z, -1.0, 1.0));
    float dot_reticle = smoothstep(0.006, 0.0025, angle);
    col = mix(col, vec3(0.55, 0.62, 0.70), dot_reticle * 0.65);

    if (mic > 0.01) {
        float pulse = 0.75 + 0.25 * sin(time * 4.5);
        float halo = exp(-abs(angle - 0.032) * 240.0);
        col += vec3(0.95, 0.30, 0.12) * halo * mic * pulse;
    }

    if (react_flash > 0.001) {
        float ring = exp(-abs(angle - mix(0.02, 0.18, 1.0 - react_flash)) * 120.0);
        col += vec3(0.32, 0.78, 0.45) * ring * react_flash * 0.8;
    }

    // Gentle exposure and clamp (stay comfortable on micro-OLED).
    col = clamp(col, 0.0, 1.0);
    outColor = vec4(col, 1.0);
}
