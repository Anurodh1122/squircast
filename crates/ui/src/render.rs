//! D3D11 drawing: one shader for shadow, bezel and picture; Direct2D for the bar and cards.
use crate::layout::{CORNER_EXT, CORNER_N, Layout, Rect};
use crate::setup::{Mark, Row};
use anyhow::{Context, Result, anyhow};
use mirror_video::Frame;
use windows::Win32::Foundation::HWND;
use windows::Win32::Graphics::Direct2D::Common::*;
use windows::Win32::Graphics::Direct2D::*;
use windows::Win32::Graphics::Direct3D::Fxc::D3DCompile;
use windows::Win32::Graphics::Direct3D::*;
use windows::Win32::Graphics::Direct3D11::*;
use windows::Win32::Graphics::DirectComposition::*;
use windows::Win32::Graphics::DirectWrite::*;
use windows::Win32::Graphics::Dxgi::Common::*;
use windows::Win32::Graphics::Dxgi::*;
use windows::core::{Interface, PCSTR, s, w};
use windows_numerics::Vector2;

const SHADER: &str = r#"
cbuffer C : register(b0) {
  float2 center; float2 half_screen;
  float2 rot; float radius; float bezel;
  float margin; float has_picture; float corner_n; float corner_ext;
};
Texture2D<float>  ty  : register(t0);
Texture2D<float2> tuv : register(t1);
SamplerState smp : register(s0);
float4 vs(uint id : SV_VertexID) : SV_Position {
  return float4(float2((id << 1) & 2, id & 2) * float2(2, -2) + float2(-1, 1), 0, 1);
}
float sdf(float2 p, float2 h, float r) {
  float e = min(r * corner_ext, min(h.x, h.y));
  float2 q = abs(p) - (h - e);
  if (q.x > 0 && q.y > 0) return pow(pow(q.x, corner_n) + pow(q.y, corner_n), 1 / corner_n) - e;
  return max(q.x, q.y) - e;
}
float2 local_of(float2 v) { return float2(v.x * rot.x + v.y * rot.y, -v.x * rot.y + v.y * rot.x); }
float4 ps(float4 pos : SV_Position) : SV_Target {
  float2 v = pos.xy - center;
  float2 p = local_of(v);
  float2 hb = half_screen + bezel;
  float db = sdf(p, hb, radius + bezel);
  // Crisp and minimal: depth comes from the edge itself, with only a short contact shadow.
  float px = margin / 12;  // one DIP
  float ds = sdf(local_of(v - float2(0, 2.5 * px)), hb, radius + bezel);
  float shadow = 0.28 * (1 - smoothstep(-2 * px, 6 * px, ds));
  float4 col = float4(0, 0, 0, shadow);

  // Body: black glass, a metal rim lit from above, a dark hairline outside it.
  float up = saturate(0.5 - p.y / (2 * hb.y));
  float3 body = float3(0.012, 0.012, 0.015);
  float rim = smoothstep(-2.6 * px - 0.5, -2.6 * px + 0.5, db);
  body = lerp(body, lerp(0.26, 0.62, up * up).xxx, rim);
  float line_out = smoothstep(-1.0 * px - 0.5, -1.0 * px + 0.5, db);
  body = lerp(body, float3(0.04, 0.04, 0.05), line_out);
  float ab = saturate(0.5 - db);
  col = float4(body * ab, ab) + col * (1 - ab);

  // A faint inner hairline sets the screen into the body.
  float ring = saturate(1 - abs(sdf(p, half_screen, radius) - 1.2 * px) / px);
  col.rgb += 0.09 * ring * ab;

  float d = sdf(p, half_screen, radius);
  float a = saturate(0.5 - d);
  if (a > 0) {
    float2 uv = p / (2 * half_screen) + 0.5;
    // A landscape stream is already upright: turn the coordinates with the phone.
    if (has_picture > 1.5) uv = rot.y >= 0 ? float2(1 - uv.y, uv.x) : float2(uv.y, 1 - uv.x);
    float3 rgb;
    if (has_picture > 0.5) {
      // BT.709, full range: what the phone sends.
      float y = ty.SampleLevel(smp, uv, 0);
      float2 c = tuv.SampleLevel(smp, uv, 0) - 128.0 / 255;
      rgb = saturate(float3(y + 1.5748 * c.y, y - 0.1873 * c.x - 0.4681 * c.y, y + 1.8556 * c.x));
    } else {
      rgb = lerp(float3(0.13, 0.13, 0.15), float3(0.07, 0.07, 0.085), uv.y);
    }
    col = float4(rgb * a, a) + col * (1 - a);
  }
  return col;
}
"#;

#[repr(C)]
struct Consts {
    center: [f32; 2],
    half_screen: [f32; 2],
    rot: [f32; 2],
    radius: f32,
    bezel: f32,
    margin: f32,
    has_picture: f32,
    corner_n: f32,
    corner_ext: f32,
}

#[derive(Clone, Copy, PartialEq, Debug)]
pub enum BarButton {
    Close,
    Minimise,
    Help,
}

/// Laid out as on a Windows title bar: the menu at the left, minimise and close at the right.
pub fn button_rects(l: &Layout) -> [(BarButton, Rect); 3] {
    let b = l.bar;
    let w = (46.0 * l.scale).round();
    let at = |x: f32| Rect { x, y: b.y, w, h: b.h };
    [(BarButton::Close, at(b.x + b.w - w)), (BarButton::Minimise, at(b.x + b.w - 2.0 * w)), (BarButton::Help, at(b.x))]
}

pub struct Card<'a> {
    pub title: &'a str,
    pub detail: &'a str,
    /// Spinner phase in turns; None hides the spinner.
    pub spinner: Option<f32>,
    /// The setup list, shown instead of the rest.
    pub rows: Option<&'a [Row]>,
}

/// Where each line of the setup list is, for drawing and for clicks. A missing line is taller: it
/// says how to get it.
pub fn row_rects(l: &Layout, rows: &[Row]) -> Vec<Rect> {
    let w = (l.screen_w.min(l.screen_h) * 0.84).round();
    let line = (l.screen_w.min(l.screen_h) / 13.0).round();
    let height = |i: usize| if rows[i].mark == Mark::Missing { line * 3.4 } else { line };
    let total: f32 = (0..rows.len()).map(height).sum();
    let mut y = (l.cy - total / 2.0).round();
    (0..rows.len())
        .map(|i| {
            let r = Rect { x: l.cx - w / 2.0, y, w, h: height(i) };
            y += r.h;
            r
        })
        .collect()
}

pub struct Scene<'a> {
    pub layout: Layout,
    pub bar_alpha: f32,
    pub hover: Option<BarButton>,
    pub card: Option<Card<'a>>,
    /// A short message and its opacity.
    pub toast: Option<(&'a str, f32)>,
}

struct Picture {
    tex: ID3D11Texture2D,
    y: ID3D11ShaderResourceView,
    uv: ID3D11ShaderResourceView,
    w: u32,
    h: u32,
}

struct Window {
    chain: IDXGISwapChain1,
    size: (i32, i32),
    _comp: IDCompositionDevice,
    _target: IDCompositionTarget,
    _visual: IDCompositionVisual,
}

pub struct Renderer {
    pub device: ID3D11Device,
    ctx: ID3D11DeviceContext,
    vs: ID3D11VertexShader,
    ps: ID3D11PixelShader,
    consts: ID3D11Buffer,
    sampler: ID3D11SamplerState,
    d2d: ID2D1DeviceContext,
    dwrite: IDWriteFactory,
    picture: Option<Picture>,
    window: Option<Window>,
}

fn compile(entry: PCSTR, target: PCSTR) -> Result<Vec<u8>> {
    let bytes = |b: &ID3DBlob| unsafe { std::slice::from_raw_parts(b.GetBufferPointer() as *const u8, b.GetBufferSize()).to_vec() };
    let mut code = None;
    let mut errors = None;
    let r = unsafe { D3DCompile(SHADER.as_ptr() as _, SHADER.len(), None, None, None, entry, target, 0, 0, &mut code, Some(&mut errors)) };
    if let Err(e) = r {
        let msg = errors.map(|b| String::from_utf8_lossy(&bytes(&b)).into_owned());
        return Err(anyhow!("shader: {e} {}", msg.unwrap_or_default()));
    }
    Ok(bytes(&code.context("no shader code")?))
}

fn color(r: f32, g: f32, b: f32, a: f32) -> D2D1_COLOR_F {
    D2D1_COLOR_F { r, g, b, a }
}

fn rounded(r: Rect, radius: f32) -> D2D1_ROUNDED_RECT {
    D2D1_ROUNDED_RECT { rect: D2D_RECT_F { left: r.x, top: r.y, right: r.x + r.w, bottom: r.y + r.h }, radiusX: radius, radiusY: radius }
}

impl Renderer {
    pub fn new() -> Result<Self> {
        let (device, ctx) = mirror_video::create_device(None).context("D3D11 device")?;
        let vsb = compile(s!("vs"), s!("vs_5_0"))?;
        let psb = compile(s!("ps"), s!("ps_5_0"))?;
        unsafe {
            let (mut vs, mut ps, mut consts, mut sampler) = (None, None, None, None);
            device.CreateVertexShader(&vsb, None, Some(&mut vs))?;
            device.CreatePixelShader(&psb, None, Some(&mut ps))?;
            let bd = D3D11_BUFFER_DESC {
                ByteWidth: size_of::<Consts>() as u32,
                Usage: D3D11_USAGE_DEFAULT,
                BindFlags: D3D11_BIND_CONSTANT_BUFFER.0 as u32,
                ..Default::default()
            };
            device.CreateBuffer(&bd, None, Some(&mut consts))?;
            let sd = D3D11_SAMPLER_DESC {
                Filter: D3D11_FILTER_MIN_MAG_MIP_LINEAR,
                AddressU: D3D11_TEXTURE_ADDRESS_CLAMP,
                AddressV: D3D11_TEXTURE_ADDRESS_CLAMP,
                AddressW: D3D11_TEXTURE_ADDRESS_CLAMP,
                MaxLOD: D3D11_FLOAT32_MAX,
                ..Default::default()
            };
            device.CreateSamplerState(&sd, Some(&mut sampler))?;

            let dxgi: IDXGIDevice = device.cast()?;
            // For reports from other PCs.
            if let Ok(d) = dxgi.GetAdapter().and_then(|a| a.GetDesc()) {
                let name = String::from_utf16_lossy(&d.Description);
                eprintln!("ui: graphics {}", name.trim_end_matches('\0'));
            }
            let factory: ID2D1Factory1 = D2D1CreateFactory(D2D1_FACTORY_TYPE_SINGLE_THREADED, None)?;
            let d2d = factory.CreateDevice(&dxgi)?.CreateDeviceContext(D2D1_DEVICE_CONTEXT_OPTIONS_NONE)?;
            let dwrite: IDWriteFactory = DWriteCreateFactory(DWRITE_FACTORY_TYPE_SHARED)?;
            Ok(Renderer {
                vs: vs.context("vs")?,
                ps: ps.context("ps")?,
                consts: consts.context("cbuffer")?,
                sampler: sampler.context("sampler")?,
                device,
                ctx,
                d2d,
                dwrite,
                picture: None,
                window: None,
            })
        }
    }

    /// Attach a per-pixel-transparent composition swap chain to the window.
    pub fn attach(&mut self, hwnd: HWND, w: i32, h: i32) -> Result<()> {
        unsafe {
            let dxgi: IDXGIDevice = self.device.cast()?;
            let factory: IDXGIFactory2 = dxgi.GetAdapter()?.GetParent()?;
            let desc = DXGI_SWAP_CHAIN_DESC1 {
                Width: w as u32,
                Height: h as u32,
                Format: DXGI_FORMAT_B8G8R8A8_UNORM,
                SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
                BufferUsage: DXGI_USAGE_RENDER_TARGET_OUTPUT,
                BufferCount: 2,
                SwapEffect: DXGI_SWAP_EFFECT_FLIP_SEQUENTIAL,
                AlphaMode: DXGI_ALPHA_MODE_PREMULTIPLIED,
                Scaling: DXGI_SCALING_STRETCH,
                ..Default::default()
            };
            let chain = factory.CreateSwapChainForComposition(&self.device, &desc, None)?;
            let comp: IDCompositionDevice = DCompositionCreateDevice(&dxgi)?;
            let target = comp.CreateTargetForHwnd(hwnd, true)?;
            let visual = comp.CreateVisual()?;
            visual.SetContent(&chain)?;
            target.SetRoot(&visual)?;
            comp.Commit()?;
            self.window = Some(Window { chain, size: (w, h), _comp: comp, _target: target, _visual: visual });
            Ok(())
        }
    }

    pub fn has_picture(&self) -> bool {
        self.picture.is_some()
    }

    /// Height over width of the screen shown, turned upright.
    pub fn aspect(&self) -> Option<f32> {
        self.picture.as_ref().map(|p| p.w.max(p.h) as f32 / p.w.min(p.h).max(1) as f32)
    }

    /// The graphics card was reset, its driver updated or it is gone: everything made on it is dead.
    pub fn lost(&self) -> bool {
        unsafe { self.device.GetDeviceRemovedReason() }.is_err()
    }

    /// Lets go of the window, so that another renderer can take it.
    pub fn detach(&mut self) {
        self.window = None;
    }

    pub fn clear_picture(&mut self) {
        self.picture = None;
    }

    fn picture_of(&mut self, w: u32, h: u32) -> Result<ID3D11Texture2D> {
        if let Some(p) = self.picture.as_ref().filter(|p| p.w == w && p.h == h) {
            return Ok(p.tex.clone());
        }
        let desc = D3D11_TEXTURE2D_DESC {
            Width: w,
            Height: h,
            MipLevels: 1,
            ArraySize: 1,
            Format: DXGI_FORMAT_NV12,
            SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
            Usage: D3D11_USAGE_DEFAULT,
            BindFlags: D3D11_BIND_SHADER_RESOURCE.0 as u32,
            ..Default::default()
        };
        let mut tex = None;
        unsafe { self.device.CreateTexture2D(&desc, None, Some(&mut tex))? };
        let tex: ID3D11Texture2D = tex.context("nv12 texture")?;
        let view = |format| -> Result<ID3D11ShaderResourceView> {
            let d = D3D11_SHADER_RESOURCE_VIEW_DESC {
                Format: format,
                ViewDimension: D3D_SRV_DIMENSION_TEXTURE2D,
                Anonymous: D3D11_SHADER_RESOURCE_VIEW_DESC_0 { Texture2D: D3D11_TEX2D_SRV { MostDetailedMip: 0, MipLevels: 1 } },
            };
            let mut v = None;
            unsafe { self.device.CreateShaderResourceView(&tex, Some(&d), Some(&mut v))? };
            v.context("srv")
        };
        let y = view(DXGI_FORMAT_R8_UNORM)?;
        let uv = view(DXGI_FORMAT_R8G8_UNORM)?;
        self.picture = Some(Picture { tex: tex.clone(), y, uv, w, h });
        Ok(tex)
    }

    /// Copy the visible part of the decoder's array slice into our sampleable texture
    /// (stays on the GPU), so the frame goes straight back to the decoder's small pool.
    pub fn set_frame(&mut self, f: &Frame, screen: Option<(u32, u32)>) -> Result<()> {
        let (w, h) = crate::layout::visible(f.width, f.height, screen);
        let tex = self.picture_of(w, h)?;
        let region = D3D11_BOX { left: 0, top: 0, front: 0, right: w, bottom: h, back: 1 };
        // Single-mip textures: the subresource index is the array slice.
        unsafe { self.ctx.CopySubresourceRegion(&tex, 0, 0, 0, 0, &f.texture, f.slice, Some(&region)) };
        Ok(())
    }

    /// A picture made on the CPU, for screenshots and the demo.
    pub fn set_test_picture(&mut self) -> Result<()> {
        // Half the phone's resolution: quick enough even in a debug build.
        let (w, h) = (602, 1310);
        let data = crate::hooks::test_picture(w, h);
        let tex = self.picture_of(w as u32, h as u32)?;
        unsafe { self.ctx.UpdateSubresource(&tex, 0, None, data.as_ptr() as _, w as u32, 0) };
        Ok(())
    }

    fn draw(&mut self, target: &ID3D11Texture2D, scene: &Scene) -> Result<()> {
        let l = &scene.layout;
        unsafe {
            let mut rtv = None;
            self.device.CreateRenderTargetView(target, None, Some(&mut rtv))?;
            let rtv = rtv.context("rtv")?;
            let (s, c) = l.angle.sin_cos();
            let pic = self.picture.as_ref().filter(|_| scene.card.is_none());
            let consts = Consts {
                center: [l.cx, l.cy],
                half_screen: [l.screen_w / 2.0, l.screen_h / 2.0],
                rot: [c, s],
                radius: l.radius,
                bezel: l.bezel,
                margin: l.margin,
                has_picture: pic.map_or(0.0, |p| if p.w > p.h { 2.0 } else { 1.0 }),
                corner_n: CORNER_N,
                corner_ext: CORNER_EXT,
            };
            self.ctx.UpdateSubresource(&self.consts, 0, None, &consts as *const _ as _, 0, 0);
            self.ctx.ClearRenderTargetView(&rtv, &[0.0; 4]);
            self.ctx.OMSetRenderTargets(Some(&[Some(rtv)]), None);
            let vp = D3D11_VIEWPORT { Width: l.win_w as f32, Height: l.win_h as f32, MaxDepth: 1.0, ..Default::default() };
            self.ctx.RSSetViewports(Some(&[vp]));
            self.ctx.IASetPrimitiveTopology(D3D_PRIMITIVE_TOPOLOGY_TRIANGLELIST);
            self.ctx.VSSetShader(&self.vs, None);
            self.ctx.PSSetShader(&self.ps, None);
            self.ctx.PSSetConstantBuffers(0, Some(&[Some(self.consts.clone())]));
            self.ctx.PSSetSamplers(0, Some(&[Some(self.sampler.clone())]));
            self.ctx.PSSetShaderResources(0, Some(&[pic.map(|p| p.y.clone()), pic.map(|p| p.uv.clone())]));
            self.ctx.Draw(3, 0);
            self.ctx.PSSetShaderResources(0, Some(&[None, None]));
            self.ctx.OMSetRenderTargets(Some(&[None]), None);

            if scene.card.is_none() && scene.bar_alpha <= 0.0 && scene.toast.is_none() {
                return Ok(());
            }
            let surface: IDXGISurface = target.cast()?;
            let props = D2D1_BITMAP_PROPERTIES1 {
                pixelFormat: D2D1_PIXEL_FORMAT { format: DXGI_FORMAT_B8G8R8A8_UNORM, alphaMode: D2D1_ALPHA_MODE_PREMULTIPLIED },
                dpiX: 96.0,
                dpiY: 96.0,
                bitmapOptions: D2D1_BITMAP_OPTIONS_TARGET | D2D1_BITMAP_OPTIONS_CANNOT_DRAW,
                ..Default::default()
            };
            let bitmap = self.d2d.CreateBitmapFromDxgiSurface(&surface, Some(&props))?;
            self.d2d.SetTarget(&bitmap);
            self.d2d.SetTextAntialiasMode(D2D1_TEXT_ANTIALIAS_MODE_GRAYSCALE);
            self.d2d.BeginDraw();
            let drawn = self.overlay(scene);
            let ended = self.d2d.EndDraw(None, None);
            self.d2d.SetTarget(None);
            drawn?;
            ended?;
        }
        Ok(())
    }

    fn brush(&self, c: D2D1_COLOR_F) -> Result<ID2D1SolidColorBrush> {
        unsafe { Ok(self.d2d.CreateSolidColorBrush(&c, None)?) }
    }

    fn text_left(&self, text: &str, size: f32, c: D2D1_COLOR_F, rect: Rect) -> Result<()> {
        self.draw_text(text, size, false, DWRITE_TEXT_ALIGNMENT_LEADING, c, rect)
    }

    fn text(&self, text: &str, size: f32, bold: bool, c: D2D1_COLOR_F, rect: Rect) -> Result<()> {
        self.draw_text(text, size, bold, DWRITE_TEXT_ALIGNMENT_CENTER, c, rect)
    }

    fn draw_text(&self, text: &str, size: f32, bold: bool, align: DWRITE_TEXT_ALIGNMENT, c: D2D1_COLOR_F, rect: Rect) -> Result<()> {
        unsafe {
            let weight = if bold { DWRITE_FONT_WEIGHT_SEMI_BOLD } else { DWRITE_FONT_WEIGHT_NORMAL };
            let fmt = self.dwrite.CreateTextFormat(w!("Segoe UI"), None, weight, DWRITE_FONT_STYLE_NORMAL, DWRITE_FONT_STRETCH_NORMAL, size, w!("en-us"))?;
            fmt.SetTextAlignment(align)?;
            let wide: Vec<u16> = text.encode_utf16().collect();
            let r = D2D_RECT_F { left: rect.x, top: rect.y, right: rect.x + rect.w, bottom: rect.y + rect.h };
            self.d2d.DrawText(&wide, &fmt, &r, &self.brush(c)?, D2D1_DRAW_TEXT_OPTIONS_CLIP, DWRITE_MEASURING_MODE_NATURAL);
            Ok(())
        }
    }

    fn dot(&self, x: f32, y: f32, r: f32, c: D2D1_COLOR_F) -> Result<()> {
        let e = D2D1_ELLIPSE { point: Vector2 { X: x, Y: y }, radiusX: r, radiusY: r };
        unsafe { self.d2d.FillEllipse(&e, &self.brush(c)?) };
        Ok(())
    }

    /// A small pill low on the phone's screen, as the screen is seen.
    fn toast(&self, l: &Layout, message: &str, a: f32) -> Result<()> {
        let k = l.scale;
        let (s, c) = l.angle.sin_cos();
        let seen_w = l.screen_w * c.abs() + l.screen_h * s.abs();
        let seen_h = l.screen_w * s.abs() + l.screen_h * c.abs();
        let (pad, max_w) = (8.0 * k, seen_w * 0.84);
        unsafe {
            let fmt = self.dwrite.CreateTextFormat(w!("Segoe UI"), None, DWRITE_FONT_WEIGHT_NORMAL, DWRITE_FONT_STYLE_NORMAL, DWRITE_FONT_STRETCH_NORMAL, 10.5 * k, w!("en-us"))?;
            fmt.SetTextAlignment(DWRITE_TEXT_ALIGNMENT_CENTER)?;
            let wide: Vec<u16> = message.encode_utf16().collect();
            let text = self.dwrite.CreateTextLayout(&wide, &fmt, max_w - 2.0 * pad, 80.0 * k)?;
            let mut m = DWRITE_TEXT_METRICS::default();
            text.GetMetrics(&mut m)?;
            let h = m.height.min(80.0 * k) + pad;
            let w = (m.width + 2.0 * pad).min(max_w);
            let pill = Rect { x: l.cx - w / 2.0, y: l.cy + seen_h / 2.0 - h - seen_h.min(seen_w) * 0.1, w, h };
            let r = (h / 2.0).min(14.0 * k);
            self.d2d.FillRoundedRectangle(&rounded(pill, r), &self.brush(color(0.1, 0.1, 0.11, 0.72 * a))?);
            let origin = Vector2 { X: l.cx - (max_w - 2.0 * pad) / 2.0, Y: pill.y + pad / 2.0 };
            self.d2d.DrawTextLayout(origin, &text, &self.brush(color(1.0, 1.0, 1.0, 0.85 * a))?, D2D1_DRAW_TEXT_OPTIONS_NONE);
        }
        Ok(())
    }

    fn setup_list(&self, l: &Layout, rows: &[Row]) -> Result<()> {
        let rects = row_rects(l, rows);
        let line = (l.screen_w.min(l.screen_h) / 13.0).round();
        let size = line * 0.56;
        let white = |a| color(1.0, 1.0, 1.0, a);
        if let Some(top) = rects.first() {
            let at = Rect { y: top.y - line * 2.0, h: line * 1.5, ..*top };
            self.text("Set up", size * 1.3, true, white(0.95), at)?;
        }
        for (row, r) in rows.iter().zip(rects) {
            let (mark, tint, ink) = match row.mark {
                Mark::Done => ("\u{2713}", color(0.35, 0.85, 0.45, 1.0), white(0.55)),
                Mark::Missing => ("\u{2717}", color(1.0, 0.45, 0.38, 1.0), white(0.95)),
                Mark::Waiting => ("\u{2022}", white(0.3), white(0.35)),
            };
            self.text_left(mark, size, tint, Rect { w: line, h: line, ..r })?;
            let body = Rect { x: r.x + line, w: r.w - line, h: line, ..r };
            self.text_left(row.name, size, ink, body)?;
            if r.h > line {
                let click = if row.open.is_some() { " Click to open the Store." } else { "" };
                let fix = format!("{}{click}", row.fix);
                self.text_left(&fix, size * 0.82, white(0.62), Rect { y: r.y + line, h: r.h - line, ..body })?;
            }
        }
        Ok(())
    }

    fn overlay(&self, scene: &Scene) -> Result<()> {
        let l = &scene.layout;
        let k = l.scale;
        if let Some(rows) = scene.card.as_ref().and_then(|c| c.rows) {
            self.setup_list(l, rows)?;
        } else if let Some(card) = &scene.card {
            let w = l.screen_w.min(l.screen_h) * 0.84;
            let (x, y) = (l.cx - w / 2.0, l.cy);
            if let Some(phase) = card.spinner {
                for i in 0..8 {
                    let a = i as f32 / 8.0 * std::f32::consts::TAU;
                    let age = (phase * 8.0 - i as f32).rem_euclid(8.0) / 8.0;
                    let (s, c) = a.sin_cos();
                    self.dot(l.cx + c * 13.0 * k, y - 46.0 * k + s * 13.0 * k, 2.6 * k, color(1.0, 1.0, 1.0, 0.9 - age * 0.75))?;
                }
            }
            let size = (l.screen_w / 19.0).max(13.0 * k);
            self.text(card.title, size, true, color(1.0, 1.0, 1.0, 0.95), Rect { x, y: y - 10.0 * k, w, h: size * 1.8 })?;
            self.text(card.detail, size * 0.82, false, color(1.0, 1.0, 1.0, 0.62), Rect { x, y: y - 10.0 * k + size * 2.0, w, h: size * 6.0 })?;
        }
        if let Some((message, a)) = scene.toast {
            self.toast(l, message, a)?;
        }
        let a = scene.bar_alpha;
        if a <= 0.0 {
            return Ok(());
        }
        let fill = self.brush(color(0.16, 0.16, 0.18, 0.96 * a))?;
        let edge = self.brush(color(1.0, 1.0, 1.0, 0.14 * a))?;
        unsafe {
            self.d2d.FillRoundedRectangle(&rounded(l.bar, 8.0 * k), &fill);
            self.d2d.DrawRoundedRectangle(&rounded(l.bar, 8.0 * k), &edge, k, None);
        }
        for (button, r) in button_rects(l) {
            let (cx, cy) = ((r.x + r.w / 2.0).round(), (r.y + r.h / 2.0).round());
            if scene.hover == Some(button) {
                let c = if button == BarButton::Close { color(0.77, 0.17, 0.11, a) } else { color(1.0, 1.0, 1.0, 0.09 * a) };
                let inner = Rect { x: r.x + 2.0 * k, y: r.y + 2.0 * k, w: r.w - 4.0 * k, h: r.h - 4.0 * k };
                unsafe { self.d2d.FillRoundedRectangle(&rounded(inner, 6.0 * k), &self.brush(c)?) };
            }
            let mark = self.brush(color(0.95, 0.95, 0.96, a))?;
            let m = 5.0 * k;
            let p = |dx: f32, dy: f32| Vector2 { X: cx + dx, Y: cy + dy };
            match button {
                BarButton::Close => unsafe {
                    self.d2d.DrawLine(p(-m, -m), p(m, m), &mark, 1.1 * k, None);
                    self.d2d.DrawLine(p(-m, m), p(m, -m), &mark, 1.1 * k, None);
                },
                BarButton::Minimise => unsafe { self.d2d.DrawLine(p(-m, 0.0), p(m, 0.0), &mark, 1.1 * k, None) },
                // Three dots: the list of shortcuts.
                BarButton::Help => {
                    for n in [-1.0, 0.0, 1.0] {
                        self.dot(cx + n * 5.0 * k, cy, 1.5 * k, color(0.95, 0.95, 0.96, a))?;
                    }
                }
            }
        }
        Ok(())
    }

    pub fn present(&mut self, scene: &Scene) -> Result<()> {
        let (w, h) = (scene.layout.win_w, scene.layout.win_h);
        let p = self.window.as_mut().context("no window attached")?;
        let chain = p.chain.clone();
        unsafe {
            if p.size != (w, h) {
                self.ctx.OMSetRenderTargets(None, None);
                self.ctx.Flush();
                chain.ResizeBuffers(0, w as u32, h as u32, DXGI_FORMAT_UNKNOWN, DXGI_SWAP_CHAIN_FLAG(0))?;
                p.size = (w, h);
            }
            let back: ID3D11Texture2D = chain.GetBuffer(0)?;
            self.draw(&back, scene)?;
            chain.Present(1, DXGI_PRESENT(0)).ok()?;
        }
        Ok(())
    }

    /// The phone's screen alone, at the size the phone sends it and turned as it is shown.
    pub fn screen_shot(&mut self, angle: f32) -> Result<(u32, u32, Vec<u8>)> {
        let p = self.picture.as_ref().context("no picture yet")?;
        let (w, h) = (p.w.min(p.h) as f32, p.w.max(p.h) as f32);
        let turned = angle.sin().abs() > 0.5;
        let (win_w, win_h) = if turned { (h, w) } else { (w, h) };
        let layout = Layout {
            scale: 1.0,
            screen_w: w,
            screen_h: h,
            bezel: 0.0,
            radius: 0.0,
            margin: 0.0,
            angle,
            win_w: win_w as i32,
            win_h: win_h as i32,
            cx: win_w / 2.0,
            cy: win_h / 2.0,
            bar: Rect { x: 0.0, y: 0.0, w: 0.0, h: 0.0 },
        };
        let (w, h, mut pixels) = self.capture(&Scene { layout, bar_alpha: 0.0, hover: None, card: None, toast: None })?;
        // The window's smoothed edge would leave a see-through rim.
        pixels.chunks_exact_mut(4).for_each(|px| px[3] = 255);
        Ok((w, h, pixels))
    }

    /// Draw the scene offscreen and return straight-alpha RGBA.
    pub fn capture(&mut self, scene: &Scene) -> Result<(u32, u32, Vec<u8>)> {
        let (w, h) = (scene.layout.win_w as u32, scene.layout.win_h as u32);
        unsafe {
            let mut desc = D3D11_TEXTURE2D_DESC {
                Width: w,
                Height: h,
                MipLevels: 1,
                ArraySize: 1,
                Format: DXGI_FORMAT_B8G8R8A8_UNORM,
                SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
                Usage: D3D11_USAGE_DEFAULT,
                BindFlags: D3D11_BIND_RENDER_TARGET.0 as u32,
                ..Default::default()
            };
            let mut tex = None;
            self.device.CreateTexture2D(&desc, None, Some(&mut tex))?;
            let tex: ID3D11Texture2D = tex.context("shot texture")?;
            self.draw(&tex, scene)?;
            desc.Usage = D3D11_USAGE_STAGING;
            desc.BindFlags = 0;
            desc.CPUAccessFlags = D3D11_CPU_ACCESS_READ.0 as u32;
            let mut staging = None;
            self.device.CreateTexture2D(&desc, None, Some(&mut staging))?;
            let staging: ID3D11Texture2D = staging.context("staging")?;
            self.ctx.CopyResource(&staging, &tex);
            let mut map = D3D11_MAPPED_SUBRESOURCE::default();
            self.ctx.Map(&staging, 0, D3D11_MAP_READ, 0, Some(&mut map))?;
            let mut out = Vec::with_capacity((w * h * 4) as usize);
            for row in 0..h as usize {
                let line = std::slice::from_raw_parts((map.pData as *const u8).add(row * map.RowPitch as usize), w as usize * 4);
                for px in line.chunks_exact(4) {
                    let a = px[3] as u32;
                    let un = |v: u8| (v as u32 * 255 / a.max(1)).min(255) as u8;
                    out.extend([un(px[2]), un(px[1]), un(px[0]), px[3]]);
                }
            }
            self.ctx.Unmap(&staging, 0);
            Ok((w, h, out))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_screenshot_is_the_screen_alone_at_full_size() {
        let mut r = Renderer::new().unwrap();
        r.set_test_picture().unwrap();
        let (w, h, p) = r.screen_shot(0.0).unwrap();
        assert_eq!((w, h, p.len()), (602, 1310, 602 * 1310 * 4));
        // The test picture's top left corner is wallpaper, not a bezel or an empty corner.
        assert!(p[2] > 60 && p[3] == 255, "{:?}", &p[..4]);
        let (w, h, _) = r.screen_shot(std::f32::consts::FRAC_PI_2).unwrap();
        assert_eq!((w, h), (1310, 602));
    }

    #[test]
    fn title_bar_buttons_sit_like_windows_ones() {
        for dpi in [1.0, 1.5] {
            let l = Layout::new(250.0 * dpi, dpi, 0.0);
            let [(_, close), (_, min), (_, menu)] = button_rects(&l);
            assert_eq!((menu.x, close.x + close.w), (l.bar.x, l.bar.x + l.bar.w));
            assert_eq!(min.x + min.w, close.x);
            assert!(menu.x + menu.w < min.x, "room left to drag the window");
            assert!([close, min, menu].iter().all(|r| r.h == l.bar.h && r.w > r.h));
        }
    }
}
