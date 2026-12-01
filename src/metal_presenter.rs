#![cfg(target_os = "macos")]

use crate::codec::DirtyBounds;
use crate::ui_draw::UiRect;
use crate::video_decoder::DecodedVideoFrame;
use objc2::rc::Retained;
use objc2::runtime::ProtocolObject;
use objc2_app_kit::NSView;
use objc2_foundation::{NSString, NSSize};
use objc2_io_surface::IOSurfaceRef;
use objc2_metal::{
    MTLCommandBuffer, MTLCommandEncoder, MTLCommandQueue, MTLCreateSystemDefaultDevice, MTLDevice,
    MTLLibrary, MTLLoadAction, MTLOrigin, MTLPixelFormat, MTLPrimitiveType, MTLRegion,
    MTLRenderCommandEncoder, MTLRenderPassDescriptor, MTLRenderPipelineDescriptor,
    MTLRenderPipelineState, MTLResourceOptions, MTLSize, MTLStorageMode, MTLStoreAction,
    MTLTexture, MTLTextureDescriptor, MTLTextureUsage,
};
use objc2_quartz_core::{CAMetalDrawable, CAMetalLayer};
use raw_window_handle::{HasWindowHandle, RawWindowHandle};
use std::ffi::c_void;
use std::io;
use std::ptr::NonNull;
use std::time::Instant;
use winit::window::Window;

const SHADER_SOURCE: &str = r#"
#include <metal_stdlib>
using namespace metal;

struct QuadUniforms {
    float2 origin;
    float2 size;
    float2 viewport_size;
    float2 tex_size;
    uint use_catmull;
    uint _pad;
};

struct VsOut {
    float4 pos [[position]];
    float2 uv;
};

vertex VsOut vs_quad(uint vid [[vertex_id]], constant QuadUniforms& u [[buffer(0)]]) {
    const float2 corners[4] = {
        float2(0.0, 0.0),
        float2(1.0, 0.0),
        float2(0.0, 1.0),
        float2(1.0, 1.0)
    };
    float2 c = corners[vid];
    float2 px = u.origin + c * u.size;
    float2 ndc;
    ndc.x = (px.x / u.viewport_size.x) * 2.0 - 1.0;
    ndc.y = 1.0 - (px.y / u.viewport_size.y) * 2.0;

    VsOut out;
    out.pos = float4(ndc, 0.0, 1.0);
    out.uv = c;
    return out;
}

inline float4 catmull_weights(float t) {
    float t2 = t * t;
    float t3 = t2 * t;
    return float4(
        -0.5 * t + t2 - 0.5 * t3,
        1.0 - 2.5 * t2 + 1.5 * t3,
        0.5 * t + 2.0 * t2 - 1.5 * t3,
        -0.5 * t2 + 0.5 * t3
    );
}

inline float3 sample_catmull_9tap(
    texture2d<float, access::sample> tex,
    float2 uv,
    float2 tex_size
) {
    constexpr sampler lin_s(coord::normalized, address::clamp_to_edge, filter::linear);
    float2 inv_size = 1.0 / tex_size;
    float2 pos = uv * tex_size - 0.5;
    float2 base = floor(pos);
    float2 f = saturate(pos - base);

    float4 wx = catmull_weights(f.x);
    float4 wy = catmull_weights(f.y);

    float w12x = wx.y + wx.z;
    float w12y = wy.y + wy.z;
    float off12x = wx.z / w12x;
    float off12y = wy.z / w12y;

    float tx[3] = {
        (base.x - 0.5) * inv_size.x,
        (base.x + 0.5 + off12x) * inv_size.x,
        (base.x + 2.5) * inv_size.x
    };
    float ty[3] = {
        (base.y - 0.5) * inv_size.y,
        (base.y + 0.5 + off12y) * inv_size.y,
        (base.y + 2.5) * inv_size.y
    };
    float gx[3] = { wx.x, w12x, wx.w };
    float gy[3] = { wy.x, w12y, wy.w };

    float3 sum = float3(0.0);
    for (int j = 0; j < 3; ++j) {
        float3 row =
            tex.sample(lin_s, float2(tx[0], ty[j])).rgb * gx[0] +
            tex.sample(lin_s, float2(tx[1], ty[j])).rgb * gx[1] +
            tex.sample(lin_s, float2(tx[2], ty[j])).rgb * gx[2];
        sum += row * gy[j];
    }
    return saturate(sum);
}

fragment float4 fs_catmull_rom(
    VsOut in [[stage_in]],
    texture2d<float, access::sample> tex [[texture(0)]],
    constant QuadUniforms& u [[buffer(0)]]
) {
    if (u.use_catmull == 0u) {
        constexpr sampler near_s(coord::normalized, address::clamp_to_edge, filter::nearest);
        return float4(tex.sample(near_s, in.uv).rgb, 1.0);
    }
    return float4(sample_catmull_9tap(tex, in.uv, u.tex_size), 1.0);
}

fragment float4 fs_catmull_rom_nv12(
    VsOut in [[stage_in]],
    texture2d<float, access::sample> tex_y [[texture(0)]],
    texture2d<float, access::sample> tex_uv [[texture(1)]],
    constant QuadUniforms& u [[buffer(0)]]
) {
    constexpr sampler near_s(coord::normalized, address::clamp_to_edge, filter::nearest);
    constexpr sampler lin_s(coord::normalized, address::clamp_to_edge, filter::linear);

    float y_raw = (u.use_catmull == 0u)
        ? tex_y.sample(near_s, in.uv).r
        : sample_catmull_9tap(tex_y, in.uv, u.tex_size).r;
    float2 uv_raw = tex_uv.sample(lin_s, in.uv).rg;

    // BT.709 video-range ('420v') -> full-range RGB
    float y = (y_raw - 16.0 / 255.0) * (255.0 / 219.0);
    float cb = (uv_raw.x - 128.0 / 255.0) * (255.0 / 224.0);
    float cr = (uv_raw.y - 128.0 / 255.0) * (255.0 / 224.0);
    float3 rgb = float3(
        y + 1.5748 * cr,
        y - 0.187324 * cb - 0.468124 * cr,
        y + 1.8556 * cb
    );
    return float4(saturate(rgb), 1.0);
}

fragment float4 fs_overlay(
    VsOut in [[stage_in]],
    texture2d<float, access::read> tex [[texture(0)]],
    constant QuadUniforms& u [[buffer(0)]]
) {
    int2 max_coord = int2(u.tex_size) - 1;
    int2 coord = clamp(int2(floor(in.uv * u.tex_size)), int2(0), max_coord);
    float4 c = tex.read(uint2(coord));
    return float4(c.rgb, 1.0);
}
"#;

#[repr(C)]
#[derive(Clone, Copy)]
struct QuadUniforms {
    origin: [f32; 2],
    size: [f32; 2],
    viewport_size: [f32; 2],
    tex_size: [f32; 2],
    use_catmull: u32,
    _pad: u32,
}

pub struct MetalPresenter {
    device: Retained<ProtocolObject<dyn MTLDevice>>,
    queue: Retained<ProtocolObject<dyn MTLCommandQueue>>,
    layer: Retained<CAMetalLayer>,
    catmull_pipeline: Retained<ProtocolObject<dyn MTLRenderPipelineState>>,
    catmull_nv12_pipeline: Retained<ProtocolObject<dyn MTLRenderPipelineState>>,
    overlay_pipeline: Retained<ProtocolObject<dyn MTLRenderPipelineState>>,
    remote_tex: Option<Retained<ProtocolObject<dyn MTLTexture>>>,
    remote_size: (u32, u32),
    overlay_tex: Option<Retained<ProtocolObject<dyn MTLTexture>>>,
    overlay_size: (u32, u32),
}

impl MetalPresenter {
    pub fn new(window: &Window) -> io::Result<Self> {
        let device = MTLCreateSystemDefaultDevice()
            .ok_or_else(|| io::Error::other("Metal device unavailable"))?;
        let queue = device
            .newCommandQueue()
            .ok_or_else(|| io::Error::other("Failed to create Metal command queue"))?;

        let (catmull_pipeline, catmull_nv12_pipeline, overlay_pipeline) =
            build_pipelines(&device)?;

        let layer = CAMetalLayer::new();
        layer.setDevice(Some(&device));
        layer.setPixelFormat(MTLPixelFormat::BGRA8Unorm);
        layer.setFramebufferOnly(true);
        layer.setMaximumDrawableCount(3);
        layer.setDisplaySyncEnabled(false);

        let scale = window.scale_factor();
        let size = window.inner_size();
        layer.setContentsScale(scale);
        layer.setDrawableSize(NSSize::new(
            size.width.max(1) as f64,
            size.height.max(1) as f64,
        ));

        let handle = window
            .window_handle()
            .map_err(|e| io::Error::other(format!("window_handle failed: {e}")))?;
        let RawWindowHandle::AppKit(appkit) = handle.as_raw() else {
            return Err(io::Error::other("Expected AppKit window handle"));
        };
        let ns_view: &NSView = unsafe { &*(appkit.ns_view.as_ptr() as *const NSView) };
        ns_view.setWantsLayer(true);
        ns_view.setLayer(Some(&layer));

        Ok(Self {
            device,
            queue,
            layer,
            catmull_pipeline,
            catmull_nv12_pipeline,
            overlay_pipeline,
            remote_tex: None,
            remote_size: (0, 0),
            overlay_tex: None,
            overlay_size: (0, 0),
        })
    }

    pub fn resize(&mut self, width: u32, height: u32, scale_factor: f64) {
        self.layer.setContentsScale(scale_factor);
        self.layer
            .setDrawableSize(NSSize::new(width.max(1) as f64, height.max(1) as f64));
    }

    pub fn upload_remote_dirty(
        &mut self,
        pixels: &[u32],
        src_w: u32,
        src_h: u32,
        dirty: Option<DirtyBounds>,
        force_full: bool,
    ) {
        if src_w == 0 || src_h == 0 || pixels.len() < (src_w as usize * src_h as usize) {
            return;
        }
        let recreated = if self.remote_size != (src_w, src_h) || self.remote_tex.is_none() {
            self.remote_tex = create_shared_texture(&self.device, src_w, src_h);
            self.remote_size = (src_w, src_h);
            true
        } else {
            false
        };
        let Some(tex) = &self.remote_tex else {
            return;
        };

        let bounds = if recreated || force_full {
            DirtyBounds {
                min_x: 0,
                min_y: 0,
                max_x: src_w as u16,
                max_y: src_h as u16,
            }
        } else if let Some(b) = dirty {
            b
        } else {
            return;
        };

        upload_texture_region(tex, pixels, src_w as usize, src_h as usize, bounds);
    }

    pub fn present_viewer(
        &mut self,
        win_w: u32,
        win_h: u32,
        vp: UiRect,
        toolbar: Option<(&[u32], u32, u32)>,
    ) {
        let Some(drawable) = self.layer.nextDrawable() else {
            return;
        };
        let Some(cmd_buf) = self.queue.commandBuffer() else {
            return;
        };

        let pass = make_clear_pass(&drawable.texture(), 10.0 / 255.0, 13.0 / 255.0, 18.0 / 255.0);
        if let Some(enc) = cmd_buf.renderCommandEncoderWithDescriptor(&pass) {
            if let Some(remote_tex) = &self.remote_tex
                && self.remote_size.0 > 0
                && self.remote_size.1 > 0
                && vp.w > 0
                && vp.h > 0
            {
                let use_catmull = if vp.w as u32 == self.remote_size.0 && vp.h as u32 == self.remote_size.1 {
                    0
                } else {
                    1
                };
                let uniforms = QuadUniforms {
                    origin: [vp.x as f32, vp.y as f32],
                    size: [vp.w as f32, vp.h as f32],
                    viewport_size: [win_w as f32, win_h as f32],
                    tex_size: [self.remote_size.0 as f32, self.remote_size.1 as f32],
                    use_catmull,
                    _pad: 0,
                };
                draw_quad(&enc, &self.catmull_pipeline, remote_tex, &uniforms);
            }

            self.present_toolbar_overlay(&enc, win_w, win_h, toolbar);
            enc.endEncoding();
        }

        let mtl_drawable: &ProtocolObject<dyn objc2_metal::MTLDrawable> =
            ProtocolObject::from_ref(&*drawable);
        cmd_buf.presentDrawable(mtl_drawable);
        cmd_buf.commit();
    }

    pub fn present_viewer_nv12(
        &mut self,
        frame: &DecodedVideoFrame,
        win_w: u32,
        win_h: u32,
        vp: UiRect,
        toolbar: Option<(&[u32], u32, u32)>,
    ) {
        let Some(iosurf_ptr) = frame.iosurface_ptr() else {
            return;
        };
        let iosurf: &IOSurfaceRef = unsafe { &*(iosurf_ptr.as_ptr() as *const IOSurfaceRef) };
        let y_tex = create_iosurface_texture(
            &self.device,
            iosurf,
            0,
            MTLPixelFormat::R8Unorm,
            frame.width,
            frame.height,
        );
        let uv_tex = create_iosurface_texture(
            &self.device,
            iosurf,
            1,
            MTLPixelFormat::RG8Unorm,
            (frame.width / 2).max(1),
            (frame.height / 2).max(1),
        );
        let (Some(y_tex), Some(uv_tex)) = (y_tex, uv_tex) else {
            return;
        };

        let Some(drawable) = self.layer.nextDrawable() else {
            return;
        };
        let Some(cmd_buf) = self.queue.commandBuffer() else {
            return;
        };

        let pass = make_clear_pass(&drawable.texture(), 10.0 / 255.0, 13.0 / 255.0, 18.0 / 255.0);
        if let Some(enc) = cmd_buf.renderCommandEncoderWithDescriptor(&pass) {
            if frame.width > 0 && frame.height > 0 && vp.w > 0 && vp.h > 0 {
                let use_catmull =
                    if vp.w as u32 == frame.width && vp.h as u32 == frame.height {
                        0
                    } else {
                        1
                    };
                let uniforms = QuadUniforms {
                    origin: [vp.x as f32, vp.y as f32],
                    size: [vp.w as f32, vp.h as f32],
                    viewport_size: [win_w as f32, win_h as f32],
                    tex_size: [frame.width as f32, frame.height as f32],
                    use_catmull,
                    _pad: 0,
                };
                draw_nv12_quad(&enc, &self.catmull_nv12_pipeline, &y_tex, &uv_tex, &uniforms);
            }

            self.present_toolbar_overlay(&enc, win_w, win_h, toolbar);
            enc.endEncoding();
        }

        let mtl_drawable: &ProtocolObject<dyn objc2_metal::MTLDrawable> =
            ProtocolObject::from_ref(&*drawable);
        cmd_buf.presentDrawable(mtl_drawable);
        cmd_buf.commit();
    }

    fn present_toolbar_overlay(
        &mut self,
        enc: &ProtocolObject<dyn MTLRenderCommandEncoder>,
        win_w: u32,
        win_h: u32,
        toolbar: Option<(&[u32], u32, u32)>,
    ) {
        if let Some((tb_pixels, tb_w, tb_h)) = toolbar
            && tb_w > 0
            && tb_h > 0
            && tb_pixels.len() >= (tb_w as usize * tb_h as usize)
        {
            if self.overlay_size != (tb_w, tb_h) || self.overlay_tex.is_none() {
                self.overlay_tex = create_shared_texture(&self.device, tb_w, tb_h);
                self.overlay_size = (tb_w, tb_h);
            }
            if let Some(ov_tex) = &self.overlay_tex {
                upload_texture_region(
                    ov_tex,
                    tb_pixels,
                    tb_w as usize,
                    tb_h as usize,
                    DirtyBounds {
                        min_x: 0,
                        min_y: 0,
                        max_x: tb_w as u16,
                        max_y: tb_h as u16,
                    },
                );
                let bar_y = win_h.saturating_sub(tb_h) as f32;
                let uniforms = QuadUniforms {
                    origin: [0.0, bar_y],
                    size: [tb_w as f32, tb_h as f32],
                    viewport_size: [win_w as f32, win_h as f32],
                    tex_size: [tb_w as f32, tb_h as f32],
                    use_catmull: 0,
                    _pad: 0,
                };
                draw_quad(enc, &self.overlay_pipeline, ov_tex, &uniforms);
            }
        }
    }

    pub fn present_lobby(&mut self, pixels: &[u32], win_w: u32, win_h: u32) {
        if win_w == 0 || win_h == 0 || pixels.len() < (win_w as usize * win_h as usize) {
            return;
        }
        if self.overlay_size != (win_w, win_h) || self.overlay_tex.is_none() {
            self.overlay_tex = create_shared_texture(&self.device, win_w, win_h);
            self.overlay_size = (win_w, win_h);
        }
        let Some(ov_tex) = &self.overlay_tex else {
            return;
        };
        upload_texture_region(
            ov_tex,
            pixels,
            win_w as usize,
            win_h as usize,
            DirtyBounds {
                min_x: 0,
                min_y: 0,
                max_x: win_w as u16,
                max_y: win_h as u16,
            },
        );

        let Some(drawable) = self.layer.nextDrawable() else {
            return;
        };
        let Some(cmd_buf) = self.queue.commandBuffer() else {
            return;
        };
        let pass = make_clear_pass(&drawable.texture(), 13.0 / 255.0, 17.0 / 255.0, 23.0 / 255.0);
        if let Some(enc) = cmd_buf.renderCommandEncoderWithDescriptor(&pass) {
            let uniforms = QuadUniforms {
                origin: [0.0, 0.0],
                size: [win_w as f32, win_h as f32],
                viewport_size: [win_w as f32, win_h as f32],
                tex_size: [win_w as f32, win_h as f32],
                use_catmull: 0,
                _pad: 0,
            };
            draw_quad(&enc, &self.overlay_pipeline, ov_tex, &uniforms);
            enc.endEncoding();
        }
        let mtl_drawable: &ProtocolObject<dyn objc2_metal::MTLDrawable> =
            ProtocolObject::from_ref(&*drawable);
        cmd_buf.presentDrawable(mtl_drawable);
        cmd_buf.commit();
    }
}

/// Offscreen Metal benchmark helper: measures full texture upload + GPU Catmull-Rom scale (ms).
pub fn benchmark_metal_catmull(
    src_w: u32,
    src_h: u32,
    dst_w: u32,
    dst_h: u32,
    iters: usize,
) -> io::Result<(f64, f64)> {
    let device = MTLCreateSystemDefaultDevice()
        .ok_or_else(|| io::Error::other("Metal device unavailable"))?;
    let queue = device
        .newCommandQueue()
        .ok_or_else(|| io::Error::other("Failed to create Metal command queue"))?;
    let (catmull_pipeline, _, _) = build_pipelines(&device)?;

    let src_tex = create_shared_texture(&device, src_w, src_h)
        .ok_or_else(|| io::Error::other("Failed to create Metal source texture"))?;

    let target_desc = unsafe {
        MTLTextureDescriptor::texture2DDescriptorWithPixelFormat_width_height_mipmapped(
            MTLPixelFormat::BGRA8Unorm,
            dst_w as usize,
            dst_h as usize,
            false,
        )
    };
    target_desc.setUsage(MTLTextureUsage::RenderTarget);
    target_desc.setStorageMode(MTLStorageMode::Private);
    let target_tex = device
        .newTextureWithDescriptor(&target_desc)
        .ok_or_else(|| io::Error::other("Failed to create Metal render target"))?;

    let src: Vec<u32> = (0..(src_w as usize * src_h as usize))
        .map(|i| (i as u32).wrapping_mul(2654435761) & 0x00FF_FFFF)
        .collect();
    let full = DirtyBounds {
        min_x: 0,
        min_y: 0,
        max_x: src_w as u16,
        max_y: src_h as u16,
    };

    let uniforms = QuadUniforms {
        origin: [0.0, 0.0],
        size: [dst_w as f32, dst_h as f32],
        viewport_size: [dst_w as f32, dst_h as f32],
        tex_size: [src_w as f32, src_h as f32],
        use_catmull: 1,
        _pad: 0,
    };

    // Warmup
    upload_texture_region(&src_tex, &src, src_w as usize, src_h as usize, full);
    if let Some(cmd_buf) = queue.commandBuffer() {
        let pass = make_clear_pass(&target_tex, 0.0, 0.0, 0.0);
        if let Some(enc) = cmd_buf.renderCommandEncoderWithDescriptor(&pass) {
            draw_quad(&enc, &catmull_pipeline, &src_tex, &uniforms);
            enc.endEncoding();
        }
        cmd_buf.commit();
        cmd_buf.waitUntilCompleted();
    }

    let mut upload_secs = 0.0f64;
    let mut gpu_secs = 0.0f64;
    for _ in 0..iters {
        let t0 = Instant::now();
        upload_texture_region(&src_tex, &src, src_w as usize, src_h as usize, full);
        upload_secs += t0.elapsed().as_secs_f64();

        let t1 = Instant::now();
        if let Some(cmd_buf) = queue.commandBuffer() {
            let pass = make_clear_pass(&target_tex, 0.0, 0.0, 0.0);
            if let Some(enc) = cmd_buf.renderCommandEncoderWithDescriptor(&pass) {
                draw_quad(&enc, &catmull_pipeline, &src_tex, &uniforms);
                enc.endEncoding();
            }
            cmd_buf.commit();
            cmd_buf.waitUntilCompleted();
        }
        gpu_secs += t1.elapsed().as_secs_f64();
    }

    let n = iters.max(1) as f64;
    Ok(((upload_secs * 1000.0) / n, (gpu_secs * 1000.0) / n))
}

type PipelineState = Retained<ProtocolObject<dyn MTLRenderPipelineState>>;

fn build_pipelines(
    device: &ProtocolObject<dyn MTLDevice>,
) -> io::Result<(PipelineState, PipelineState, PipelineState)> {
    let src = NSString::from_str(SHADER_SOURCE);
    let library = device
        .newLibraryWithSource_options_error(&src, None)
        .map_err(|e| io::Error::other(format!("Metal shader compile failed: {e:?}")))?;

    let vs_name = NSString::from_str("vs_quad");
    let fs_cat_name = NSString::from_str("fs_catmull_rom");
    let fs_nv12_name = NSString::from_str("fs_catmull_rom_nv12");
    let fs_ov_name = NSString::from_str("fs_overlay");

    let vs = library
        .newFunctionWithName(&vs_name)
        .ok_or_else(|| io::Error::other("missing vs_quad"))?;
    let fs_cat = library
        .newFunctionWithName(&fs_cat_name)
        .ok_or_else(|| io::Error::other("missing fs_catmull_rom"))?;
    let fs_nv12 = library
        .newFunctionWithName(&fs_nv12_name)
        .ok_or_else(|| io::Error::other("missing fs_catmull_rom_nv12"))?;
    let fs_ov = library
        .newFunctionWithName(&fs_ov_name)
        .ok_or_else(|| io::Error::other("missing fs_overlay"))?;

    let desc = MTLRenderPipelineDescriptor::new();
    desc.setVertexFunction(Some(&vs));
    desc.setFragmentFunction(Some(&fs_cat));
    unsafe {
        desc.colorAttachments()
            .objectAtIndexedSubscript(0)
            .setPixelFormat(MTLPixelFormat::BGRA8Unorm);
    }
    let catmull = device
        .newRenderPipelineStateWithDescriptor_error(&desc)
        .map_err(|e| io::Error::other(format!("Metal pipeline error: {e:?}")))?;

    desc.setFragmentFunction(Some(&fs_nv12));
    let catmull_nv12 = device
        .newRenderPipelineStateWithDescriptor_error(&desc)
        .map_err(|e| io::Error::other(format!("Metal NV12 pipeline error: {e:?}")))?;

    desc.setFragmentFunction(Some(&fs_ov));
    let overlay = device
        .newRenderPipelineStateWithDescriptor_error(&desc)
        .map_err(|e| io::Error::other(format!("Metal overlay pipeline error: {e:?}")))?;

    Ok((catmull, catmull_nv12, overlay))
}

fn create_iosurface_texture(
    device: &ProtocolObject<dyn MTLDevice>,
    iosurface: &IOSurfaceRef,
    plane: usize,
    pixel_format: MTLPixelFormat,
    width: u32,
    height: u32,
) -> Option<Retained<ProtocolObject<dyn MTLTexture>>> {
    let desc = unsafe {
        MTLTextureDescriptor::texture2DDescriptorWithPixelFormat_width_height_mipmapped(
            pixel_format,
            width as usize,
            height as usize,
            false,
        )
    };
    desc.setUsage(MTLTextureUsage::ShaderRead);
    desc.setStorageMode(MTLStorageMode::Shared);
    device.newTextureWithDescriptor_iosurface_plane(&desc, iosurface, plane)
}

fn create_shared_texture(
    device: &ProtocolObject<dyn MTLDevice>,
    width: u32,
    height: u32,
) -> Option<Retained<ProtocolObject<dyn MTLTexture>>> {
    let desc = unsafe {
        MTLTextureDescriptor::texture2DDescriptorWithPixelFormat_width_height_mipmapped(
            MTLPixelFormat::BGRA8Unorm,
            width as usize,
            height as usize,
            false,
        )
    };
    desc.setUsage(MTLTextureUsage::ShaderRead);
    desc.setStorageMode(MTLStorageMode::Shared);
    desc.setResourceOptions(MTLResourceOptions::StorageModeShared);
    device.newTextureWithDescriptor(&desc)
}

fn upload_texture_region(
    tex: &ProtocolObject<dyn MTLTexture>,
    pixels: &[u32],
    src_w: usize,
    src_h: usize,
    bounds: DirtyBounds,
) {
    let x0 = (bounds.min_x as usize).min(src_w);
    let y0 = (bounds.min_y as usize).min(src_h);
    let x1 = (bounds.max_x as usize).min(src_w);
    let y1 = (bounds.max_y as usize).min(src_h);
    if x0 >= x1 || y0 >= y1 {
        return;
    }
    let region = MTLRegion {
        origin: MTLOrigin { x: x0, y: y0, z: 0 },
        size: MTLSize {
            width: x1 - x0,
            height: y1 - y0,
            depth: 1,
        },
    };
    let bytes_per_row = src_w * 4;
    unsafe {
        let ptr = pixels.as_ptr().add(y0 * src_w + x0) as *const c_void;
        if let Some(nn) = NonNull::new(ptr as *mut c_void) {
            tex.replaceRegion_mipmapLevel_withBytes_bytesPerRow(region, 0, nn, bytes_per_row);
        }
    }
}

fn make_clear_pass(
    target: &ProtocolObject<dyn MTLTexture>,
    r: f64,
    g: f64,
    b: f64,
) -> Retained<MTLRenderPassDescriptor> {
    let pass = MTLRenderPassDescriptor::renderPassDescriptor();
    unsafe {
        let att = pass.colorAttachments().objectAtIndexedSubscript(0);
        att.setTexture(Some(target));
        att.setLoadAction(MTLLoadAction::Clear);
        att.setStoreAction(MTLStoreAction::Store);
        att.setClearColor(objc2_metal::MTLClearColor {
            red: r,
            green: g,
            blue: b,
            alpha: 1.0,
        });
    }
    pass
}

fn draw_quad(
    enc: &ProtocolObject<dyn MTLRenderCommandEncoder>,
    pipeline: &ProtocolObject<dyn MTLRenderPipelineState>,
    tex: &ProtocolObject<dyn MTLTexture>,
    uniforms: &QuadUniforms,
) {
    enc.setRenderPipelineState(pipeline);
    let ptr = uniforms as *const QuadUniforms as *mut c_void;
    if let Some(nn) = NonNull::new(ptr) {
        let len = std::mem::size_of::<QuadUniforms>();
        unsafe {
            enc.setVertexBytes_length_atIndex(nn, len, 0);
            enc.setFragmentBytes_length_atIndex(nn, len, 0);
        }
    }
    unsafe {
        enc.setFragmentTexture_atIndex(Some(tex), 0);
        enc.drawPrimitives_vertexStart_vertexCount(MTLPrimitiveType::TriangleStrip, 0, 4);
    }
}

fn draw_nv12_quad(
    enc: &ProtocolObject<dyn MTLRenderCommandEncoder>,
    pipeline: &ProtocolObject<dyn MTLRenderPipelineState>,
    y_tex: &ProtocolObject<dyn MTLTexture>,
    uv_tex: &ProtocolObject<dyn MTLTexture>,
    uniforms: &QuadUniforms,
) {
    enc.setRenderPipelineState(pipeline);
    let ptr = uniforms as *const QuadUniforms as *mut c_void;
    if let Some(nn) = NonNull::new(ptr) {
        let len = std::mem::size_of::<QuadUniforms>();
        unsafe {
            enc.setVertexBytes_length_atIndex(nn, len, 0);
            enc.setFragmentBytes_length_atIndex(nn, len, 0);
        }
    }
    unsafe {
        enc.setFragmentTexture_atIndex(Some(y_tex), 0);
        enc.setFragmentTexture_atIndex(Some(uv_tex), 1);
        enc.drawPrimitives_vertexStart_vertexCount(MTLPrimitiveType::TriangleStrip, 0, 4);
    }
}
