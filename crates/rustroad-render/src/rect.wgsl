// SPDX-License-Identifier: Apache-2.0
// SPDX-FileCopyrightText: 2026 RustEDA contributors

struct View {
    center: vec2<f32>,
    size: vec2<f32>,
    scale: f32,
    paper: u32,
    srgb: u32,
    pad: u32,
}
struct Rect {
    xy: vec4<f32>,
    dark: u32,
    light: u32,
    screen: u32,
    stroke: f32,
}
struct Vertex {
    @builtin(position) position: vec4<f32>,
    @location(0) @interpolate(flat) color: vec4<f32>,
}
@group(0) @binding(0) var<uniform> view: View;
@group(0) @binding(1) var<storage, read> shapes: array<Rect>;

@vertex
fn vs(@builtin(vertex_index) v: u32, @builtin(instance_index) i: u32) -> Vertex {
    let r = shapes[i];
    let corner = vec2<f32>(f32(v & 1u), f32(v >> 1u));
    var xy = r.xy;
    var at: vec2<f32>;
    if (r.screen == 0u) {
        xy = (r.xy.xwzy - view.center.xyxy) * (view.scale * vec4<f32>(1,-1,1,-1)) + 0.5 * view.size.xyxy;
    }
    if (r.stroke > 0.0) {
        let d = xy.zw - xy.xy;
        let normal = vec2<f32>(-d.y,d.x) / max(length(d),0.0001);
        at = xy.xy + d * corner.x + normal * ((corner.y - 0.5) * r.stroke);
    } else {
        let snapped = floor(xy + 0.5);
        at = mix(snapped.xy, max(snapped.xy + 1.0, snapped.zw), corner);
    }
    var out: Vertex;
    out.position = vec4<f32>((at / view.size * 2.0 - 1.0) * vec2<f32>(1,-1), 0.0, 1.0);
    var c = unpack4x8unorm(select(r.dark,r.light,view.paper != 0u));
    if (view.srgb != 0u) {
        let linear = select(pow((c.rgb + 0.055) / 1.055,vec3<f32>(2.4)),c.rgb / 12.92,c.rgb <= vec3<f32>(0.04045));
        c = vec4<f32>(linear,c.a);
    }
    out.color = c;
    return out;
}
@fragment
fn fs(v: Vertex) -> @location(0) vec4<f32> {
    return v.color;
}
