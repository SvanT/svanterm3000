// The whole terminal in one full-screen pass: each pixel finds its cell and
// draws what render.rs's draw_row would there, in the same order and with
// the same integer math: the cell's background, then the glyph layers of
// every cell that can reach this pixel (left to right), each followed by
// that cell's underline, strike and cursor. See mod.rs for the data.

cbuffer Frame : register(b0) {
    uint cols, rows, cw, ch;
    uint def_bg, def_fg, reach_left, reach_right;
    uint width, height, pad0, pad1;
};

StructuredBuffer<uint4> cells : register(t0);
StructuredBuffer<uint4> layers : register(t1); // two per layer
Texture2D<uint4> atlas : register(t2);
Texture2D<uint> luts : register(t3);

uint3 rgb(uint c) { return uint3((c >> 16) & 255, (c >> 8) & 255, c & 255); }

uint lut(uint id, uint channel, uint m) { return luts.Load(int3(m, id * 4 + channel, 0)); }

float4 vs(uint id : SV_VertexID) : SV_Position {
    float2 uv = float2((id << 1) & 2, id & 2);
    return float4(uv * float2(2, -2) + float2(-1, 1), 0, 1);
}

float4 ps(float4 pos : SV_Position) : SV_Target {
    int x = (int)pos.x, y = (int)pos.y;
    uint3 p = rgb(def_bg);
    uint row = (uint)y / ch;
    if (row < rows) {
        int col = (int)((uint)x / cw);
        uint base = row * cols;
        if (col < (int)cols) p = rgb(cells[base + col].z);
        int py = (int)(row * ch);
        int c0 = max(0, col - (int)reach_right);
        int c1 = min((int)cols - 1, col + (int)reach_left);
        for (int c = c0; c <= c1; c++) {
            uint4 cell = cells[base + c];
            int px = c * (int)cw;
            uint3 fg = rgb(cell.y);
            uint n = cell.x >> 24, first = cell.x & 0xffffff;
            for (uint i = 0; i < n; i++) {
                uint4 l = layers[(first + i) * 2];
                int gx = px + ((int)(l.x << 16) >> 16);
                int gy = py + ((int)l.x >> 16);
                int w = (int)(l.y & 0xffff), h = (int)(l.y >> 16);
                if (x < gx || x >= gx + w || y < gy || y >= gy + h) continue;
                uint4 m = atlas.Load(int3((int)(l.z & 0xffff) + x - gx, (int)(l.z >> 16) + y - gy, 0));
                bool colored = (l.w & 4) != 0;
                uint3 f = colored ? rgb(layers[(first + i) * 2 + 1].x) : fg;
                uint id = (l.w & 2) != 0 ? 0 : colored ? (l.w >> 16) : cell.w;
                if ((l.w & 1) != 0) {
                    if ((m.r | m.g | m.b) == 0) continue;
                    uint3 a = uint3(lut(id, 0, m.r), lut(id, 1, m.g), lut(id, 2, m.b));
                    if ((a.r & a.g & a.b) == 255) { p = f; continue; }
                    uint3 v = f * a + p * (255 - a) + 128;
                    p = (v + (v >> 8)) >> 8; // v / 255, rounded
                } else {
                    if (m.r == 0) continue;
                    uint a = lut(id, 3, m.r);
                    a += a >> 7; // 0..256
                    p = (f * a + p * (256 - a)) >> 8;
                }
            }
            uint flags = cell.y >> 24;
            int span = (flags & 8) != 0 ? 2 : 1;
            bool inside = x >= px && x < px + (int)cw * span;
            if ((flags & 1) != 0 && inside && y == py + (int)ch - 2) p = fg;
            if ((flags & 2) != 0 && inside && y == py + (int)(ch / 2)) p = fg;
            if ((flags & 4) != 0 && inside && y == py) p = fg;
            uint cursor = flags >> 4;
            if (cursor != 0 && inside) {
                if (cursor == 1 && x < px + (int)cw && (y == py || y == py + (int)ch - 1 || x == px || x == px + (int)cw - 1)) p = rgb(def_fg);
                if (cursor == 2 && x - px < (int)((cw + 4) / 5)) p = rgb(def_fg);
                if (cursor == 3 && y - py >= (int)(ch - (ch + 9) / 10)) p = rgb(def_fg);
            }
        }
    }
    return float4(p, 255) / 255.0;
}
