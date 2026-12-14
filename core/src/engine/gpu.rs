//! GPU screen grab for the Windows engine: DXGI Desktop Duplication hands over the desktop as a Direct3D texture,
//! the D3D11 video processor converts it to NV12 (BT.709, limited range) on the GPU, and only the small NV12
//! picture is copied back to RAM for the encoder. Nothing is converted on the CPU.
//! Anything that goes wrong (no duplication in a VM or a locked session, device lost, ...) is reported as an Err and the
//! engine falls back to the GDI grab, so this file can only make things faster, never break the engine.
use windows::core::Interface;
use windows::Win32::Foundation::{BOOL, HMODULE, RECT};
use windows::Win32::Graphics::Direct3D::D3D_DRIVER_TYPE_UNKNOWN;
use windows::Win32::Graphics::Direct3D11::*;
use windows::Win32::Graphics::Dxgi::Common::*;
use windows::Win32::Graphics::Dxgi::*;

pub struct GpuCap {
    _dev: ID3D11Device,
    ctx: ID3D11DeviceContext,
    vctx: ID3D11VideoContext,
    venum: ID3D11VideoProcessorEnumerator,
    vp: ID3D11VideoProcessor,
    vdev: ID3D11VideoDevice,
    dup: IDXGIOutputDuplication,
    nv12: ID3D11Texture2D,
    out_view: ID3D11VideoProcessorOutputView,
    stage: ID3D11Texture2D,
    w: u32,
    h: u32,
    pub name: String,
}

fn e<T: std::fmt::Display>(what: &str, er: T) -> String { format!("{what}: {er}") }

impl GpuCap {
    pub unsafe fn new(rect: RECT, w: u32, h: u32) -> Result<GpuCap, String> {
        let factory: IDXGIFactory1 = CreateDXGIFactory1().map_err(|x| e("DXGI factory", x))?;
        let mut found: Option<(IDXGIAdapter1, IDXGIOutput, String)> = None;
        let mut ai = 0;
        'outer: while let Ok(ad) = factory.EnumAdapters1(ai) {
            ai += 1;
            let mut oi = 0;
            while let Ok(out) = ad.EnumOutputs(oi) {
                oi += 1;
                if let Ok(d) = out.GetDesc() {
                    let r = d.DesktopCoordinates;
                    if r.left == rect.left && r.top == rect.top && r.right == rect.right && r.bottom == rect.bottom {
                        let name = ad.GetDesc1().map(|d| String::from_utf16_lossy(&d.Description).trim_end_matches('\0').to_string()).unwrap_or_default();
                        found = Some((ad.clone(), out.clone(), name));
                        break 'outer;
                    }
                }
            }
        }
        let (adapter, output, name) = found.ok_or("no matching DXGI output")?;
        let base: IDXGIAdapter = adapter.cast().map_err(|x| e("adapter", x))?;
        let mut dev: Option<ID3D11Device> = None;
        let mut ctx: Option<ID3D11DeviceContext> = None;
        D3D11CreateDevice(
            &base,
            D3D_DRIVER_TYPE_UNKNOWN,
            HMODULE::default(),
            D3D11_CREATE_DEVICE_FLAG(D3D11_CREATE_DEVICE_BGRA_SUPPORT.0 | D3D11_CREATE_DEVICE_VIDEO_SUPPORT.0),
            None,
            D3D11_SDK_VERSION,
            Some(&mut dev),
            None,
            Some(&mut ctx),
        )
        .map_err(|x| e("D3D11 device", x))?;
        let dev = dev.ok_or("no D3D11 device")?;
        let ctx = ctx.ok_or("no D3D11 context")?;
        let out1: IDXGIOutput1 = output.cast().map_err(|x| e("IDXGIOutput1", x))?;
        let dup = out1.DuplicateOutput(&dev).map_err(|x| e("desktop duplication", x))?;

        let vdev: ID3D11VideoDevice = dev.cast().map_err(|x| e("video device", x))?;
        let vctx: ID3D11VideoContext = ctx.cast().map_err(|x| e("video context", x))?;
        let desc = D3D11_VIDEO_PROCESSOR_CONTENT_DESC {
            InputFrameFormat: D3D11_VIDEO_FRAME_FORMAT_PROGRESSIVE,
            InputFrameRate: DXGI_RATIONAL { Numerator: 60, Denominator: 1 },
            InputWidth: w,
            InputHeight: h,
            OutputFrameRate: DXGI_RATIONAL { Numerator: 60, Denominator: 1 },
            OutputWidth: w,
            OutputHeight: h,
            Usage: D3D11_VIDEO_USAGE_PLAYBACK_NORMAL,
        };
        let venum = vdev.CreateVideoProcessorEnumerator(&desc).map_err(|x| e("video processor enumerator", x))?;
        let vp = vdev.CreateVideoProcessor(&venum, 0).map_err(|x| e("video processor", x))?;
        // BT.709, 16-235 out; full-range RGB in
        let cs_out = D3D11_VIDEO_PROCESSOR_COLOR_SPACE { _bitfield: (1 << 2) | (1 << 4) };
        let cs_in = D3D11_VIDEO_PROCESSOR_COLOR_SPACE { _bitfield: 2 << 4 };
        vctx.VideoProcessorSetOutputColorSpace(&vp, &cs_out);
        vctx.VideoProcessorSetStreamColorSpace(&vp, 0, &cs_in);

        let mk = |usage: D3D11_USAGE, bind: u32, cpu: u32| D3D11_TEXTURE2D_DESC {
            Width: w,
            Height: h,
            MipLevels: 1,
            ArraySize: 1,
            Format: DXGI_FORMAT_NV12,
            SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
            Usage: usage,
            BindFlags: bind,
            CPUAccessFlags: cpu,
            MiscFlags: 0,
        };
        let mut nv12: Option<ID3D11Texture2D> = None;
        dev.CreateTexture2D(&mk(D3D11_USAGE_DEFAULT, D3D11_BIND_RENDER_TARGET.0 as u32, 0), None, Some(&mut nv12)).map_err(|x| e("NV12 texture", x))?;
        let nv12 = nv12.ok_or("no NV12 texture")?;
        let mut stage: Option<ID3D11Texture2D> = None;
        dev.CreateTexture2D(&mk(D3D11_USAGE_STAGING, 0, D3D11_CPU_ACCESS_READ.0 as u32), None, Some(&mut stage)).map_err(|x| e("staging texture", x))?;
        let stage = stage.ok_or("no staging texture")?;
        let ovd = D3D11_VIDEO_PROCESSOR_OUTPUT_VIEW_DESC {
            ViewDimension: D3D11_VPOV_DIMENSION_TEXTURE2D,
            ..Default::default()
        };
        let mut ov: Option<ID3D11VideoProcessorOutputView> = None;
        vdev.CreateVideoProcessorOutputView(&nv12, &venum, &ovd, Some(&mut ov)).map_err(|x| e("output view", x))?;
        let out_view = ov.ok_or("no output view")?;
        Ok(GpuCap { _dev: dev, ctx, vctx, venum, vp, vdev, dup, nv12, out_view, stage, w, h, name })
    }

    /// Grabs the newest desktop picture into `out` (NV12, w*h*3/2 bytes). Ok(false) = nothing changed, `out` is untouched.
    pub unsafe fn grab(&mut self, out: &mut [u8]) -> Result<bool, String> {
        let mut info = DXGI_OUTDUPL_FRAME_INFO::default();
        let mut res: Option<IDXGIResource> = None;
        match self.dup.AcquireNextFrame(8, &mut info, &mut res) {
            Ok(()) => {}
            Err(er) if er.code() == DXGI_ERROR_WAIT_TIMEOUT => return Ok(false),
            Err(er) => return Err(e("AcquireNextFrame", er)),
        }
        let r = (|| -> Result<(), String> {
            let tex: ID3D11Texture2D = res.ok_or("no frame")?.cast().map_err(|x| e("frame texture", x))?;
            let ivd = D3D11_VIDEO_PROCESSOR_INPUT_VIEW_DESC { FourCC: 0, ViewDimension: D3D11_VPIV_DIMENSION_TEXTURE2D, ..Default::default() };
            let mut iv: Option<ID3D11VideoProcessorInputView> = None;
            self.vdev.CreateVideoProcessorInputView(&tex, &self.venum, &ivd, Some(&mut iv)).map_err(|x| e("input view", x))?;
            let stream = D3D11_VIDEO_PROCESSOR_STREAM { Enable: BOOL(1), pInputSurface: std::mem::ManuallyDrop::new(iv), ..Default::default() };
            let streams = [stream];
            let b = self.vctx.VideoProcessorBlt(&self.vp, &self.out_view, 0, &streams);
            let [s] = streams;
            drop(std::mem::ManuallyDrop::into_inner(s.pInputSurface));
            b.map_err(|x| e("video processor blt", x))?;
            self.ctx.CopyResource(&self.stage, &self.nv12);
            let mut m = D3D11_MAPPED_SUBRESOURCE::default();
            self.ctx.Map(&self.stage, 0, D3D11_MAP_READ, 0, Some(&mut m)).map_err(|x| e("map", x))?;
            let (w, h) = (self.w as usize, self.h as usize);
            let pitch = m.RowPitch as usize;
            let base = m.pData as *const u8;
            for y in 0..h {
                std::ptr::copy_nonoverlapping(base.add(y * pitch), out.as_mut_ptr().add(y * w), w);
            }
            let uv = base.add(pitch * h);
            for y in 0..h / 2 {
                std::ptr::copy_nonoverlapping(uv.add(y * pitch), out.as_mut_ptr().add(w * h + y * w), w);
            }
            self.ctx.Unmap(&self.stage, 0);
            Ok(())
        })();
        let _ = self.dup.ReleaseFrame();
        r.map(|_| true)
    }
}
