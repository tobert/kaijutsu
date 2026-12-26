#version 450
layout(location = 0) out vec2 uv;
void main() {
    // Fullscreen triangle; uv.y = 0 is the top row.
    vec2 pos = vec2(float((gl_VertexIndex << 1) & 2), float(gl_VertexIndex & 2));
    uv = pos;
    gl_Position = vec4(pos * 2.0 - 1.0, 0.0, 1.0);
}
