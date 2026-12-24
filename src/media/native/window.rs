//! Pictures of a single window (Windows.Graphics.Capture), also while others
//! cover it. The pointer is in them.

use std::collections::VecDeque;
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use windows::Foundation::TypedEventHandler;
use windows::Graphics::Capture::*;
use windows::Graphics::DirectX::Direct3D11::IDirect3DDevice;
use windows::Graphics::DirectX::DirectXPixelFormat;
use windows::Graphics::SizeInt32;
use windows::Win32::Foundation::HWND;
use windows::Win32::Graphics::Direct3D11::*;
use windows::Win32::Graphics::Dxgi::IDXGIDevice;
use windows::Win32::System::WinRT::Direct3D11::*;
use windows::Win32::System::WinRT::Graphics::Capture::IGraphicsCaptureItemInterop;
use windows::core::{Interface, Ref, factory};

use super::screen::{Change, Device};
use crate::media::monitors::{self, Handle};
use crate::media::screen_clock::refresh_period;
use crate::media::windows_list;

/// How long to wait for the first picture; a minimized window has none.
const FIRST_PICTURE: Duration = Duration::from_millis(500);

/// Pictures to keep: up to two may be too new yet, see [`WindowCapture::update`].
const KEPT: usize = 3;

/// Pictures of Windows: those kept, one being copied, one being drawn.
const BUFFERS: i32 = KEPT as i32 + 2;

/// If Windows does not tell how often the screen shows a new picture.
const USUAL_REFRESH: Duration = Duration::from_micros(16_667);

const FORMAT: DirectXPixelFormat = DirectXPixelFormat::B8G8R8A8UIntNormalized;

pub struct WindowCapture {
    window: Handle,
    device: IDirect3DDevice,
    pool: Direct3D11CaptureFramePool,
    /// Size of the pool's pictures. The window is in their upper left corner.
    room: (u32, u32),
    session: GraphicsCaptureSession,
    newest: Arc<Newest>,
    /// Registration of the handler that fills `newest`.
    arrived: i64,
    /// As large as the pool's pictures, once there was one of this size.
    picture: Picture,
    /// Size of the window.
    size: (u32, u32),
}

/// The newest pictures, oldest first, taken from the pool as they arrive: once
/// all its buffers are full, Windows drops new pictures, not old ones.
#[derive(Default)]
struct Newest(Mutex<VecDeque<Direct3D11CaptureFrame>>);

impl Newest {
    fn lock(&self) -> MutexGuard<'_, VecDeque<Direct3D11CaptureFrame>> {
        self.0.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn add(&self, frame: Direct3D11CaptureFrame) {
        let mut frames = self.lock();
        if frames.len() == KEPT {
            close(frames.pop_front());
        }
        frames.push_back(frame);
    }

    /// The newest one shown until then; those before are given back.
    fn take(&self, until: Duration) -> Result<Option<Direct3D11CaptureFrame>> {
        let mut frames = self.lock();
        let mut newest = None;
        while let Some(frame) = frames.front() {
            // The same clock as ours
            let shown = Duration::try_from(frame.SystemRelativeTime()?).unwrap_or_default();
            if shown > until {
                break;
            }
            close(std::mem::replace(&mut newest, frames.pop_front()));
        }
        Ok(newest)
    }
}

/// Give the picture back to the pool.
fn close(frame: Option<Direct3D11CaptureFrame>) {
    if let Some(frame) = frame {
        let _ = frame.Close();
    }
}

struct Picture {
    texture: ID3D11Texture2D,
    view: Option<ID3D11RenderTargetView>,
    room: (u32, u32),
}

impl Picture {
    /// A black one.
    fn new(device: &Device, room: (u32, u32)) -> Result<Self> {
        let texture = device.empty_picture(room)?;
        let picture = Self {
            view: device.target_view(&texture)?,
            texture,
            room,
        };
        picture.clear(device);
        Ok(picture)
    }

    fn clear(&self, device: &Device) {
        if let Some(view) = &self.view {
            // SAFETY: valid view
            unsafe { device.context.ClearRenderTargetView(view, &[0.0; 4]) };
        }
    }
}

fn winrt_size((w, h): (u32, u32)) -> SizeInt32 {
    SizeInt32 {
        Width: w as i32,
        Height: h as i32,
    }
}

/// `None` for a window without area.
fn pixels(size: SizeInt32) -> Option<(u32, u32)> {
    let size = (size.Width.try_into().ok()?, size.Height.try_into().ok()?);
    (size.0 > 0 && size.1 > 0).then_some(size)
}

fn larger(a: (u32, u32), b: (u32, u32)) -> (u32, u32) {
    (a.0.max(b.0), a.1.max(b.1))
}

impl WindowCapture {
    /// Capture `window` with the adapter of the monitor it is on.
    pub fn open(window: Handle) -> Result<(Device, Self)> {
        let monitor = monitors::of_window(window);
        let device = Device::of_monitor(monitor)?;
        if !GraphicsCaptureSession::IsSupported().unwrap_or(false) {
            anyhow::bail!("this Windows cannot capture single windows");
        }
        let opened = Self::with(&device, window, monitor).context("cannot capture the window")?;
        Ok((device, opened))
    }

    fn with(device: &Device, window: Handle, monitor: Option<Handle>) -> Result<Self> {
        let dxgi: IDXGIDevice = device.device.cast()?;
        // SAFETY: valid objects; Windows checks the window
        let (winrt, item) = unsafe {
            let winrt: IDirect3DDevice = CreateDirect3D11DeviceFromDXGIDevice(&dxgi)?.cast()?;
            let interop = factory::<GraphicsCaptureItem, IGraphicsCaptureItemInterop>()?;
            let item: GraphicsCaptureItem = interop.CreateForWindow(HWND(window as *mut _))?;
            (winrt, item)
        };
        let size = pixels(item.Size()?).unwrap_or((16, 16));
        // Room for the maximized window, so that changing its size needs no
        // new buffers
        let room = larger(size, monitor.and_then(monitors::size).unwrap_or(size));
        let pool = Direct3D11CaptureFramePool::CreateFreeThreaded(
            &winrt,
            FORMAT,
            BUFFERS,
            winrt_size(room),
        )?;
        let newest = Arc::new(Newest::default());
        let to = newest.clone();
        let arrived = pool.FrameArrived(&TypedEventHandler::new(
            move |pool: Ref<Direct3D11CaptureFramePool>, _| {
                if let Some(pool) = pool.as_ref() {
                    // "Success" as an error: there is none
                    while let Ok(frame) = pool.TryGetNextFrame() {
                        to.add(frame);
                    }
                }
                Ok(())
            },
        ))?;
        let session = pool.CreateCaptureSession(&item)?;
        // The yellow border around the window; Windows 10 insists on it
        let _ = session.SetIsBorderRequired(false);
        // Else newer versions leave out a picture now and then at 60 Hz
        if let Ok(interval) = Duration::from_millis(1).try_into() {
            let _ = session.SetMinUpdateInterval(interval);
        }
        session.StartCapture()?;
        let mut capture = Self {
            window,
            device: winrt,
            pool,
            room,
            session,
            newest,
            arrived,
            picture: Picture::new(device, room)?,
            size,
        };
        let end = Instant::now() + FIRST_PICTURE;
        while capture.take(device, Duration::MAX)?.is_none() && Instant::now() < end {
            std::thread::sleep(Duration::from_millis(5));
        }
        Ok(capture)
    }

    pub fn size(&self) -> (u32, u32) {
        self.size
    }

    /// The window is in the upper left corner.
    pub fn picture(&self) -> &ID3D11Texture2D {
        &self.picture.texture
    }

    /// Take the newest picture, if there is a new one; a minimized or closed
    /// window keeps its last one.
    ///
    /// Windows hands out pictures about when it wakes us up for the next
    /// frame, now before and now after that. So this takes the newest one that
    /// is half a refresh old: always the one before, and movement stays even.
    pub fn update(&mut self, device: &Device) -> Result<Change> {
        let refresh = refresh_period().unwrap_or(USUAL_REFRESH);
        let until = crate::clock::now().saturating_sub(refresh / 2);
        let change = self
            .take(device, until)
            .context("cannot capture the window")?;
        Ok(change.unwrap_or(Change::Nothing))
    }

    /// Take the newest picture shown until then; `None` if there was none.
    fn take(&mut self, device: &Device, until: Duration) -> Result<Option<Change>> {
        let Some(frame) = self.newest.take(until)? else {
            return Ok(None);
        };
        let taken = self.copy(device, &frame);
        frame.Close()?;
        taken
    }

    fn copy(&mut self, device: &Device, frame: &Direct3D11CaptureFrame) -> Result<Option<Change>> {
        // Of a minimized window there is at most a tiny picture
        let size = pixels(frame.ContentSize()?).filter(|_| !windows_list::minimized(self.window));
        let Some(size) = size else {
            return Ok(None);
        };
        let room = larger(self.room, size);
        if room != self.room {
            // On a larger monitor now: the next picture will be complete
            self.pool
                .Recreate(&self.device, FORMAT, BUFFERS, winrt_size(room))?;
            self.room = room;
            return Ok(None);
        }
        let change = if self.picture.room != room {
            self.picture = Picture::new(device, room)?;
            Change::Picture
        } else if size != self.size {
            // Scaling must not mix the edges with what was there before
            self.picture.clear(device);
            Change::Size
        } else {
            Change::Nothing
        };
        self.size = size;
        let area = D3D11_BOX {
            left: 0,
            top: 0,
            front: 0,
            right: size.0,
            bottom: size.1,
            back: 1,
        };
        // SAFETY: the area is within both textures, which have the same format
        unsafe {
            let access: IDirect3DDxgiInterfaceAccess = frame.Surface()?.cast()?;
            let texture: ID3D11Texture2D = access.GetInterface()?;
            device.context.CopySubresourceRegion(
                &self.picture.texture,
                0,
                0,
                0,
                0,
                &texture,
                0,
                Some(&area),
            );
        }
        Ok(Some(change))
    }
}

impl Drop for WindowCapture {
    fn drop(&mut self) {
        let _ = self.pool.RemoveFrameArrived(self.arrived);
        let _ = self.session.Close();
        let _ = self.pool.Close();
    }
}
