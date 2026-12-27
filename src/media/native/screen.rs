//! Pictures to encode: a monitor (Desktop Duplication) or a moving
//! test pattern, each in a texture that keeps the newest picture.

use anyhow::{Context, Result, bail};
use windows::Win32::Foundation::HMODULE;
use windows::Win32::Graphics::Direct3D::D3D_DRIVER_TYPE_UNKNOWN;
use windows::Win32::Graphics::Direct3D11::*;
use windows::Win32::Graphics::Dxgi::Common::*;
use windows::Win32::Graphics::Dxgi::*;
use windows::core::{HRESULT, Interface};

use super::cursor::Cursor;
use crate::media::monitors::Handle;

/// How long to wait for the first picture of the screen, in ms.
const FIRST_PICTURE_MS: u32 = 500;

/// How the newest picture differs from the last one, apart from its content.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Change {
    Nothing,
    /// Another part of the same texture counts.
    Size,
    /// It is in another texture.
    Picture,
}

/// A Direct3D 11 device.
pub struct Device {
    pub device: ID3D11Device,
    pub context: ID3D11DeviceContext,
    /// The adapter's LUID, as Media Foundation gives it.
    pub adapter: u64,
    /// Whether it has a video processor. The driver of Windows for machines
    /// without graphics card (e.g. virtual ones) has none.
    pub video: bool,
}

impl Device {
    fn new(adapter: &IDXGIAdapter1) -> Result<Self> {
        match Self::with(adapter, true) {
            Err(e) if has_code(&e, DXGI_ERROR_UNSUPPORTED) => Self::with(adapter, false),
            device => device,
        }
    }

    fn with(adapter: &IDXGIAdapter1, video: bool) -> Result<Self> {
        let mut flags = D3D11_CREATE_DEVICE_BGRA_SUPPORT;
        if video {
            flags |= D3D11_CREATE_DEVICE_VIDEO_SUPPORT;
        }
        // SAFETY: valid pointers
        unsafe {
            let (mut device, mut context) = (None, None);
            D3D11CreateDevice(
                adapter,
                D3D_DRIVER_TYPE_UNKNOWN,
                HMODULE::default(),
                flags,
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
            Ok(Self {
                device,
                context: context.context("no device context")?,
                adapter: luid(adapter)?,
                video,
            })
        }
    }

    /// A device of the adapter that has this monitor; `None`: the primary one.
    pub fn of_monitor(monitor: Option<Handle>) -> Result<Self> {
        Self::new(&find_output(monitor)?.0)
    }

    /// A device of the first adapter, which normally has the main screen.
    pub fn first() -> Result<Self> {
        let adapters = adapters()?;
        Self::new(&adapters.first().context("no graphics adapter")?.0)
    }

    /// Like that of a machine without graphics card.
    #[cfg(test)]
    pub fn without_video() -> Result<Self> {
        Self::with(
            &adapters()?.first().context("no graphics adapter")?.0,
            false,
        )
    }

    /// To read `texture` in shaders.
    pub fn shader_view(
        &self,
        texture: &ID3D11Texture2D,
    ) -> Result<Option<ID3D11ShaderResourceView>> {
        let mut view = None;
        // SAFETY: valid pointers
        unsafe {
            self.device
                .CreateShaderResourceView(texture, None, Some(&mut view))?
        };
        Ok(view)
    }

    /// To draw into `texture`.
    pub fn target_view(&self, texture: &ID3D11Texture2D) -> Result<Option<ID3D11RenderTargetView>> {
        let mut view = None;
        // SAFETY: valid pointers
        unsafe {
            self.device
                .CreateRenderTargetView(texture, None, Some(&mut view))?
        };
        Ok(view)
    }

    /// A picture (BGRA) of `size` with these pixels.
    pub fn picture(&self, size: (u32, u32), pixels: &[u8]) -> Result<ID3D11Texture2D> {
        assert_eq!(pixels.len(), (size.0 * size.1 * 4) as usize);
        let picture = self.empty_picture(size)?;
        let data = pixels.as_ptr().cast();
        // SAFETY: the data fits the texture
        unsafe {
            self.context
                .UpdateSubresource(&picture, 0, None, data, size.0 * 4, 0)
        };
        Ok(picture)
    }

    /// A picture (BGRA) of `size` with undefined content.
    pub fn empty_picture(&self, size: (u32, u32)) -> Result<ID3D11Texture2D> {
        self.texture(&picture_desc(size))
    }

    /// The bytes of a picture (BGRA or one byte per pixel).
    #[cfg(test)]
    pub fn read(&self, picture: &ID3D11Texture2D) -> Result<Vec<u8>> {
        let mut desc = D3D11_TEXTURE2D_DESC::default();
        // SAFETY: rows of the mapped texture have the given distance
        unsafe {
            picture.GetDesc(&mut desc);
            desc.Usage = D3D11_USAGE_STAGING;
            desc.BindFlags = 0;
            desc.CPUAccessFlags = D3D11_CPU_ACCESS_READ.0 as u32;
            let staging = self.texture(&desc)?;
            self.context.CopyResource(&staging, picture);
            let mut mapped = D3D11_MAPPED_SUBRESOURCE::default();
            self.context
                .Map(&staging, 0, D3D11_MAP_READ, 0, Some(&mut mapped))?;
            let mut pixels = Vec::new();
            let bytes = if desc.Format == DXGI_FORMAT_R8_UNORM {
                1
            } else {
                4
            };
            for row in 0..desc.Height as usize {
                let data = mapped
                    .pData
                    .cast::<u8>()
                    .add(row * mapped.RowPitch as usize);
                pixels.extend(std::slice::from_raw_parts(
                    data,
                    desc.Width as usize * bytes,
                ));
            }
            self.context.Unmap(&staging, 0);
            Ok(pixels)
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

/// An adapter's LUID, as Media Foundation gives it.
fn luid(adapter: &IDXGIAdapter1) -> Result<u64> {
    // SAFETY: plain values
    let luid = unsafe { adapter.GetDesc1()? }.AdapterLuid;
    Ok(u64::from(luid.LowPart) | (luid.HighPart as u64) << 32)
}

/// All graphics adapters with their LUIDs.
pub fn adapters() -> Result<Vec<(IDXGIAdapter1, u64)>> {
    // SAFETY: plain values
    unsafe {
        let factory: IDXGIFactory1 = CreateDXGIFactory1().context("no DXGI")?;
        (0..)
            .map_while(|i| factory.EnumAdapters1(i).ok())
            .map(|a| luid(&a).map(|l| (a, l)))
            .collect()
    }
}

/// Description of a plain texture in graphics memory.
pub fn texture_desc(
    size: (u32, u32),
    format: DXGI_FORMAT,
    bind: D3D11_BIND_FLAG,
) -> D3D11_TEXTURE2D_DESC {
    D3D11_TEXTURE2D_DESC {
        Width: size.0,
        Height: size.1,
        MipLevels: 1,
        ArraySize: 1,
        Format: format,
        SampleDesc: DXGI_SAMPLE_DESC {
            Count: 1,
            Quality: 0,
        },
        Usage: D3D11_USAGE_DEFAULT,
        BindFlags: bind.0 as u32,
        ..Default::default()
    }
}

/// Texture description for pictures of `size`.
fn picture_desc(size: (u32, u32)) -> D3D11_TEXTURE2D_DESC {
    let bind = D3D11_BIND_RENDER_TARGET | D3D11_BIND_SHADER_RESOURCE;
    texture_desc(size, DXGI_FORMAT_B8G8R8A8_UNORM, bind)
}

/// A monitor, with the device of its adapter.
pub struct Screen {
    output: IDXGIOutput1,
    duplication: Option<IDXGIOutputDuplication>,
    cursor: Cursor,
    pictures: Pictures,
    size: (u32, u32),
}

/// The newest picture of the screen.
struct Pictures {
    /// Without the pointer.
    plain: ID3D11Texture2D,
    plain_view: Option<ID3D11ShaderResourceView>,
    /// With the pointer.
    shown: ID3D11Texture2D,
    shown_view: Option<ID3D11RenderTargetView>,
}

impl Pictures {
    fn new(device: &Device, size: (u32, u32)) -> Result<Self> {
        let desc = picture_desc(size);
        let (plain, shown) = (device.texture(&desc)?, device.texture(&desc)?);
        Ok(Self {
            plain_view: device.shader_view(&plain)?,
            shown_view: device.target_view(&shown)?,
            plain,
            shown,
        })
    }

    fn draw(&self, device: &Device, cursor: &Cursor) {
        // SAFETY: same size and format
        unsafe { device.context.CopyResource(&self.shown, &self.plain) };
        cursor.draw(device, &self.plain_view, &self.shown_view);
    }
}

/// The output of a monitor and its adapter; `None`: the primary monitor, which
/// is at the origin of the desktop.
fn find_output(monitor: Option<Handle>) -> Result<(IDXGIAdapter1, IDXGIOutput1)> {
    for (adapter, _) in adapters()? {
        let mut o = 0;
        // SAFETY: plain values
        unsafe {
            while let Ok(output) = adapter.EnumOutputs(o) {
                let desc = output.GetDesc()?;
                let r = desc.DesktopCoordinates;
                let primary = (r.left, r.top) == (0, 0);
                if monitor.map_or(primary, |m| desc.Monitor.0 as Handle == m) {
                    return Ok((adapter, output.cast()?));
                }
                o += 1;
            }
        }
    }
    bail!("no monitor found")
}

/// LUID of the adapter that has this monitor; `None`: the primary one.
pub fn adapter_of(monitor: Option<Handle>) -> Result<u64> {
    luid(&find_output(monitor)?.0)
}

impl Screen {
    pub fn open(monitor: Option<Handle>) -> Result<(Device, Self)> {
        let (adapter, output) = find_output(monitor)?;
        let device = Device::new(&adapter)?;
        let duplication = duplicate(&output, &device).context("cannot capture the screen")?;
        // SAFETY: plain values
        let desc = unsafe { duplication.GetDesc() };
        let size = (desc.ModeDesc.Width, desc.ModeDesc.Height);
        let mut screen = Self {
            output,
            duplication: Some(duplication),
            cursor: Cursor::new(&device)?,
            pictures: Pictures::new(&device, size)?,
            size,
        };
        screen.update(&device, FIRST_PICTURE_MS)?;
        Ok((device, screen))
    }

    pub fn size(&self) -> (u32, u32) {
        self.size
    }

    pub fn picture(&self) -> &ID3D11Texture2D {
        &self.pictures.shown
    }

    /// Take the newest picture, waiting up to `wait_ms` for one.
    pub fn update(&mut self, device: &Device, wait_ms: u32) -> Result<Change> {
        if self.duplication.is_none() {
            return self.reopen(device);
        }
        match self.acquire(device, wait_ms) {
            // Other desktop (lock screen, UAC), new mode, full-screen game;
            // any call to the duplication may be the one to report it
            Err(e) if access_lost(&e) => {
                self.duplication = None;
                self.reopen(device)
            }
            result => result
                .context("cannot capture the screen")
                .map(|()| Change::Nothing),
        }
    }

    /// Take the newest picture from the duplication.
    fn acquire(&mut self, device: &Device, wait_ms: u32) -> Result<()> {
        let duplication = self.duplication.as_ref().context("no capture")?;
        let mut info = DXGI_OUTDUPL_FRAME_INFO::default();
        let mut resource = None;
        // SAFETY: valid pointers; the frame is released right after copying
        unsafe {
            match duplication.AcquireNextFrame(wait_ms, &mut info, &mut resource) {
                Ok(()) => {}
                Err(e) if e.code() == DXGI_ERROR_WAIT_TIMEOUT => return Ok(()),
                Err(e) => return Err(e.into()),
            }
            let mut changed = self.cursor.update(device, duplication, &info)?;
            if let Some(r) = resource.filter(|_| info.LastPresentTime != 0) {
                let texture: ID3D11Texture2D = r.cast()?;
                device.context.CopyResource(&self.pictures.plain, &texture);
                changed = true;
            }
            duplication.ReleaseFrame()?;
            if changed {
                self.pictures.draw(device, &self.cursor);
            }
        }
        Ok(())
    }

    /// Capture again after losing access; keeps the last picture while that
    /// fails (e.g. on the secure desktop).
    fn reopen(&mut self, device: &Device) -> Result<Change> {
        let Ok(duplication) = duplicate(&self.output, device) else {
            return Ok(Change::Nothing);
        };
        // SAFETY: plain values
        let desc = unsafe { duplication.GetDesc() };
        let size = (desc.ModeDesc.Width, desc.ModeDesc.Height);
        self.duplication = Some(duplication);
        if size == self.size {
            return Ok(Change::Nothing);
        }
        self.pictures = Pictures::new(device, size)?;
        self.size = size;
        Ok(Change::Picture)
    }
}

/// Whether Windows took the screen away; capturing again may work.
fn access_lost(e: &anyhow::Error) -> bool {
    has_code(e, DXGI_ERROR_ACCESS_LOST)
}

fn has_code(e: &anyhow::Error, code: HRESULT) -> bool {
    e.downcast_ref::<windows::core::Error>()
        .is_some_and(|e| e.code() == code)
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
        let device = Device::first()?;
        let grey = GREY.to_ne_bytes().repeat((size.0 * size.1) as usize);
        let picture = device.picture(size, &grey)?;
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
