#version 450
// Linear-light VR room for kaijutsu-xr.
// Push constants stay strictly within Vulkan's 128-byte guaranteed minimum:
//   corner[0..4].xyz = TL, TR, BL, BR unnormalized world rays on z = -1 plane
//   corner[0].w      = score texture aspect (width / height)
//   corner[1].w      = encoded reaction ring (0 none; (0..=1] good, (1..=2] neutral, (2..=3] bad)
//   corner[2].w      = stand width factor (half_w = dist_m * width_scale)
//   corner[3].w      = stand y offset (m)

layout(location = 0) in vec2 uv;
layout(location = 0) out vec4 outColor;

layout(set = 0, binding = 0) uniform sampler2D scoreTex;

struct GpuBuddy {
    vec4 body_rgb_act;  // xyz: linear body color, w: activity (0=Idle, 1=Running, 2=Waiting)
    vec4 accent_rgb_az; // xyz: accent color, w: azimuth rad (0 = straight -z)
    vec4 shape;         // x: belly, y: head, z: snout, w: tail
    vec4 face;          // x: spike_count, y: eye_spacing, z: eye_size, w: has_tie (0/1)
};

layout(std430, set = 0, binding = 1) readonly buffer Roster {
    uvec4 meta; // x: active buddy count (<= 8), y: bubble active (0/1), z: float bits bubble aspect
    GpuBuddy buddies[8];
} roster;

layout(set = 0, binding = 2) uniform sampler2D bubbleTex;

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

// ── Cute Spore-like SDF buddy (inspired by kaibo's dino mascot) ──────────────

float smin(float a, float b, float k) {
    float h = max(k - abs(a - b), 0.0) / k;
    return min(a, b) - h * h * k * 0.25;
}

float sdCapsule(vec3 p, vec3 a, vec3 b, float r) {
    vec3 pa = p - a, ba = b - a;
    float h = clamp(dot(pa, ba) / dot(ba, ba), 0.0, 1.0);
    return length(pa - ba * h) - r;
}

float sdEllipsoid(vec3 p, vec3 r) {
    float k0 = length(p / r);
    float k1 = length(p / (r * r));
    return k0 * (k0 - 1.0) / max(k1, 1e-4);
}

float sdRoundCone(vec3 p, vec3 a, vec3 b, float r1, float r2) {
    vec3 ba = b - a;
    float l2 = dot(ba, ba);
    float rr = r1 - r2;
    float a2 = l2 - rr * rr;
    float il2 = 1.0 / max(l2, 1e-5);
    vec3 pa = p - a;
    float y = dot(pa, ba);
    float z = y - l2;
    vec3 xvec = pa * l2 - ba * y;
    float x2 = dot(xvec, xvec);
    float y2 = y * y * l2;
    float z2 = z * z * l2;
    float k = sign(rr) * rr * rr * x2;
    if (sign(z) * a2 * z2 > k) return sqrt(x2 + z2) * il2 - r2;
    if (sign(y) * a2 * y2 < k) return sqrt(x2 + y2) * il2 - r1;
    return (sqrt(x2 * a2 * il2) + y * rr) * il2 - r1;
}

// Returns vec2(distance, material_id):
//   0 = body, 1 = glossy dark eyes, 2 = cream tie/teeth,
//   3 = rosy cheeks, 4 = soft parchment thought bubbles
vec2 buddyMap(
    vec3 p,
    float time,
    float beat_env,
    float calm,
    float mic,
    float phase,
    float activity,
    vec4 shape,
    vec4 face
) {
    float running = step(0.5, activity) * (1.0 - step(1.5, activity));
    float waiting = step(1.5, activity);
    float t_local = time + phase * 6.2831853;

    // Gentle breathing + beat bounce (energized when Running, softer during calm).
    float breath_rate = mix(mix(2.0, 3.1, running), 0.9, calm);
    float breath = sin(t_local * breath_rate) * mix(0.02, 0.032, running);
    float bounce_amp = mix(0.045, 0.085, running);
    float bounce = beat_env * bounce_amp * (1.0 - calm);
    p.y -= bounce;
    if (running > 0.5) {
        // Subtle attentive lean-in toward the wearer while actively working.
        p.z += (p.y + 0.35) * 0.14 * (1.0 - calm);
    } else if (waiting > 0.5) {
        // Gentle side-to-side sway when waiting on input.
        p.x += sin(t_local * 1.4) * (p.y + 0.35) * 0.09;
    }
    float sq = 1.0 + breath + bounce * 0.45;
    p.y /= sq;
    p.xz *= sqrt(sq);

    float belly_s = max(shape.x, 0.7);
    float head_s = max(shape.y, 0.7);
    float snout_s = max(shape.z, 0.65);
    float tail_s = max(shape.w, 0.5);

    // Chubby bean body + head smoothly blended together.
    float belly = sdEllipsoid(p - vec3(0.0, -0.06, 0.0), vec3(0.36, 0.40, 0.34) * belly_s);
    float head = sdEllipsoid(p - vec3(0.0, 0.25, 0.06), vec3(0.32, 0.29, 0.30) * head_s);
    float body = smin(belly, head, 0.16);

    // Cozy snout bump so the smile reads clearly in 3D.
    float snout = sdEllipsoid(
        p - vec3(0.0, 0.21, 0.22 + (snout_s - 1.0) * 0.05),
        vec3(0.24, 0.15, 0.19 * snout_s)
    );
    body = smin(body, snout, 0.11);

    // Swept dino tail behind (-z).
    float tail = sdRoundCone(
        p,
        vec3(0.0, -0.22, -0.18),
        vec3(0.0, -0.28, -0.18 - 0.44 * tail_s),
        0.21,
        0.07
    );
    body = smin(body, tail, 0.14);

    // Cute stubby arms tucked forward.
    vec3 pa = vec3(abs(p.x), p.y, p.z);
    float arm = sdCapsule(pa, vec3(0.28 * belly_s, -0.02, 0.14), vec3(0.23 * belly_s, -0.11, 0.29), 0.072);
    body = smin(body, arm, 0.08);

    // Little round feet resting underneath.
    float foot = sdEllipsoid(pa - vec3(0.16, -0.43, 0.07), vec3(0.12, 0.075, 0.15));
    body = smin(body, foot, 0.07);

    // Crest spikes on top of the head + tail spikes driven by avatar spike_count.
    float spikes = face.x;
    if (spikes >= 0.5) {
        float sp1 = sdRoundCone(p, vec3(0.0, 0.25 + 0.24 * head_s, 0.08), vec3(0.0, 0.25 + 0.40 * head_s, 0.05), 0.075, 0.022);
        body = smin(body, sp1, 0.05);
    }
    if (spikes >= 1.5) {
        float sp2 = sdRoundCone(p, vec3(0.0, 0.25 + 0.20 * head_s, -0.07), vec3(0.0, 0.25 + 0.34 * head_s, -0.12), 0.068, 0.020);
        float tsp1 = sdRoundCone(p, vec3(0.0, -0.14, -0.22 - 0.18 * tail_s), vec3(0.0, -0.03, -0.26 - 0.18 * tail_s), 0.052, 0.016);
        body = smin(body, sp2, 0.05);
        body = smin(body, tsp1, 0.04);
    }
    if (spikes >= 2.5) {
        float sp3 = sdRoundCone(p, vec3(0.0, 0.25 + 0.11 * head_s, -0.20), vec3(0.0, 0.25 + 0.23 * head_s, -0.27), 0.060, 0.018);
        body = smin(body, sp3, 0.05);
    }
    if (spikes >= 3.5) {
        float tsp2 = sdRoundCone(p, vec3(0.0, -0.18, -0.24 - 0.28 * tail_s), vec3(0.0, -0.09, -0.28 - 0.28 * tail_s), 0.044, 0.014);
        body = smin(body, tsp2, 0.04);
    }

    // Smile groove carved into the snout.
    float snout_front = 0.365 + (snout_s - 1.0) * 0.16;
    float smile_y = 0.165 + (p.x * p.x) * 1.15;
    float smile = length(vec3(clamp(abs(p.x) - 0.14, 0.0, 1.0), p.y - smile_y, p.z - snout_front)) - 0.022;
    body = max(body, -smile * 0.75);

    vec2 res = vec2(body, 0.0);

    // Optional tiny cream chest tie (classic kaibo nod!).
    if (face.w > 0.5) {
        float tie_z = 0.335 * belly_s;
        float knot = sdEllipsoid(p - vec3(0.0, 0.03, tie_z), vec3(0.042, 0.036, 0.028));
        float blade = sdRoundCone(p, vec3(0.0, 0.00, tie_z + 0.005), vec3(0.0, -0.18, tie_z + 0.02), 0.026, 0.050);
        float tie = smin(knot, blade, 0.02);
        if (tie < res.x) res = vec2(tie, 2.0);
    }

    // Two tiny cute top teeth peeking out of the smile.
    float tooth = sdRoundCone(pa, vec3(0.062, 0.175, snout_front + 0.01), vec3(0.062, 0.145, snout_front + 0.007), 0.020, 0.006);
    if (tooth < res.x) res = vec2(tooth, 2.0);

    // Tall glossy vertical-oval eyes with occasional blink (sleepier in calm).
    float blink_phase = mod(t_local, 4.3);
    float blink = smoothstep(0.0, 0.06, blink_phase) * (1.0 - smoothstep(0.06, 0.14, blink_phase));
    float eye_s = max(face.z, 0.7);
    float eye_open = mix(mix(0.088 * eye_s, 0.018, blink), 0.024, calm);
    float eye_z = 0.255 + 0.05 * head_s;
    float eyes = sdEllipsoid(pa - vec3(face.y, 0.315, eye_z), vec3(0.044 * eye_s, eye_open, 0.040 * eye_s));
    if (eyes < res.x) res = vec2(eyes, 1.0);

    // Soft rosy cheek puffs (brighten gently when mic is listening).
    float cheek = sdEllipsoid(pa - vec3(face.y + 0.09, 0.215, eye_z - 0.04), vec3(0.058, 0.038, 0.034));
    if (cheek < res.x) res = vec2(cheek, 3.0);

    // Drifting thought bubbles rising lazily from above the crest (faster when Running).
    float b_speed = mix(mix(0.18, 0.42, running), 0.08, calm);
    float bt = t_local * b_speed;
    float t1 = fract(bt);
    float t2 = fract(bt + 0.34);
    float t3 = fract(bt + 0.67);
    float b_scale = mix(mix(0.75, 1.15, running), 0.55, calm) * mix(1.0, 1.25, mic);
    float b1 = length(p - vec3(0.26 + sin(t_local * 1.1) * 0.04, 0.64 + t1 * 0.52, 0.05)) - (0.048 + 0.022 * sin(t1 * 3.14159)) * b_scale;
    float b2 = length(p - vec3(0.36 + cos(t_local * 0.9) * 0.05, 0.66 + t2 * 0.66, 0.08)) - (0.072 + 0.034 * sin(t2 * 3.14159)) * b_scale;
    float b3 = length(p - vec3(0.46 + sin(t_local * 0.7) * 0.06, 0.70 + t3 * 0.80, 0.04)) - (0.105 + 0.045 * sin(t3 * 3.14159)) * b_scale;
    float bubbles = min(b1, min(b2, b3));
    if (bubbles < res.x) res = vec2(bubbles, 4.0);

    return res;
}

vec3 buddyNormal(
    vec3 p,
    float time,
    float beat_env,
    float calm,
    float mic,
    float phase,
    float activity,
    vec4 shape,
    vec4 face
) {
    const float e = 0.0028;
    vec2 k = vec2(1.0, -1.0);
    return normalize(
        k.xyy * buddyMap(p + k.xyy * e, time, beat_env, calm, mic, phase, activity, shape, face).x +
        k.yyx * buddyMap(p + k.yyx * e, time, beat_env, calm, mic, phase, activity, shape, face).x +
        k.yxy * buddyMap(p + k.yxy * e, time, beat_env, calm, mic, phase, activity, shape, face).x +
        k.xxx * buddyMap(p + k.xxx * e, time, beat_env, calm, mic, phase, activity, shape, face).x
    );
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

    // Forward curved music stand arc at `dist_m`, textured from the engraved `lay_out` SVG.
    // Using a gentle cylindrical arc keeps outer bars equidistant from the eyes and
    // leaves room around the periphery for the conductor/ensemble horizon.
    float stand_t = 1e9;
    float arc_half_ang = atan(width_scale);
    float half_w = dist_m * width_scale;
    float horiz_len = length(dir.xz);
    if (horiz_len > 0.01) {
        // Intersect ray with cylinder x^2 + z^2 = dist_m^2 in the eye's recentered frame.
        float a_cyl = dot(dir.xz, dir.xz);
        float b_cyl = 2.0 * dot(eye.xz, dir.xz);
        float c_cyl = dot(eye.xz, eye.xz) - dist_m * dist_m;
        float disc_cyl = b_cyl * b_cyl - 4.0 * a_cyl * c_cyl;
        if (disc_cyl > 0.0) {
            float t_cyl = (-b_cyl + sqrt(disc_cyl)) / (2.0 * a_cyl);
            if (t_cyl > 0.0) {
                vec3 p = eye + dir * t_cyl;
                float hit_az = atan(p.x, -p.z);
                float arc_x = hit_az * dist_m;
                float arc_half_w = arc_half_ang * dist_m;
                float half_h = arc_half_w / aspect;
                float py = p.y - y_offset;
                float dx = abs(arc_x) - arc_half_w;
                float dy = abs(py) - half_h;
                float box_dist = length(max(vec2(dx, dy), 0.0)) + min(max(dx, dy), 0.0);
                float border = exp(-abs(box_dist) * (70.0 / dist_m));
                if (box_dist <= 0.0) {
                    stand_t = t_cyl;
                    vec2 suv = vec2(
                        (arc_x + arc_half_w) / (2.0 * arc_half_w),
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
                // Faint panoramic timeline rails extending past the focused score arc
                // to hint at past (left) and upcoming (right) music out in space.
                if (abs(hit_az) > arc_half_ang && abs(hit_az) < 1.35) {
                    float rail_y = exp(-abs(abs(py) - half_h * 0.72) * 32.0);
                    float tick_bar = exp(-abs(fract(hit_az * 10.0) - 0.5) * 40.0)
                        * smoothstep(half_h * 0.72, half_h * 0.64, abs(py));
                    float fade = smoothstep(1.35, arc_half_ang + 0.06, abs(hit_az));
                    col += mix(vec3(0.08, 0.11, 0.15), vec3(0.05, 0.10, 0.13), calm)
                        * (rail_y * 0.65 + tick_bar * 0.35) * fade;
                }
                col += mix(vec3(0.18, 0.19, 0.22), vec3(0.10, 0.22, 0.28), calm) * border * 0.45;

                // Crisp thought-bubble whisper / choices card floating gently above the score arc.
                if (roster.meta.y != 0u) {
                    float bub_aspect = max(uintBitsToFloat(roster.meta.z), 1.0);
                    float bub_half_ang = 0.24;
                    float bub_half_w = bub_half_ang * dist_m;
                    float bub_half_h = bub_half_w / bub_aspect;
                    float bub_y = y_offset + half_h + bub_half_h + 0.18 * (dist_m / 6.8);
                    float bdx = abs(arc_x) - bub_half_w;
                    float bdy = abs(p.y - bub_y) - bub_half_h;
                    float bdist = length(max(vec2(bdx, bdy), 0.0)) + min(max(bdx, bdy), 0.0);
                    if (bdist <= 0.0) {
                        vec2 buv = vec2(
                            (arc_x + bub_half_w) / (2.0 * bub_half_w),
                            (bub_half_h - (p.y - bub_y)) / (2.0 * bub_half_h)
                        );
                        vec4 btex = texture(bubbleTex, buv);
                        col = mix(col, btex.rgb * mix(1.0, 0.6, calm), btex.a);
                        stand_t = min(stand_t, t_cyl);
                    }
                }
            }
        }
    }

    // Raymarch the live ensemble arc of Spore-y SDF buddies (up to 8).
    // Tight bounding-sphere early-out keeps rays that miss virtually free.
    uint buddy_count = min(roster.meta.x, 8u);
    float buddy_scale = max(dist_m * 0.16, 0.28);
    float buddy_dist = dist_m * 0.98;
    float bound_r = buddy_scale * 2.25;
    float best_t = stand_t;
    bool hit_any_buddy = false;
    vec3 best_bcol = vec3(0.0);

    for (uint bi = 0u; bi < buddy_count; bi++) {
        GpuBuddy bd = roster.buddies[bi];
        float b_az = bd.accent_rgb_az.w;
        float b_act = bd.body_rgb_act.w;
        float b_waiting = step(1.5, b_act);
        float b_running = step(0.5, b_act) * (1.0 - b_waiting);
        float b_phase = fract(float(bi) * 0.371 + 0.13);

        vec3 buddy_center = vec3(sin(b_az) * buddy_dist, -0.12, -cos(b_az) * buddy_dist);
        vec3 oc = eye - buddy_center;
        float proj = dot(oc, dir);
        float disc = proj * proj - (dot(oc, oc) - bound_r * bound_r);
        if (disc <= 0.0) continue;

        float t_near = max(-proj - sqrt(disc), 0.0);
        float t_far = min(-proj + sqrt(disc), best_t);
        if (t_near >= t_far) continue;

        float ca = cos(b_az);
        float sa = sin(b_az);
        float t = t_near;
        float hit_mat = -1.0;
        vec3 hit_lp = vec3(0.0);
        for (int i = 0; i < 44; i++) {
            vec3 wp = eye + dir * t - buddy_center;
            vec3 lp = vec3(ca * wp.x + sa * wp.z, wp.y, -sa * wp.x + ca * wp.z) / buddy_scale;
            vec2 d = buddyMap(lp, time, beat_env, calm, mic, b_phase, b_act, bd.shape, bd.face);
            if (d.x < 0.0045) {
                hit_mat = d.y;
                hit_lp = lp;
                break;
            }
            t += d.x * buddy_scale;
            if (t > t_far) break;
        }
        if (hit_mat >= 0.0 && t < best_t) {
            best_t = t;
            hit_any_buddy = true;
            vec3 ln = buddyNormal(hit_lp, time, beat_env, calm, mic, b_phase, b_act, bd.shape, bd.face);
            vec3 wn = normalize(vec3(ca * ln.x - sa * ln.z, ln.y, sa * ln.x + ca * ln.z));
            vec3 ldir = normalize(vec3(-0.45, 0.72, 0.55));
            vec3 hvec = normalize(ldir - dir);
            float diff = max(dot(wn, ldir), 0.0);
            float rim = pow(1.0 - max(dot(wn, -dir), 0.0), 3.0);
            float spec = pow(max(dot(wn, hvec), 0.0), 32.0);

            vec3 body_col = bd.body_rgb_act.xyz;
            vec3 accent_col = bd.accent_rgb_az.xyz;
            vec3 base_col = mix(body_col, body_col * 0.55, calm);
            float spec_amt = 0.22;
            float rim_amt = mix(mix(0.32, 0.58, b_running), 0.72, b_waiting);
            vec3 rim_col = mix(accent_col, vec3(0.95, 0.55, 0.22), b_waiting);
            if (hit_mat > 3.5) {
                // Thought bubbles: warm parchment (glowing accent when Running, warm orange when mic open).
                vec3 bub = mix(vec3(0.55, 0.48, 0.38), mix(vec3(0.55, 0.48, 0.38), accent_col, 0.45), b_running);
                base_col = mix(bub, vec3(0.85, 0.36, 0.18), mic * 0.65);
                spec_amt = 0.55;
                rim_amt = 0.75;
            } else if (hit_mat > 2.5) {
                // Rosy cheeks (warm up gently when mic is listening).
                base_col = mix(vec3(0.55, 0.19, 0.20), vec3(0.85, 0.28, 0.18), mic * 0.5);
            } else if (hit_mat > 1.5) {
                // Cream tie & cute teeth.
                base_col = vec3(0.68, 0.60, 0.45);
            } else if (hit_mat > 0.5) {
                // Glossy dark eyes.
                base_col = vec3(0.012, 0.015, 0.020);
                spec_amt = 1.15;
            }

            best_bcol = base_col * (0.28 + 0.85 * diff)
                + rim_col * rim * rim_amt * (1.0 - 0.35 * calm)
                + vec3(0.95, 0.92, 0.86) * spec * spec_amt;
        } else if (b_waiting > 0.5) {
            // Subtle warm lantern aura behind a buddy waiting on attention.
            vec3 pc_pt = eye + dir * max(-proj, 0.0);
            float d_aura = length(pc_pt - buddy_center) / buddy_scale;
            float aura = exp(-d_aura * d_aura * 0.9) * (0.14 + 0.06 * sin(time * 2.6 + b_phase * 6.2831853));
            col += vec3(0.92, 0.50, 0.18) * aura * (1.0 - 0.5 * calm);
        }
    }
    if (hit_any_buddy) {
        col = best_bcol;
    }

    // Reticle, mic-open halo, and reaction ring anchored at stand depth (`dist_m`)
    // along the head-forward ray so both eyes converge cleanly without diplopia.
    vec3 head_fwd = qrotate_inv(vec4(-pc.head.xyz, pc.head.w), vec3(0.0, 0.0, -1.0));
    float denom = dot(dir, head_fwd);
    if (denom > 0.1) {
        float t_ret = dist_m / denom;
        vec3 target = head_fwd * dist_m;
        vec3 hit = eye + dir * t_ret;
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
