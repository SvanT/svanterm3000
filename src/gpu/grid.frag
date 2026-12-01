#version 450
// grid.hlsl in GLSL (Vulkan via naga; OpenGL): the same pass, line for line.

layout(push_constant) uniform Frame {
    uint cols; uint rows; uint cw; uint ch;
    uint def_bg; uint def_fg; uint reach_left; uint reach_right;
    uint width; uint height; uint pad0; uint pad1;
} f;

layout(std430, set = 0, binding = 0) buffer Cells { uvec4 cells[]; };
layout(std430, set = 0, binding = 1) buffer Layers { uvec4 layers[]; }; // two per layer
layout(set = 0, binding = 2) uniform utexture2D atlas;
layout(set = 0, binding = 3) uniform utexture2D luts;
layout(set = 0, binding = 4) uniform sampler unused; // texelFetch ignores it

layout(location = 0) out vec4 color;

uvec3 rgb(uint c) { return uvec3((c >> 16) & 255u, (c >> 8) & 255u, c & 255u); }

uint lut(uint id, uint channel, uint m) { return texelFetch(usampler2D(luts, unused), ivec2(int(m), int(id * 4u + channel)), 0).r; }

void main() {
    int x = int(gl_FragCoord.x), y = int(gl_FragCoord.y);
    uvec3 p = rgb(f.def_bg);
    uint row = uint(y) / f.ch;
    if (row < f.rows) {
        int col = int(uint(x) / f.cw);
        uint base = row * f.cols;
        if (col < int(f.cols)) p = rgb(cells[base + uint(col)].z);
        int py = int(row * f.ch);
        int c0 = max(0, col - int(f.reach_right));
        int c1 = min(int(f.cols) - 1, col + int(f.reach_left));
        for (int c = c0; c <= c1; c++) {
            uvec4 cell = cells[base + uint(c)];
            int px = c * int(f.cw);
            uvec3 fg = rgb(cell.y);
            uint n = cell.x >> 24, first = cell.x & 0xffffffu;
            for (uint i = 0u; i < n; i++) {
                uvec4 l = layers[(first + i) * 2u];
                int gx = px + (int(l.x << 16) >> 16);
                int gy = py + (int(l.x) >> 16);
                int w = int(l.y & 0xffffu), h = int(l.y >> 16);
                if (x < gx || x >= gx + w || y < gy || y >= gy + h) continue;
                uvec4 m = texelFetch(usampler2D(atlas, unused), ivec2(int(l.z & 0xffffu) + x - gx, int(l.z >> 16) + y - gy), 0);
                bool colored = (l.w & 4u) != 0u;
                uvec3 fc = colored ? rgb(layers[(first + i) * 2u + 1u].x) : fg;
                uint id = (l.w & 2u) != 0u ? 0u : (colored ? (l.w >> 16) : cell.w);
                if ((l.w & 1u) != 0u) {
                    if ((m.r | m.g | m.b) == 0u) continue;
                    uvec3 a = uvec3(lut(id, 0u, m.r), lut(id, 1u, m.g), lut(id, 2u, m.b));
                    if ((a.r & a.g & a.b) == 255u) { p = fc; continue; }
                    uvec3 v = fc * a + p * (255u - a) + 128u;
                    p = (v + (v >> 8)) >> 8; // v / 255, rounded
                } else {
                    if (m.r == 0u) continue;
                    uint a = lut(id, 3u, m.r);
                    a += a >> 7; // 0..256
                    p = (fc * a + p * (256u - a)) >> 8;
                }
            }
            uint flags = cell.y >> 24;
            int span = (flags & 8u) != 0u ? 2 : 1;
            bool inside = x >= px && x < px + int(f.cw) * span;
            if ((flags & 1u) != 0u && inside && y == py + int(f.ch) - 2) p = fg;
            if ((flags & 2u) != 0u && inside && y == py + int(f.ch / 2u)) p = fg;
            if ((flags & 4u) != 0u && x >= px && x < px + int(f.cw) && (y == py || y == py + int(f.ch) - 1 || x == px || x == px + int(f.cw) - 1)) p = rgb(f.def_fg);
        }
    }
    color = vec4(vec3(p), 255.0) / 255.0;
}
