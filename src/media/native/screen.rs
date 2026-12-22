//! Pictures to encode: the primary monitor (Desktop Duplication) or a moving
//! test pattern, each in a texture that keeps the newest picture.

use anyhow::{Context, Result, bail};
use windows::Win32::Foundation::HMODULE;
use windows::Win32::Graphics::Direct3D::D3D_DRIVER_TYPE_UNKNOWN;
use windows::Win32::Graphics::Direct3D11::*;
use windows::Win32::Graphics::Dxgi::Common::*;
use windows::Win32::Graphics::Dxgi::*;
use windows::core::Interface;

/// How long to wait for the first picture of the screen, in ms.
const FIRST_PICTURE_MS: u32 = 500;

/// A Direct3D 11 device with video support.
pub struct Device {
    pub device: ID3D11Device,
    pub context: ID3D11DeviceContext,
    /// The adapter's LUID, as Media Foundation gives it.
    pub adapter: u64,
}

impl Device {
    fn new(adapter: &IDXGIAdapter1) -> Result<Self> {
        // SAFETY: valid pointers
        unsafe {
            let (mut device, mut context) = (None, None);
            D3D11CreateDevice(
                adapter,
                D3D_DRIVER_TYPE_UNKNOWN,
                HMODULE::default(),
                D3D11_CREATE_DEVICE_BGRA_SUPPORT | D3D11_CREATE_DEVICE_VIDEO_SUPPORT,
                None,
                D3D11_SDK_VERSION,
                Some(&mut device),
                None,
                Some(&mut context),
            )
            .context("cannot use the graphics adapter")?;
            let device: ID3D11Device = device.context("no device")?;
            // the encoder uses it from its own threads
            let _ = device
                .cast::<ID3D11Multithread>()?
                .SetMultithreadProtected(true);
            let luid = adapter.GetDesc1()?.AdapterLuid;
            Ok(Self {
                device,
                context: context.context("no device context")?,
                adapter: u64::from(luid.LowPart) | (luid.HighPart as u64) << 32,
            })
        }
    }

    /// A texture for pictures (BGRA) or frames.
    pub fn texture(&self, desc: &D3D11_TEXTURE2D_DESC) -> Result<ID3D11Texture2D> {
        let mut texture = None;
        // SAFETY: valid pointers
        unsafe { self.device.CreateTexture2D(desc, None, Some(&mut texture)) }
            .context("cannot create texture")?;
        texture.context("no texture")
    }
}

/// Texture description for pictures of `size`.
fn picture_desc(size: (u32, u32)) -> D3D11_TEXTURE2D_DESC {
    D3D11_TEXTURE2D_DESC {
        Width: size.0,
        Height: size.1,
        MipLevels: 1,
        ArraySize: 1,
        Format: DXGI_FORMAT_B8G8R8A8_UNORM,
        SampleDesc: DXGI_SAMPLE_DESC {
            Count: 1,
            Quality: 0,
        },
        Usage: D3D11_USAGE_DEFAULT,
        BindFlags: (D3D11_BIND_RENDER_TARGET.0 | D3D11_BIND_SHADER_RESOURCE.0) as u32,
        ..Default::default()
    }
}

/// The primary monitor, with the device of its adapter.
pub struct Screen {
    output: IDXGIOutput1,
    duplication: Option<IDXGIOutputDuplication>,
    picture: ID3D11Texture2D,
    size: (u32, u32),
}

/// The output at the origin of the desktop and its adapter.
fn primary_output() -> Result<(IDXGIAdapter1, IDXGIOutput1)> {
    // SAFETY: plain values
    unsafe {
        let factory: IDXGIFactory1 = CreateDXGIFactory1().context("no DXGI")?;
        let mut a = 0;
        while let Ok(adapter) = factory.EnumAdapters1(a) {
            let mut o = 0;
            while let Ok(output) = adapter.EnumOutputs(o) {
                let r = output.GetDesc()?.DesktopCoordinates;
                if (r.left, r.top) == (0, 0) {
                    return Ok((adapter, output.cast()?));
                }
                o += 1;
            }
            a += 1;
        }
    }
    bail!("no monitor found")
}

impl Screen {
    pub fn open() -> Result<(Device, Self)> {
        let (adapter, output) = primary_output()?;
        let device = Device::new(&adapter)?;
        let duplication = duplicate(&output, &device).context("cannot capture the screen")?;
        // SAFETY: plain values
        let desc = unsafe { duplication.GetDesc() };
        let size = (desc.ModeDesc.Width, desc.ModeDesc.Height);
        let mut screen = Self {
            output,
            duplication: Some(duplication),
            picture: device.texture(&picture_desc(size))?,
            size,
        };
        screen.update(&device, FIRST_PICTURE_MS)?;
        Ok((device, screen))
    }

    pub fn size(&self) -> (u32, u32) {
        self.size
    }

    pub fn picture(&self) -> &ID3D11Texture2D {
        &self.picture
    }

    /// Take the newest picture, waiting up to `wait_ms` for one. Returns
    /// whether the screen changed its size (then `picture` is a new texture).
    pub fn update(&mut self, device: &Device, wait_ms: u32) -> Result<bool> {
        let Some(duplication) = &self.duplication else {
            return self.reopen(device);
        };
        let mut info = DXGI_OUTDUPL_FRAME_INFO::default();
        let mut resource = None;
        // SAFETY: valid pointers; the frame is released right after copying
        unsafe {
            match duplication.AcquireNextFrame(wait_ms, &mut info, &mut resource) {
                Ok(()) => {}
                Err(e) if e.code() == DXGI_ERROR_WAIT_TIMEOUT => return Ok(false),
                // Other desktop (lock screen, UAC), new mode, full-screen game
                Err(e) if e.code() == DXGI_ERROR_ACCESS_LOST => {
                    self.duplication = None;
                    return self.reopen(device);
                }
                Err(e) => return Err(e).context("cannot capture the screen"),
            }
            if let Some(r) = resource.filter(|_| info.LastPresentTime != 0) {
                let texture: ID3D11Texture2D = r.cast()?;
                device.context.CopyResource(&self.picture, &texture);
            }
            duplication.ReleaseFrame()?;
        }
        Ok(false)
    }

    /// Capture again after losing access; keeps the last picture while that
    /// fails (e.g. on the secure desktop).
    fn reopen(&mut self, device: &Device) -> Result<bool> {
        let Ok(duplication) = duplicate(&self.output, device) else {
            return Ok(false);
        };
        // SAFETY: plain values
        let desc = unsafe { duplication.GetDesc() };
        let size = (desc.ModeDesc.Width, desc.ModeDesc.Height);
        self.duplication = Some(duplication);
        if size == self.size {
            return Ok(false);
        }
        self.picture = device.texture(&picture_desc(size))?;
        self.size = size;
        Ok(true)
    }
}

fn duplicate(output: &IDXGIOutput1, device: &Device) -> Result<IDXGIOutputDuplication> {
    // SAFETY: plain values
    Ok(unsafe { output.DuplicateOutput(&device.device)? })
}

/// A moving test pattern: a white square crossing a grey picture.
pub struct TestPattern {
    picture: ID3D11Texture2D,
    size: (u32, u32),
    /// Pixels of the square.
    square: Vec<u32>,
    /// Pixels of the background where the square was.
    background: Vec<u32>,
    side: u32,
    frame: u32,
}

const GREY: u32 = 0xff40_4040;
const WHITE: u32 = 0xffff_ffff;

impl TestPattern {
    pub fn open(size: (u32, u32)) -> Result<(Device, Self)> {
        // SAFETY: plain values
        let adapter = unsafe {
            let factory: IDXGIFactory1 = CreateDXGIFactory1().context("no DXGI")?;
            factory.EnumAdapters1(0).context("no graphics adapter")?
        };
        let device = Device::new(&adapter)?;
        let picture = device.texture(&picture_desc(size))?;
        let grey = vec![GREY; (size.0 * size.1) as usize];
        // SAFETY: the data fits the texture
        unsafe {
            device.context.UpdateSubresource(
                &picture,
                0,
                None,
                grey.as_ptr().cast(),
                size.0 * 4,
                0,
            );
        }
        let side = (size.1 / 4).max(2);
        let pixels = (side * side) as usize;
        let pattern = Self {
            picture,
            size,
            square: vec![WHITE; pixels],
            background: vec![GREY; pixels],
            side,
            frame: 0,
        };
        Ok((device, pattern))
    }

    pub fn size(&self) -> (u32, u32) {
        self.size
    }

    pub fn picture(&self) -> &ID3D11Texture2D {
        &self.picture
    }

    /// Move the square on.
    pub fn update(&mut self, device: &Device) {
        let (w, h) = self.size;
        let s = self.side;
        let at = |frame: u32| {
            let x = frame * 8 % (w - s).max(1);
            let y = (h - s) / 2;
            D3D11_BOX {
                left: x,
                top: y,
                front: 0,
                right: x + s,
                bottom: y + s,
                back: 1,
            }
        };
        let (old, new) = (at(self.frame), at(self.frame + 1));
        self.frame += 1;
        // SAFETY: the data fits the boxes
        unsafe {
            let c = &device.context;
            c.UpdateSubresource(
                &self.picture,
                0,
                Some(&old),
                self.background.as_ptr().cast(),
                s * 4,
                0,
            );
            c.UpdateSubresource(
                &self.picture,
                0,
                Some(&new),
                self.square.as_ptr().cast(),
                s * 4,
                0,
            );
        }
    }
}
