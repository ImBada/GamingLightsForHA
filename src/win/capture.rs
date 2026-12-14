//! Screen capture with DXGI Desktop Duplication.
//!
//! Each new frame is copied into a texture whose mip chain the GPU generates; only one small
//! mip level (about 60×34 pixels) is read back to the CPU. Full-resolution pixels never leave
//! the GPU, which keeps the cost per frame tiny even at 4K.

use windows::core::{Interface, Result};
use windows::Win32::Foundation::HMODULE;
use windows::Win32::Graphics::Direct3D::D3D_DRIVER_TYPE_UNKNOWN;
use windows::Win32::Graphics::Direct3D11::{
    D3D11CreateDevice, ID3D11Device, ID3D11DeviceContext, ID3D11ShaderResourceView, ID3D11Texture2D,
    D3D11_BIND_RENDER_TARGET, D3D11_BIND_SHADER_RESOURCE, D3D11_CPU_ACCESS_READ, D3D11_CREATE_DEVICE_BGRA_SUPPORT,
    D3D11_FORMAT_SUPPORT_MIP_AUTOGEN, D3D11_MAPPED_SUBRESOURCE, D3D11_MAP_READ, D3D11_RESOURCE_MISC_GENERATE_MIPS,
    D3D11_SDK_VERSION, D3D11_TEXTURE2D_DESC, D3D11_USAGE_DEFAULT, D3D11_USAGE_STAGING,
};
use windows::Win32::Graphics::Dxgi::Common::{
    DXGI_FORMAT, DXGI_FORMAT_B8G8R8A8_UNORM, DXGI_FORMAT_B8G8R8X8_UNORM, DXGI_FORMAT_R10G10B10A2_UNORM,
    DXGI_FORMAT_R16G16B16A16_FLOAT, DXGI_FORMAT_R8G8B8A8_UNORM, DXGI_SAMPLE_DESC,
};
use windows::Win32::Graphics::Dxgi::{
    CreateDXGIFactory1, IDXGIAdapter1, IDXGIFactory1, IDXGIOutput, IDXGIOutput1, IDXGIOutput5, IDXGIOutputDuplication,
    IDXGIResource, DXGI_ERROR_ACCESS_LOST, DXGI_ERROR_INVALID_CALL, DXGI_ERROR_WAIT_TIMEOUT, DXGI_OUTDUPL_FRAME_INFO,
};

use crate::color::linear_to_srgb;

/// The read-back image is the smallest mip level that is still at least this wide.
const MIN_GRID_WIDTH: u32 = 48;
const MIN_GRID_HEIGHT: u32 = 16;

pub enum GrabError {
    /// The duplication has to be recreated (resolution change, full-screen switch, UAC prompt, ...).
    Lost,
    Failed(windows::core::Error),
}

struct MipChain {
    src_width: u32,
    src_height: u32,
    format: DXGI_FORMAT,
    texture: ID3D11Texture2D,
    view: ID3D11ShaderResourceView,
    staging: ID3D11Texture2D,
    level: u32,
    width: u32,
    height: u32,
}

pub struct Capturer {
    pub monitor: isize,
    device: ID3D11Device,
    context: ID3D11DeviceContext,
    duplication: IDXGIOutputDuplication,
    chain: Option<MipChain>,
    /// Size of the image written by `grab`.
    pub width: usize,
    pub height: usize,
}

impl Capturer {
    pub fn new(monitor: isize) -> Result<Self> {
        unsafe {
            let factory: IDXGIFactory1 = CreateDXGIFactory1()?;
            let (adapter, output) = find_output(&factory, monitor)?;
            let mut device = None;
            let mut context = None;
            D3D11CreateDevice(
                &adapter,
                D3D_DRIVER_TYPE_UNKNOWN,
                HMODULE::default(),
                D3D11_CREATE_DEVICE_BGRA_SUPPORT,
                None,
                D3D11_SDK_VERSION,
                Some(&mut device),
                None,
                Some(&mut context),
            )?;
            let device = device.ok_or_else(windows::core::Error::empty)?;
            let context = context.ok_or_else(windows::core::Error::empty)?;
            let duplication = duplicate(&output, &device)?;
            Ok(Self { monitor, device, context, duplication, chain: None, width: 0, height: 0 })
        }
    }

    /// Waits up to `timeout_ms` for a new desktop frame and writes its downscaled image to `out`
    /// as packed BGRA8 (`self.width` × `self.height`). Returns `Ok(false)` if nothing changed.
    pub fn grab(&mut self, timeout_ms: u32, out: &mut Vec<u8>) -> std::result::Result<bool, GrabError> {
        unsafe {
            let mut info = DXGI_OUTDUPL_FRAME_INFO::default();
            let mut resource: Option<IDXGIResource> = None;
            if let Err(e) = self.duplication.AcquireNextFrame(timeout_ms, &mut info, &mut resource) {
                return match e.code() {
                    c if c == DXGI_ERROR_WAIT_TIMEOUT => Ok(false),
                    c if c == DXGI_ERROR_ACCESS_LOST || c == DXGI_ERROR_INVALID_CALL => Err(GrabError::Lost),
                    _ => Err(GrabError::Failed(e)),
                };
            }
            // LastPresentTime == 0 means only the mouse pointer moved.
            let fresh = info.LastPresentTime != 0 || self.chain.is_none();
            let copied = match resource {
                Some(r) if fresh => self.copy_frame(&r),
                _ => Ok(false),
            };
            let _ = self.duplication.ReleaseFrame();
            match copied {
                Ok(true) => self.read_back(out).map(|_| true).map_err(GrabError::Failed),
                Ok(false) => Ok(false),
                Err(e) => Err(GrabError::Failed(e)),
            }
        }
    }

    unsafe fn copy_frame(&mut self, resource: &IDXGIResource) -> Result<bool> {
        let frame: ID3D11Texture2D = resource.cast()?;
        let mut desc = D3D11_TEXTURE2D_DESC::default();
        frame.GetDesc(&mut desc);
        let matches = self
            .chain
            .as_ref()
            .is_some_and(|c| c.src_width == desc.Width && c.src_height == desc.Height && c.format == desc.Format);
        if !matches {
            self.chain = Some(self.create_chain(desc.Width, desc.Height, desc.Format)?);
        }
        let chain = self.chain.as_ref().expect("chain was just created");
        self.context.CopySubresourceRegion(&chain.texture, 0, 0, 0, 0, &frame, 0, None);
        Ok(true)
    }

    unsafe fn create_chain(&self, width: u32, height: u32, format: DXGI_FORMAT) -> Result<MipChain> {
        let support = self.device.CheckFormatSupport(format)?;
        if support & D3D11_FORMAT_SUPPORT_MIP_AUTOGEN.0 as u32 == 0 {
            return Err(windows::core::Error::new(
                windows::Win32::Foundation::E_NOTIMPL,
                format!("이 화면 형식({})은 축소를 지원하지 않습니다", format.0),
            ));
        }
        let mut level = 0;
        while (width >> (level + 1)) >= MIN_GRID_WIDTH && (height >> (level + 1)) >= MIN_GRID_HEIGHT {
            level += 1;
        }
        let desc = D3D11_TEXTURE2D_DESC {
            Width: width,
            Height: height,
            MipLevels: level + 1,
            ArraySize: 1,
            Format: format,
            SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
            Usage: D3D11_USAGE_DEFAULT,
            BindFlags: (D3D11_BIND_RENDER_TARGET.0 | D3D11_BIND_SHADER_RESOURCE.0) as u32,
            CPUAccessFlags: 0,
            MiscFlags: D3D11_RESOURCE_MISC_GENERATE_MIPS.0 as u32,
        };
        let mut texture = None;
        self.device.CreateTexture2D(&desc, None, Some(&mut texture))?;
        let texture = texture.ok_or_else(windows::core::Error::empty)?;
        let mut view = None;
        self.device.CreateShaderResourceView(&texture, None, Some(&mut view))?;
        let view = view.ok_or_else(windows::core::Error::empty)?;

        let (w, h) = ((width >> level).max(1), (height >> level).max(1));
        let staging_desc = D3D11_TEXTURE2D_DESC {
            Width: w,
            Height: h,
            MipLevels: 1,
            Usage: D3D11_USAGE_STAGING,
            BindFlags: 0,
            CPUAccessFlags: D3D11_CPU_ACCESS_READ.0 as u32,
            MiscFlags: 0,
            ..desc
        };
        let mut staging = None;
        self.device.CreateTexture2D(&staging_desc, None, Some(&mut staging))?;
        let staging = staging.ok_or_else(windows::core::Error::empty)?;
        crate::log!("캡처: {width}×{height} (형식 {}) → {w}×{h}", format.0);
        Ok(MipChain { src_width: width, src_height: height, format, texture, view, staging, level, width: w, height: h })
    }

    unsafe fn read_back(&mut self, out: &mut Vec<u8>) -> Result<()> {
        let chain = self.chain.as_ref().ok_or_else(windows::core::Error::empty)?;
        self.context.GenerateMips(&chain.view);
        self.context.CopySubresourceRegion(&chain.staging, 0, 0, 0, 0, &chain.texture, chain.level, None);
        let mut mapped = D3D11_MAPPED_SUBRESOURCE::default();
        self.context.Map(&chain.staging, 0, D3D11_MAP_READ, 0, Some(&mut mapped))?;
        let (w, h) = (chain.width as usize, chain.height as usize);
        out.clear();
        out.reserve(w * h * 4);
        for y in 0..h {
            let row = (mapped.pData as *const u8).add(y * mapped.RowPitch as usize);
            convert_row(chain.format, row, w, out);
        }
        self.context.Unmap(&chain.staging, 0);
        self.width = w;
        self.height = h;
        Ok(())
    }
}

/// Appends one row of `format` pixels to `out` as BGRA8.
unsafe fn convert_row(format: DXGI_FORMAT, row: *const u8, width: usize, out: &mut Vec<u8>) {
    match format {
        f if f == DXGI_FORMAT_B8G8R8A8_UNORM || f == DXGI_FORMAT_B8G8R8X8_UNORM => {
            out.extend_from_slice(std::slice::from_raw_parts(row, width * 4));
        }
        f if f == DXGI_FORMAT_R8G8B8A8_UNORM => {
            for px in std::slice::from_raw_parts(row, width * 4).chunks_exact(4) {
                out.extend_from_slice(&[px[2], px[1], px[0], 255]);
            }
        }
        f if f == DXGI_FORMAT_R10G10B10A2_UNORM => {
            for px in std::slice::from_raw_parts(row.cast::<u32>(), width) {
                let c = |shift: u32| (((px >> shift) & 0x3ff) * 255 / 1023) as u8;
                out.extend_from_slice(&[c(20), c(10), c(0), 255]);
            }
        }
        f if f == DXGI_FORMAT_R16G16B16A16_FLOAT => {
            // scRGB: linear, 1.0 = SDR white. Brighter HDR highlights are clipped.
            for px in std::slice::from_raw_parts(row.cast::<u16>(), width * 4).chunks_exact(4) {
                let c = |h: u16| (linear_to_srgb(half_to_f32(h)) * 255.0).round() as u8;
                out.extend_from_slice(&[c(px[2]), c(px[1]), c(px[0]), 255]);
            }
        }
        _ => out.resize(out.len() + width * 4, 0),
    }
}

fn half_to_f32(h: u16) -> f32 {
    let sign = if h & 0x8000 != 0 { -1.0 } else { 1.0 };
    let exp = ((h >> 10) & 0x1f) as i32;
    let frac = (h & 0x3ff) as f32;
    match exp {
        0 => sign * frac * 2f32.powi(-24),
        31 => sign * f32::INFINITY,
        _ => sign * (1.0 + frac / 1024.0) * 2f32.powi(exp - 15),
    }
}

unsafe fn find_output(factory: &IDXGIFactory1, monitor: isize) -> Result<(IDXGIAdapter1, IDXGIOutput)> {
    let mut first: Option<(IDXGIAdapter1, IDXGIOutput)> = None;
    let mut i = 0;
    while let Ok(adapter) = factory.EnumAdapters1(i) {
        let mut j = 0;
        while let Ok(output) = adapter.EnumOutputs(j) {
            let desc = output.GetDesc()?;
            if desc.Monitor.0 as isize == monitor {
                return Ok((adapter, output));
            }
            if first.is_none() && desc.AttachedToDesktop.as_bool() {
                first = Some((adapter.clone(), output.clone()));
            }
            j += 1;
        }
        i += 1;
    }
    first.ok_or_else(|| {
        windows::core::Error::new(windows::Win32::Foundation::E_FAIL, "캡처할 모니터를 찾을 수 없습니다")
    })
}

unsafe fn duplicate(output: &IDXGIOutput, device: &ID3D11Device) -> Result<IDXGIOutputDuplication> {
    // DuplicateOutput1 lets us ask for 8-bit BGRA even on an HDR desktop.
    if let Ok(output5) = output.cast::<IDXGIOutput5>() {
        if let Ok(d) = output5.DuplicateOutput1(device, 0, &[DXGI_FORMAT_B8G8R8A8_UNORM]) {
            return Ok(d);
        }
    }
    output.cast::<IDXGIOutput1>()?.DuplicateOutput(device)
}

#[cfg(test)]
mod tests {
    #[test]
    fn half_floats() {
        assert_eq!(super::half_to_f32(0x3c00), 1.0);
        assert_eq!(super::half_to_f32(0x3800), 0.5);
        assert_eq!(super::half_to_f32(0), 0.0);
    }
}
