//! Draws the decoder's NV12 texture slice straight to the back buffer (no
//! copy): Y and UV planes are bound as two shader resource views on the
//! decoder's own texture array. Also draws the local touch indicator.

use std::collections::HashMap;

use anyhow::{Context, Result, anyhow};
use input::geom::{Rect, Rotation};
use windows::{
    Win32::Graphics::{
        Direct3D::{
            D3D_PRIMITIVE_TOPOLOGY_TRIANGLESTRIP, D3D_SRV_DIMENSION_TEXTURE2DARRAY,
            Fxc::{D3DCOMPILE_OPTIMIZATION_LEVEL3, D3DCompile},
            ID3DBlob,
        },
        Direct3D11::*,
        Dxgi::Common::{DXGI_FORMAT_R8_UNORM, DXGI_FORMAT_R8G8_UNORM, DXGI_FORMAT_UNKNOWN},
    },
    core::{Interface, PCSTR, s},
};

use crate::gpu::Swapchain;

const SHADERS: &str = r#"
cbuffer Quad : register(b0) {
    float4 corner[4]; // xy = NDC, zw = uv; order TL, TR, BL, BR
    float4 color;     // dots: RGBA; the picture: x = MAX_LANCZOS, or 0
    float4 rect;      // the quad in pixels: x, y, w, h
    float4 shape;     // x = corner radius in pixels, yzw = the frame's colour
    float4 source;    // the real picture in the texture: u0, v0, u1, v1
};
struct VsOut { float4 pos : SV_Position; float2 uv : TEXCOORD0; };
VsOut vs_main(uint id : SV_VertexID) {
    VsOut o;
    o.pos = float4(corner[id].xy, 0, 1);
    o.uv = corner[id].zw;
    return o;
}
Texture2DArray<float>  tex_y  : register(t0);
Texture2DArray<float2> tex_uv : register(t1);
SamplerState smp : register(s0);
float lanczos2(float x) {
    x = abs(x);
    if (x >= 2.0) return 0.0;
    if (x < 1e-3) return 1.0;
    float p = 3.14159265 * x;
    return 2.0 * sin(p) * sin(0.5 * p) / (p * p);
}
// Luma at `uv`, shrunk by `s` texels per pixel along each texture axis:
// Lanczos-2 stretched to the pixel's footprint, over the real picture only
// (never the encoder's padding). Kept within the brightness range of the
// texels the pixel covers, so text gets no halos.
float shrink_luma(float2 uv, float2 s, float2 size) {
    int2 lo = int2(round(source.xy * size)), hi = max(int2(round(source.zw * size)) - 1, lo);
    float2 at = uv * size - 0.5;
    int2 first = int2(ceil(at - 2.0 * s)), last = int2(floor(at + 2.0 * s));
    float wx[14];
    int k;
    [unroll] for (k = 0; k < 14; k++) wx[k] = lanczos2((first.x + k - at.x) / s.x);
    float sum = 0.0, weight = 0.0, darkest = 1.0, brightest = 0.0;
    [loop] for (int ty = first.y; ty <= last.y; ty++) {
        float wy = lanczos2((ty - at.y) / s.y);
        bool near_y = abs(ty - at.y) < s.y;
        [loop] for (int tx = first.x; tx <= last.x; tx++) {
            float t = tex_y.Load(int4(clamp(int2(tx, ty), lo, hi), 0, 0));
            float w = wx[tx - first.x] * wy;
            sum += w * t;
            weight += w;
            if (near_y && abs(tx - at.x) < s.x) {
                darkest = min(darkest, t);
                brightest = max(brightest, t);
            }
        }
    }
    return clamp(sum / weight, darkest, brightest);
}
// Full-range (the stream is yuvj420p) BT.709. The stream does not signal
// its matrix; 709 is an assumption (colors looked right at GATE 1).
float4 ps_video(VsOut i) : SV_Target {
    uint w, h, n;
    tex_y.GetDimensions(w, h, n);
    float2 dx = ddx(i.uv), dy = ddy(i.uv);
    // Texels covered by one screen pixel (rotation-proof via derivatives).
    float footprint = max(length(dx * float2(w, h)), length(dy * float2(w, h)));
    float y;
    float2 c;
    if (footprint <= 1.0) {
        y = tex_y.Sample(smp, float3(i.uv, 0));
        c = tex_uv.Sample(smp, float3(i.uv, 0));
    } else if (footprint <= color.x) {
        float2 size = float2(w, h);
        // Texels per pixel along the texture's own axes (the picture is only
        // ever turned by quarter turns).
        float2 s = max(float2(length(float2(dx.x, dy.x)), length(float2(dx.y, dy.y))) * size, 1.0);
        y = shrink_luma(i.uv, s, size);
        // Chroma has half the resolution: bilinear is enough up to 2x, two
        // taps per axis beyond. Kept off the padding.
        float2 c_lo = source.xy + 1.0 / size, c_hi = source.zw - 1.0 / size;
        float2 spread = footprint > 2.0 ? 0.25 * s / size : 0.0;
        c = 0.25 * (tex_uv.SampleLevel(smp, float3(clamp(i.uv + spread, c_lo, c_hi), 0), 0)
                  + tex_uv.SampleLevel(smp, float3(clamp(i.uv - spread, c_lo, c_hi), 0), 0)
                  + tex_uv.SampleLevel(smp, float3(clamp(i.uv + spread * float2(1, -1), c_lo, c_hi), 0), 0)
                  + tex_uv.SampleLevel(smp, float3(clamp(i.uv - spread * float2(1, -1), c_lo, c_hi), 0), 0));
    } else {
        // Downscaling a lot: average four bilinear taps spread over the pixel's
        // footprint (a box filter up to ~4x) instead of aliasing.
        float2 a = 0.25 * (dx + dy), b = 0.25 * (dx - dy);
        float3 p0 = float3(i.uv + a, 0), p1 = float3(i.uv - a, 0);
        float3 p2 = float3(i.uv + b, 0), p3 = float3(i.uv - b, 0);
        y = 0.25 * (tex_y.Sample(smp, p0) + tex_y.Sample(smp, p1) + tex_y.Sample(smp, p2) + tex_y.Sample(smp, p3));
        c = 0.25 * (tex_uv.Sample(smp, p0) + tex_uv.Sample(smp, p1) + tex_uv.Sample(smp, p2) + tex_uv.Sample(smp, p3));
    }
    c -= 0.5;
    float3 rgb = float3(y + 1.5748 * c.y,
                        y - 0.1873 * c.x - 0.4681 * c.y,
                        y + 1.8556 * c.x);
    // Round the screen's corners like the phone's display: signed distance
    // to a rounded rectangle, one pixel of anti-aliasing.
    float2 half_size = rect.zw * 0.5;
    float2 q = abs(i.pos.xy - rect.xy - half_size) - (half_size - shape.x);
    float d = length(max(q, 0)) + min(max(q.x, q.y), 0) - shape.x;
    float a = saturate(0.5 - d);
    return float4(lerp(shape.yzw, saturate(rgb), a), 1);
}
float4 ps_dot(VsOut i) : SV_Target {
    float d = length(i.uv - 0.5) * 2.0;           // 0 at centre, 1 at the rim
    float edge = saturate((1.0 - d) * 6.0);       // soft outer edge
    // White = touch indicator: solid ring, translucent core. Coloured =
    // status light: filled.
    bool ring = all(color.rgb > 0.99);
    float fill = (!ring || d > 0.72) ? 1.0 : 0.35;
    return float4(color.rgb, color.a * edge * fill);
}
"#;

/// Shrinking up to this many texels per pixel is filtered with Lanczos-2.
/// Beyond it (a thumbnail-sized window) the cheaper average is used. The
/// shader's weight table is sized for it.
const MAX_LANCZOS: f32 = 3.0;

/// [`MAX_LANCZOS`] on a graphics card; 0 (always the cheaper average) on
/// graphics built into the CPU, where Lanczos takes most of a 60 fps frame
/// (measured at 1617x1212: 0.2 ms on an RTX 4090, 11 ms on a Ryzen's).
fn max_lanczos(device: &ID3D11Device) -> f32 {
    let mut o = D3D11_FEATURE_DATA_D3D11_OPTIONS2::default();
    let known = unsafe {
        device.CheckFeatureSupport(
            D3D11_FEATURE_D3D11_OPTIONS2,
            (&mut o as *mut D3D11_FEATURE_DATA_D3D11_OPTIONS2).cast(),
            std::mem::size_of_val(&o) as u32,
        )
    };
    if known.is_ok() && !o.UnifiedMemoryArchitecture.as_bool() { MAX_LANCZOS } else { 0.0 }
}

#[repr(C)]
#[derive(Clone, Copy, Default)]
struct QuadCb {
    corner: [[f32; 4]; 4],
    color: [f32; 4],
    rect: [f32; 4],
    shape: [f32; 4],
    source: [f32; 4],
}

pub struct Renderer {
    pub device: ID3D11Device,
    context: ID3D11DeviceContext,
    pub swapchain: Swapchain,
    rtv: Option<ID3D11RenderTargetView>,
    vs: ID3D11VertexShader,
    ps_video: ID3D11PixelShader,
    ps_dot: ID3D11PixelShader,
    sampler: ID3D11SamplerState,
    blend: ID3D11BlendState,
    cb: ID3D11Buffer,
    max_lanczos: f32,
    /// SRVs per (texture, array slice), created once per decoder surface.
    srvs: HashMap<(usize, u32), (ID3D11ShaderResourceView, ID3D11ShaderResourceView)>,
    pub size: (u32, u32),
}

/// What to draw this frame.
pub struct Scene<'a> {
    /// The frame around the screen (the theme's).
    pub frame_color: [f32; 3],
    pub picture: Option<(&'a ID3D11Texture2D, u32)>,
    /// Where the picture goes, in back-buffer pixels.
    pub view: Rect,
    /// The part of the texture that is real content, (u0, v0, u1, v1) (the
    /// rest is encoder padding and decoder alignment).
    pub uv: [f32; 4],
    /// How the source picture is turned on screen.
    pub rotation: Rotation,
    /// Radius of the screen's rounded corners, pixels.
    pub corner_radius: f64,
    /// Dots to draw over the picture: centre and radius in back-buffer
    /// pixels, and RGBA (touch indicator, connection quality).
    pub dots: Vec<(f64, f64, f64, [f32; 4])>,
}

impl Renderer {
    pub fn new(device: ID3D11Device, context: ID3D11DeviceContext, swapchain: Swapchain) -> Result<Self> {
        let max_lanczos = max_lanczos(&device);
        tracing::info!("shrinking the picture with {}", if max_lanczos > 0.0 { "Lanczos-2" } else { "a plain average" });
        unsafe {
            let vs_code = compile(SHADERS, s!("vs_main"), s!("vs_5_0"))?;
            let psv_code = compile(SHADERS, s!("ps_video"), s!("ps_5_0"))?;
            let psd_code = compile(SHADERS, s!("ps_dot"), s!("ps_5_0"))?;
            let mut vs = None;
            device.CreateVertexShader(blob(&vs_code), None, Some(&mut vs))?;
            let mut ps_video = None;
            device.CreatePixelShader(blob(&psv_code), None, Some(&mut ps_video))?;
            let mut ps_dot = None;
            device.CreatePixelShader(blob(&psd_code), None, Some(&mut ps_dot))?;

            let mut sampler = None;
            device.CreateSamplerState(
                &D3D11_SAMPLER_DESC {
                    Filter: D3D11_FILTER_MIN_MAG_MIP_LINEAR,
                    AddressU: D3D11_TEXTURE_ADDRESS_CLAMP,
                    AddressV: D3D11_TEXTURE_ADDRESS_CLAMP,
                    AddressW: D3D11_TEXTURE_ADDRESS_CLAMP,
                    MaxLOD: f32::MAX,
                    ..Default::default()
                },
                Some(&mut sampler),
            )?;

            let mut bd = D3D11_BLEND_DESC::default();
            bd.RenderTarget[0] = D3D11_RENDER_TARGET_BLEND_DESC {
                BlendEnable: true.into(),
                SrcBlend: D3D11_BLEND_SRC_ALPHA,
                DestBlend: D3D11_BLEND_INV_SRC_ALPHA,
                BlendOp: D3D11_BLEND_OP_ADD,
                SrcBlendAlpha: D3D11_BLEND_ONE,
                DestBlendAlpha: D3D11_BLEND_ZERO,
                BlendOpAlpha: D3D11_BLEND_OP_ADD,
                RenderTargetWriteMask: D3D11_COLOR_WRITE_ENABLE_ALL.0 as u8,
            };
            let mut blend = None;
            device.CreateBlendState(&bd, Some(&mut blend))?;

            let mut cb = None;
            device.CreateBuffer(
                &D3D11_BUFFER_DESC {
                    ByteWidth: std::mem::size_of::<QuadCb>() as u32,
                    Usage: D3D11_USAGE_DYNAMIC,
                    BindFlags: D3D11_BIND_CONSTANT_BUFFER.0 as u32,
                    CPUAccessFlags: D3D11_CPU_ACCESS_WRITE.0 as u32,
                    ..Default::default()
                },
                None,
                Some(&mut cb),
            )?;

            let mut r = Self {
                device,
                context,
                swapchain,
                rtv: None,
                vs: vs.unwrap(),
                ps_video: ps_video.unwrap(),
                ps_dot: ps_dot.unwrap(),
                sampler: sampler.unwrap(),
                blend: blend.unwrap(),
                cb: cb.unwrap(),
                max_lanczos,
                srvs: HashMap::new(),
                size: (0, 0),
            };
            r.create_rtv()?;
            Ok(r)
        }
    }

    fn create_rtv(&mut self) -> Result<()> {
        unsafe {
            let back: ID3D11Texture2D = self.swapchain.sc.GetBuffer(0)?;
            let mut desc = D3D11_TEXTURE2D_DESC::default();
            back.GetDesc(&mut desc);
            self.size = (desc.Width, desc.Height);
            let mut rtv = None;
            self.device.CreateRenderTargetView(&back, None, Some(&mut rtv))?;
            self.rtv = rtv;
        }
        Ok(())
    }

    pub fn resize(&mut self, w: u32, h: u32) -> Result<()> {
        if (w, h) == self.size || w == 0 || h == 0 {
            return Ok(());
        }
        self.rtv = None;
        unsafe {
            self.context.OMSetRenderTargets(None, None);
            self.swapchain.sc.ResizeBuffers(0, w, h, DXGI_FORMAT_UNKNOWN, self.swapchain.flags)?;
        }
        self.create_rtv()
    }

    /// The decoder was recreated: its textures are gone.
    pub fn forget_surfaces(&mut self) {
        self.srvs.clear();
    }

    pub fn draw(&mut self, scene: &Scene) -> Result<()> {
        let rtv = self.rtv.clone().ok_or_else(|| anyhow!("no render target"))?;
        let (bw, bh) = (self.size.0 as f64, self.size.1 as f64);
        unsafe {
            let ctx = &self.context.clone();
            let [r, g, b] = scene.frame_color;
            ctx.ClearRenderTargetView(&rtv, &[r, g, b, 1.0]);
            ctx.OMSetRenderTargets(Some(&[Some(rtv.clone())]), None);
            ctx.RSSetViewports(Some(&[D3D11_VIEWPORT {
                TopLeftX: 0.0,
                TopLeftY: 0.0,
                Width: bw as f32,
                Height: bh as f32,
                MinDepth: 0.0,
                MaxDepth: 1.0,
            }]));
            ctx.IASetPrimitiveTopology(D3D_PRIMITIVE_TOPOLOGY_TRIANGLESTRIP);
            ctx.IASetInputLayout(None);
            ctx.VSSetShader(&self.vs, None);
            ctx.VSSetConstantBuffers(0, Some(&[Some(self.cb.clone())]));
            // The pixel shaders read colour, rect and corner radius from it too.
            ctx.PSSetConstantBuffers(0, Some(&[Some(self.cb.clone())]));
            ctx.PSSetSamplers(0, Some(&[Some(self.sampler.clone())]));

            if let Some((tex, index)) = scene.picture {
                let (y, uv) = self.srv_pair(tex, index)?;
                // Each displayed corner samples the source point it shows.
                let [u0, v0, u1, v1] = scene.uv;
                let uvs = DISPLAY_CORNERS.map(|(u, v)| {
                    let (x, y) = scene.rotation.picture_to_panel(u, v);
                    (u0 + x as f32 * (u1 - u0), v0 + y as f32 * (v1 - v0))
                });
                let v = scene.view;
                let rect = [v.x as f32, v.y as f32, v.w as f32, v.h as f32];
                self.upload(quad(v, bw, bh, uvs), [self.max_lanczos, 0.0, 0.0, 0.0], rect, [scene.corner_radius as f32, r, g, b], scene.uv)?;
                ctx.OMSetBlendState(None, None, 0xffff_ffff);
                ctx.PSSetShader(&self.ps_video, None);
                ctx.PSSetShaderResources(0, Some(&[Some(y), Some(uv)]));
                ctx.Draw(4, 0);
                ctx.PSSetShaderResources(0, Some(&[None, None]));
            }

            for &(x, y, r, color) in &scene.dots {
                let rect = Rect { x: x - r, y: y - r, w: 2.0 * r, h: 2.0 * r };
                let uvs = DISPLAY_CORNERS.map(|(u, v)| (u as f32, v as f32));
                self.upload(quad(rect, bw, bh, uvs), color, [0.0; 4], [0.0; 4], [0.0; 4])?;
                ctx.OMSetBlendState(&self.blend, Some(&[0.0; 4]), 0xffff_ffff);
                ctx.PSSetShader(&self.ps_dot, None);
                ctx.Draw(4, 0);
            }
        }
        Ok(())
    }

    fn upload(&self, corner: [[f32; 4]; 4], color: [f32; 4], rect: [f32; 4], shape: [f32; 4], source: [f32; 4]) -> Result<()> {
        unsafe {
            let mut m = D3D11_MAPPED_SUBRESOURCE::default();
            self.context.Map(&self.cb, 0, D3D11_MAP_WRITE_DISCARD, 0, Some(&mut m))?;
            *(m.pData as *mut QuadCb) = QuadCb { corner, color, rect, shape, source };
            self.context.Unmap(&self.cb, 0);
        }
        Ok(())
    }

    fn srv_pair(&mut self, tex: &ID3D11Texture2D, index: u32) -> Result<(ID3D11ShaderResourceView, ID3D11ShaderResourceView)> {
        let key = (tex.as_raw() as usize, index);
        if let Some(p) = self.srvs.get(&key) {
            return Ok(p.clone());
        }
        // A new decoder means new textures; don't let stale entries pile up.
        if self.srvs.len() > 64 {
            self.srvs.clear();
        }
        let make = |format| -> Result<ID3D11ShaderResourceView> {
            let desc = D3D11_SHADER_RESOURCE_VIEW_DESC {
                Format: format,
                ViewDimension: D3D_SRV_DIMENSION_TEXTURE2DARRAY,
                Anonymous: D3D11_SHADER_RESOURCE_VIEW_DESC_0 {
                    Texture2DArray: D3D11_TEX2D_ARRAY_SRV {
                        MostDetailedMip: 0,
                        MipLevels: 1,
                        FirstArraySlice: index,
                        ArraySize: 1,
                    },
                },
            };
            let mut srv = None;
            unsafe { self.device.CreateShaderResourceView(tex, Some(&desc), Some(&mut srv)) }
                .context("CreateShaderResourceView on the decoder texture (needs BIND_SHADER_RESOURCE)")?;
            Ok(srv.unwrap())
        };
        let pair = (make(DXGI_FORMAT_R8_UNORM)?, make(DXGI_FORMAT_R8G8_UNORM)?);
        self.srvs.insert(key, pair.clone());
        Ok(pair)
    }
}

/// Corner order of the triangle strip: TL, TR, BL, BR, as (u, v) in 0..1.
const DISPLAY_CORNERS: [(f64, f64); 4] = [(0.0, 0.0), (1.0, 0.0), (0.0, 1.0), (1.0, 1.0)];

/// Corners (NDC position + uv) of `rect` in a `bw` x `bh` back buffer, with
/// one texture coordinate per corner (in `DISPLAY_CORNERS` order).
fn quad(rect: Rect, bw: f64, bh: f64, uv: [(f32, f32); 4]) -> [[f32; 4]; 4] {
    let nx = |x: f64| (x / bw * 2.0 - 1.0) as f32;
    let ny = |y: f64| (1.0 - y / bh * 2.0) as f32;
    let (l, t, r, b) = (nx(rect.x), ny(rect.y), nx(rect.x + rect.w), ny(rect.y + rect.h));
    [[l, t, uv[0].0, uv[0].1], [r, t, uv[1].0, uv[1].1], [l, b, uv[2].0, uv[2].1], [r, b, uv[3].0, uv[3].1]]
}

fn compile(source: &str, entry: PCSTR, target: PCSTR) -> Result<ID3DBlob> {
    unsafe {
        let mut code = None;
        let mut errors = None;
        let r = D3DCompile(
            source.as_ptr().cast(),
            source.len(),
            s!("mirror.hlsl"),
            None,
            None,
            entry,
            target,
            D3DCOMPILE_OPTIMIZATION_LEVEL3,
            0,
            &mut code,
            Some(&mut errors),
        );
        if let Err(e) = r {
            let msg = errors
                .map(|b: ID3DBlob| String::from_utf8_lossy(blob(&b)).into_owned())
                .unwrap_or_default();
            return Err(anyhow!("shader compile failed: {e} {msg}"));
        }
        Ok(code.unwrap())
    }
}

fn blob(b: &ID3DBlob) -> &[u8] {
    unsafe { std::slice::from_raw_parts(b.GetBufferPointer() as *const u8, b.GetBufferSize()) }
}

#[cfg(test)]
mod tests {
    use super::*;
    use windows::Win32::{
        Foundation::HMODULE,
        Graphics::{
            Direct3D::{D3D_DRIVER_TYPE_UNKNOWN, D3D_DRIVER_TYPE_WARP, D3D_FEATURE_LEVEL_11_0},
            Dxgi::{
                Common::{DXGI_FORMAT, DXGI_FORMAT_R8G8B8A8_UNORM, DXGI_SAMPLE_DESC},
                CreateDXGIFactory1, IDXGIAdapter, IDXGIFactory1,
            },
        },
    };

    /// A grey picture in a larger texture, its padding filled with `pad`.
    struct Source {
        w: u32,
        h: u32,
        tex: (u32, u32),
        luma: Vec<u8>,
        pad: u8,
    }

    struct Gpu {
        device: ID3D11Device,
        ctx: ID3D11DeviceContext,
    }

    fn gpu(adapter: Option<&IDXGIAdapter>) -> Gpu {
        let (mut device, mut ctx) = (None, None);
        let kind = if adapter.is_some() { D3D_DRIVER_TYPE_UNKNOWN } else { D3D_DRIVER_TYPE_WARP };
        unsafe {
            D3D11CreateDevice(
                adapter,
                kind,
                HMODULE::default(),
                D3D11_CREATE_DEVICE_FLAG(0),
                Some(&[D3D_FEATURE_LEVEL_11_0]),
                D3D11_SDK_VERSION,
                Some(&mut device),
                None,
                Some(&mut ctx),
            )
            .unwrap();
        }
        Gpu { device: device.unwrap(), ctx: ctx.unwrap() }
    }

    impl Gpu {
        fn plane(&self, size: (u32, u32), format: DXGI_FORMAT, pitch: u32, data: &[u8]) -> ID3D11ShaderResourceView {
            unsafe {
                let desc = D3D11_TEXTURE2D_DESC {
                    Width: size.0,
                    Height: size.1,
                    MipLevels: 1,
                    ArraySize: 1,
                    Format: format,
                    SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
                    Usage: D3D11_USAGE_DEFAULT,
                    BindFlags: D3D11_BIND_SHADER_RESOURCE.0 as u32,
                    ..Default::default()
                };
                let init = D3D11_SUBRESOURCE_DATA { pSysMem: data.as_ptr().cast(), SysMemPitch: pitch, SysMemSlicePitch: 0 };
                let mut tex = None;
                self.device.CreateTexture2D(&desc, Some(&init), Some(&mut tex)).unwrap();
                let view = D3D11_SHADER_RESOURCE_VIEW_DESC {
                    Format: format,
                    ViewDimension: D3D_SRV_DIMENSION_TEXTURE2DARRAY,
                    Anonymous: D3D11_SHADER_RESOURCE_VIEW_DESC_0 {
                        Texture2DArray: D3D11_TEX2D_ARRAY_SRV { MostDetailedMip: 0, MipLevels: 1, FirstArraySlice: 0, ArraySize: 1 },
                    },
                };
                let mut srv = None;
                self.device.CreateShaderResourceView(&tex.unwrap(), Some(&view), Some(&mut srv)).unwrap();
                srv.unwrap()
            }
        }

        /// `src` drawn `out` pixels large with `shaders`; the red channel.
        /// `times` > 1 draws repeatedly and also returns the mean GPU ms.
        fn render(&self, shaders: &str, src: &Source, out: (u32, u32), rotation: Rotation, max: f32, times: u32) -> (Vec<u8>, f64) {
            let (tw, th) = src.tex;
            let mut y = vec![src.pad; (tw * th) as usize];
            for row in 0..src.h as usize {
                let (at, from) = (row * tw as usize, row * src.w as usize);
                y[at..at + src.w as usize].copy_from_slice(&src.luma[from..from + src.w as usize]);
            }
            let y = self.plane(src.tex, DXGI_FORMAT_R8_UNORM, tw, &y);
            let uv = self.plane((tw / 2, th / 2), DXGI_FORMAT_R8G8_UNORM, tw, &vec![128; (tw * th / 2) as usize]);
            let ctx = &self.ctx;
            unsafe {
                let (mut vs, mut ps, mut sampler, mut cb) = (None, None, None, None);
                let code = compile(shaders, s!("vs_main"), s!("vs_5_0")).unwrap();
                self.device.CreateVertexShader(blob(&code), None, Some(&mut vs)).unwrap();
                let code = compile(shaders, s!("ps_video"), s!("ps_5_0")).unwrap();
                self.device.CreatePixelShader(blob(&code), None, Some(&mut ps)).unwrap();
                let clamp = D3D11_TEXTURE_ADDRESS_CLAMP;
                let sd = D3D11_SAMPLER_DESC {
                    Filter: D3D11_FILTER_MIN_MAG_MIP_LINEAR,
                    AddressU: clamp,
                    AddressV: clamp,
                    AddressW: clamp,
                    MaxLOD: f32::MAX,
                    ..Default::default()
                };
                self.device.CreateSamplerState(&sd, Some(&mut sampler)).unwrap();
                let (u1, v1) = (src.w as f32 / tw as f32, src.h as f32 / th as f32);
                let uvs = DISPLAY_CORNERS.map(|(u, v)| {
                    let (x, y) = rotation.picture_to_panel(u, v);
                    (x as f32 * u1, y as f32 * v1)
                });
                let (ow, oh) = (out.0 as f64, out.1 as f64);
                let q = QuadCb {
                    corner: quad(Rect { x: 0.0, y: 0.0, w: ow, h: oh }, ow, oh, uvs),
                    rect: [0.0, 0.0, ow as f32, oh as f32],
                    source: [0.0, 0.0, u1, v1],
                    color: [max, 0.0, 0.0, 0.0],
                    ..Default::default()
                };
                let bd = D3D11_BUFFER_DESC {
                    ByteWidth: std::mem::size_of::<QuadCb>() as u32,
                    BindFlags: D3D11_BIND_CONSTANT_BUFFER.0 as u32,
                    ..Default::default()
                };
                let init = D3D11_SUBRESOURCE_DATA { pSysMem: (&q as *const QuadCb).cast(), ..Default::default() };
                self.device.CreateBuffer(&bd, Some(&init), Some(&mut cb)).unwrap();
                let mut td = D3D11_TEXTURE2D_DESC {
                    Width: out.0,
                    Height: out.1,
                    MipLevels: 1,
                    ArraySize: 1,
                    Format: DXGI_FORMAT_R8G8B8A8_UNORM,
                    SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
                    BindFlags: D3D11_BIND_RENDER_TARGET.0 as u32,
                    ..Default::default()
                };
                let (mut target, mut rtv, mut staging) = (None, None, None);
                self.device.CreateTexture2D(&td, None, Some(&mut target)).unwrap();
                let target = target.unwrap();
                self.device.CreateRenderTargetView(&target, None, Some(&mut rtv)).unwrap();
                (td.BindFlags, td.Usage, td.CPUAccessFlags) = (0, D3D11_USAGE_STAGING, D3D11_CPU_ACCESS_READ.0 as u32);
                self.device.CreateTexture2D(&td, None, Some(&mut staging)).unwrap();
                let staging = staging.unwrap();
                ctx.OMSetRenderTargets(Some(&[rtv]), None);
                ctx.RSSetViewports(Some(&[D3D11_VIEWPORT { Width: ow as f32, Height: oh as f32, MaxDepth: 1.0, ..Default::default() }]));
                ctx.IASetPrimitiveTopology(D3D_PRIMITIVE_TOPOLOGY_TRIANGLESTRIP);
                ctx.VSSetShader(&vs.unwrap(), None);
                ctx.VSSetConstantBuffers(0, Some(&[cb.clone()]));
                ctx.PSSetConstantBuffers(0, Some(&[cb]));
                ctx.PSSetSamplers(0, Some(&[sampler]));
                ctx.PSSetShader(&ps.unwrap(), None);
                ctx.PSSetShaderResources(0, Some(&[Some(y), Some(uv)]));
                let query = |kind| {
                    let mut q = None;
                    self.device.CreateQuery(&D3D11_QUERY_DESC { Query: kind, MiscFlags: 0 }, Some(&mut q)).unwrap();
                    q.unwrap()
                };
                let (span, t0, t1) = (query(D3D11_QUERY_TIMESTAMP_DISJOINT), query(D3D11_QUERY_TIMESTAMP), query(D3D11_QUERY_TIMESTAMP));
                ctx.Draw(4, 0);
                ctx.Begin(&span);
                ctx.End(&t0);
                for _ in 0..times {
                    ctx.Draw(4, 0);
                }
                ctx.End(&t1);
                ctx.End(&span);
                ctx.CopyResource(&staging, &target);
                let mut map = D3D11_MAPPED_SUBRESOURCE::default();
                ctx.Map(&staging, 0, D3D11_MAP_READ, 0, Some(&mut map)).unwrap();
                let mut px = Vec::with_capacity((out.0 * out.1) as usize);
                for row in 0..out.1 as usize {
                    let line = std::slice::from_raw_parts((map.pData as *const u8).add(row * map.RowPitch as usize), out.0 as usize * 4);
                    px.extend(line.iter().step_by(4));
                }
                ctx.Unmap(&staging, 0);
                let mut freq = D3D11_QUERY_DATA_TIMESTAMP_DISJOINT::default();
                let (mut a, mut b) = (0u64, 0u64);
                ctx.GetData(&span, Some((&mut freq as *mut D3D11_QUERY_DATA_TIMESTAMP_DISJOINT).cast()), std::mem::size_of_val(&freq) as u32, 0).unwrap();
                ctx.GetData(&t0, Some((&mut a as *mut u64).cast()), 8, 0).unwrap();
                ctx.GetData(&t1, Some((&mut b as *mut u64).cast()), 8, 0).unwrap();
                (px, (b - a) as f64 * 1000.0 / freq.Frequency.max(1) as f64 / times as f64)
            }
        }
    }

    /// Dark thin strokes on a light ground, not symmetric in any turn.
    fn strokes(w: u32, h: u32) -> Vec<u8> {
        let ink = |x: u32, y: u32| (x % 11 < 2 && y % 23 < 15) || (y % 17 < 1 && x > w / 3) || (x + 2 * y).is_multiple_of(41);
        (0..h).flat_map(|y| (0..w).map(move |x| if ink(x, y) { 40 } else { 220 })).collect()
    }

    #[test]
    fn flat_picture_stays_flat_and_padding_stays_out() {
        let g = gpu(None);
        let src = Source { w: 300, h: 200, tex: (320, 224), luma: vec![90; 300 * 200], pad: 255 };
        for f in [0.33, 0.45, 0.59, 0.7, 0.78, 0.95] {
            let out = ((300.0 * f) as u32, (200.0 * f) as u32);
            for r in [Rotation::R0, Rotation::R180] {
                let (px, _) = g.render(SHADERS, &src, out, r, MAX_LANCZOS, 1);
                assert!(px.iter().all(|&p| p.abs_diff(90) <= 1), "{f} {r:?}: {:?}..{:?}", px.iter().min(), px.iter().max());
            }
        }
    }

    #[test]
    fn no_halos() {
        let g = gpu(None);
        let src = Source { w: 300, h: 200, tex: (320, 224), luma: strokes(300, 200), pad: 255 };
        for f in [0.45, 0.59, 0.7, 0.78] {
            let (px, _) = g.render(SHADERS, &src, ((300.0 * f) as u32, (200.0 * f) as u32), Rotation::R0, MAX_LANCZOS, 1);
            assert!(px.iter().all(|p| (39..=221).contains(p)), "{f}: {:?}..{:?}", px.iter().min(), px.iter().max());
        }
    }

    #[test]
    fn turned_view_shows_the_same_picture() {
        let g = gpu(None);
        let src = Source { w: 300, h: 200, tex: (320, 224), luma: strokes(300, 200), pad: 255 };
        let (w, h) = (180usize, 120usize);
        let (upright, _) = g.render(SHADERS, &src, (w as u32, h as u32), Rotation::R0, MAX_LANCZOS, 1);
        for r in [Rotation::R90, Rotation::R180, Rotation::R270] {
            let (ow, oh) = if r.sideways() { (h, w) } else { (w, h) };
            let (px, _) = g.render(SHADERS, &src, (ow as u32, oh as u32), r, MAX_LANCZOS, 1);
            for y in 0..oh {
                for x in 0..ow {
                    let (u, v) = r.picture_to_panel((x as f64 + 0.5) / ow as f64, (y as f64 + 0.5) / oh as f64);
                    let same = upright[(v * h as f64) as usize * w + (u * w as f64) as usize];
                    assert!(px[y * ow + x].abs_diff(same) <= 3, "{r:?} at {x},{y}: {} vs {same}", px[y * ow + x]);
                }
            }
        }
    }

    /// Compare with another version's shaders on a given picture, by hand:
    /// MIRROR_CMP=<dir> with old.hlsl and page.gray (2732x2048, 8 bit).
    #[test]
    #[ignore]
    fn compare_versions() {
        let dir = std::path::PathBuf::from(std::env::var("MIRROR_CMP").unwrap());
        let old = std::fs::read_to_string(dir.join("old.hlsl")).unwrap();
        let src = Source { w: 2732, h: 2048, tex: (2816, 2176), luma: std::fs::read(dir.join("page.gray")).unwrap(), pad: 16 };
        let factory: IDXGIFactory1 = unsafe { CreateDXGIFactory1().unwrap() };
        for i in 0.. {
            let Ok(a) = (unsafe { factory.EnumAdapters(i) }) else { break };
            let name = String::from_utf16_lossy(&unsafe { a.GetDesc().unwrap() }.Description);
            let name = name.trim_end_matches('\0');
            if name.contains("Basic Render") {
                continue;
            }
            let g = gpu(Some(&a));
            for (w, h) in [(1617, 1212), (1921, 1440), (2134, 1600)] {
                for (which, shaders) in [("old", old.as_str()), ("new", SHADERS)] {
                    let (px, ms) = g.render(shaders, &src, (w, h), Rotation::R0, max_lanczos(&g.device), 100);
                    println!("{name}: {which} {w}x{h}: {ms:.3} ms per frame");
                    std::fs::write(dir.join(format!("{which}-{w}x{h}-{i}.gray")), px).unwrap();
                }
            }
        }
    }
}
