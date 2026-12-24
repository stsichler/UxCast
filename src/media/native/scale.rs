//! Scaling and colour conversion: the video processor of Direct3D 11 turns the
//! picture of the screen into an NV12 frame of the output size, in graphics
//! memory. Where there is none, a shader does it, for frames in system memory.

use std::mem::ManuallyDrop;

use anyhow::{Context, Result};
use windows::Win32::Foundation::RECT;
use windows::Win32::Graphics::Direct3D11::*;
use windows::Win32::Graphics::Dxgi::Common::*;
use windows::core::Interface;

use super::screen::Device;
use super::shader::Shader;
use crate::media::video::Zoom;

/// Output frames that get a view; the encoder's pool has fewer.
const OUTPUTS: usize = 16;

pub enum Scaler {
    Processor(Processor),
    Shader(ShaderScaler),
}

impl Scaler {
    /// From the upper left `input_size` of `input` to frames of `output_size`.
    pub fn new(
        device: &Device,
        input: &ID3D11Texture2D,
        input_size: (u32, u32),
        output_size: (u32, u32),
        zoom: Zoom,
        fps: u32,
    ) -> Result<Self> {
        let sizes = (input_size, output_size);
        Ok(if device.video {
            Self::Processor(Processor::new(device, input, sizes, zoom, fps)?)
        } else {
            Self::Shader(ShaderScaler::new(device, input, sizes, zoom)?)
        })
    }

    /// Another part of the same picture counts from now on.
    pub fn resize(&mut self, input_size: (u32, u32)) {
        match self {
            Self::Processor(p) => p.resize(input_size),
            Self::Shader(s) => s.resize(input_size),
        }
    }

    /// Format and height of a texture for frames of `height`.
    pub fn output_format(&self, height: u32) -> (DXGI_FORMAT, u32) {
        match self {
            Self::Processor(_) => (DXGI_FORMAT_NV12, height),
            // The same bytes, but any driver can draw into it
            Self::Shader(_) => (DXGI_FORMAT_R8_UNORM, height / 2 * 3),
        }
    }

    /// Draw the picture into `slice` of `output`.
    pub fn blit(&mut self, device: &Device, output: &ID3D11Texture2D, slice: u32) -> Result<()> {
        match self {
            Self::Processor(p) => p.blit(output, slice),
            Self::Shader(s) => s.blit(device, output),
        }
    }
}

/// Brightness in the upper two thirds, below it Cb and Cr in turns. BT.709,
/// 16-235 like the video processor.
const NV12: &str = "
Texture2D<float4> picture : register(t0);
SamplerState between : register(s0);
cbuffer Areas : register(b0) {
    float4 dest; // left, top, right, bottom
    float2 scale, offset; // from the output to 0..1 in the picture
    float height; float3 unused;
};

float3 rgb(float2 at) {
    return picture.SampleLevel(between, at * scale + offset, 0).rgb;
}

bool outside(float2 at) {
    return any(at < dest.xy) || any(at > dest.zw);
}

static const float3 WEIGHTS = float3(0.2126, 0.7152, 0.0722);

float colour(float4 position : SV_Position) : SV_Target {
    float2 at = position.xy;
    [branch] if (at.y < height) {
        if (outside(at)) return 16 / 255.0;
        return (16 + 219 * dot(rgb(at), WEIGHTS)) / 255;
    }
    // Colours belong to the left one of two pixels, between two rows
    float2 block = float2(floor(at.x / 2), floor(at.y - height)) * 2;
    if (outside(block + 1)) return 128 / 255.0;
    float3 c = (rgb(block + float2(0, 1)) + rgb(block + 1)) / 2;
    float y = dot(c, WEIGHTS);
    bool blue = frac(at.x / 2) < 0.5;
    return (128 + 224 * (blue ? (c.b - y) / 1.8556 : (c.r - y) / 1.5748)) / 255;
}
";

/// Constants of the shader.
#[derive(Clone, Copy)]
#[repr(C)]
struct Areas {
    dest: [f32; 4],
    scale: [f32; 2],
    offset: [f32; 2],
    height: f32,
    unused: [f32; 3],
}

pub struct ShaderScaler {
    shader: Shader<Areas>,
    areas: Areas,
    input: Option<ID3D11ShaderResourceView>,
    /// Size of the whole input texture.
    room: (u32, u32),
    size: (u32, u32),
    zoom: Zoom,
    output: Option<(ID3D11Texture2D, Option<ID3D11RenderTargetView>)>,
}

impl ShaderScaler {
    fn new(
        device: &Device,
        input: &ID3D11Texture2D,
        (input_size, size): ((u32, u32), (u32, u32)),
        zoom: Zoom,
    ) -> Result<Self> {
        let mut scaler = Self {
            shader: Shader::new(device, NV12)?,
            areas: Areas {
                dest: [0.0; 4],
                scale: [0.0; 2],
                offset: [0.0; 2],
                height: size.1 as f32,
                unused: [0.0; 3],
            },
            input: device.shader_view(input)?,
            room: size_of_texture(input),
            size,
            zoom,
            output: None,
        };
        scaler.resize(input_size);
        Ok(scaler)
    }

    fn resize(&mut self, input_size: (u32, u32)) {
        let (s, d) = rects(input_size, self.size, self.zoom);
        let axis = |s0: i32, s1: i32, d0: i32, d1: i32, size: u32| {
            let scale = (s1 - s0) as f32 / (d1 - d0) as f32;
            let size = size as f32;
            (scale / size, (s0 as f32 - d0 as f32 * scale) / size)
        };
        let (sx, ox) = axis(s.left, s.right, d.left, d.right, self.room.0);
        let (sy, oy) = axis(s.top, s.bottom, d.top, d.bottom, self.room.1);
        self.areas.dest = [d.left, d.top, d.right, d.bottom].map(|v| v as f32);
        self.areas.scale = [sx, sy];
        self.areas.offset = [ox, oy];
    }

    fn blit(&mut self, device: &Device, output: &ID3D11Texture2D) -> Result<()> {
        if self.output.as_ref().is_none_or(|(t, _)| t != output) {
            self.output = Some((output.clone(), device.target_view(output)?));
        }
        let target = self.output.as_ref().and_then(|(_, view)| view.clone());
        let area = (0, 0, self.size.0, self.size.1 / 2 * 3);
        let pictures = [self.input.clone()];
        self.shader
            .draw(device, &self.areas, pictures, &target, area);
        Ok(())
    }
}

pub struct Processor {
    device: ID3D11VideoDevice,
    context: ID3D11VideoContext,
    enumerator: ID3D11VideoProcessorEnumerator,
    processor: ID3D11VideoProcessor,
    input: ID3D11VideoProcessorInputView,
    /// Views of output frames: texture, array slice, view.
    outputs: Vec<(ID3D11Texture2D, u32, ID3D11VideoProcessorOutputView)>,
    size: (u32, u32),
    zoom: Zoom,
}

fn size_of_texture(texture: &ID3D11Texture2D) -> (u32, u32) {
    let mut desc = D3D11_TEXTURE2D_DESC::default();
    // SAFETY: valid pointer
    unsafe { texture.GetDesc(&mut desc) };
    (desc.Width, desc.Height)
}

/// Rectangle from position and size.
fn rect(x: u32, y: u32, w: u32, h: u32) -> RECT {
    RECT {
        left: x as i32,
        top: y as i32,
        right: (x + w) as i32,
        bottom: (y + h) as i32,
    }
}

/// Part of the input to show, and where in the output (see [`Zoom`]).
fn rects(input: (u32, u32), output: (u32, u32), zoom: Zoom) -> (RECT, RECT) {
    let ((iw, ih), (ow, oh)) = (input, output);
    let all_in = rect(0, 0, iw, ih);
    let all_out = rect(0, 0, ow, oh);
    // compare iw/ih with ow/oh
    let (wide, high) = (u64::from(iw) * u64::from(oh), u64::from(ih) * u64::from(ow));
    match zoom {
        Zoom::Stretch => (all_in, all_out),
        Zoom::Fit if wide > high => {
            let h = (u64::from(ow) * u64::from(ih) / u64::from(iw)) as u32 & !1;
            (all_in, rect(0, ((oh - h) / 2) & !1, ow, h))
        }
        Zoom::Fit => {
            let w = (u64::from(oh) * u64::from(iw) / u64::from(ih)) as u32 & !1;
            (all_in, rect(((ow - w) / 2) & !1, 0, w, oh))
        }
        Zoom::Fill if wide > high => {
            let w = (u64::from(ih) * u64::from(ow) / u64::from(oh)) as u32;
            (rect((iw - w) / 2, 0, w, ih), all_out)
        }
        Zoom::Fill => {
            let h = (u64::from(iw) * u64::from(oh) / u64::from(ow)) as u32;
            (rect(0, (ih - h) / 2, iw, h), all_out)
        }
    }
}

impl Processor {
    fn new(
        device: &Device,
        input: &ID3D11Texture2D,
        (input_size, output_size): ((u32, u32), (u32, u32)),
        zoom: Zoom,
        fps: u32,
    ) -> Result<Self> {
        let room = size_of_texture(input);
        // SAFETY: plain values and valid pointers
        unsafe {
            let video: ID3D11VideoDevice = device.device.cast().context("no video processor")?;
            let video_context: ID3D11VideoContext = device.context.cast()?;
            let rate = DXGI_RATIONAL {
                Numerator: fps,
                Denominator: 1,
            };
            let enumerator = video
                .CreateVideoProcessorEnumerator(&D3D11_VIDEO_PROCESSOR_CONTENT_DESC {
                    InputFrameFormat: D3D11_VIDEO_FRAME_FORMAT_PROGRESSIVE,
                    InputFrameRate: rate,
                    InputWidth: room.0,
                    InputHeight: room.1,
                    OutputFrameRate: rate,
                    OutputWidth: output_size.0,
                    OutputHeight: output_size.1,
                    Usage: D3D11_VIDEO_USAGE_OPTIMAL_SPEED,
                })
                .context("no video processor")?;
            let processor = video.CreateVideoProcessor(&enumerator, 0)?;
            let c = &video_context;
            c.VideoProcessorSetStreamFrameFormat(
                &processor,
                0,
                D3D11_VIDEO_FRAME_FORMAT_PROGRESSIVE,
            );
            c.VideoProcessorSetStreamAutoProcessingMode(&processor, 0, false);
            // In: RGB 0-255. Out: BT.709 (bit 2), 16-235 (1 in bits 4-5).
            // Without that, the output had the full range.
            let space = |bits| D3D11_VIDEO_PROCESSOR_COLOR_SPACE { _bitfield: bits };
            c.VideoProcessorSetStreamColorSpace(&processor, 0, &space(0));
            c.VideoProcessorSetOutputColorSpace(&processor, &space(1 << 2 | 1 << 4));
            // Bars: black of 16-235. As RGB, it became 0 instead of 16.
            let black = D3D11_VIDEO_COLOR {
                Anonymous: D3D11_VIDEO_COLOR_0 {
                    YCbCr: D3D11_VIDEO_COLOR_YCbCrA {
                        Y: 16.0 / 255.0,
                        Cb: 128.0 / 255.0,
                        Cr: 128.0 / 255.0,
                        A: 1.0,
                    },
                },
            };
            c.VideoProcessorSetOutputBackgroundColor(&processor, true, &black);
            let mut view = None;
            video.CreateVideoProcessorInputView(
                input,
                &enumerator,
                &D3D11_VIDEO_PROCESSOR_INPUT_VIEW_DESC {
                    FourCC: 0,
                    ViewDimension: D3D11_VPIV_DIMENSION_TEXTURE2D,
                    ..Default::default()
                },
                Some(&mut view),
            )?;
            let scaler = Self {
                device: video,
                context: video_context,
                enumerator,
                processor,
                input: view.context("no input view")?,
                outputs: Vec::with_capacity(OUTPUTS),
                size: output_size,
                zoom,
            };
            scaler.resize(input_size);
            Ok(scaler)
        }
    }

    fn resize(&self, input_size: (u32, u32)) {
        let (source, dest) = rects(input_size, self.size, self.zoom);
        let (c, p) = (&self.context, &self.processor);
        // SAFETY: valid pointers
        unsafe {
            c.VideoProcessorSetStreamSourceRect(p, 0, true, Some(&source));
            c.VideoProcessorSetStreamDestRect(p, 0, true, Some(&dest));
        }
    }

    fn blit(&mut self, output: &ID3D11Texture2D, slice: u32) -> Result<()> {
        let i = match self
            .outputs
            .iter()
            .position(|(t, s, _)| t == output && *s == slice)
        {
            Some(i) => i,
            None => {
                if self.outputs.len() == OUTPUTS {
                    self.outputs.clear();
                }
                let view = self.output_view(output, slice)?;
                self.outputs.push((output.clone(), slice, view));
                self.outputs.len() - 1
            }
        };
        let mut stream = D3D11_VIDEO_PROCESSOR_STREAM {
            Enable: true.into(),
            pInputSurface: ManuallyDrop::new(Some(self.input.clone())),
            ..Default::default()
        };
        // SAFETY: valid views; the reference in `stream` is released below
        unsafe {
            let result = self.context.VideoProcessorBlt(
                &self.processor,
                &self.outputs[i].2,
                0,
                std::slice::from_ref(&stream),
            );
            ManuallyDrop::drop(&mut stream.pInputSurface);
            result.context("cannot scale the picture")
        }
    }

    fn output_view(
        &self,
        output: &ID3D11Texture2D,
        slice: u32,
    ) -> Result<ID3D11VideoProcessorOutputView> {
        let mut desc = D3D11_VIDEO_PROCESSOR_OUTPUT_VIEW_DESC::default();
        let mut texture = D3D11_TEXTURE2D_DESC::default();
        // SAFETY: valid pointers
        unsafe {
            output.GetDesc(&mut texture);
            if texture.ArraySize > 1 {
                desc.ViewDimension = D3D11_VPOV_DIMENSION_TEXTURE2DARRAY;
                desc.Anonymous.Texture2DArray = D3D11_TEX2D_ARRAY_VPOV {
                    MipSlice: 0,
                    FirstArraySlice: slice,
                    ArraySize: 1,
                };
            } else {
                desc.ViewDimension = D3D11_VPOV_DIMENSION_TEXTURE2D;
            }
            let mut view = None;
            self.device.CreateVideoProcessorOutputView(
                output,
                &self.enumerator,
                &desc,
                Some(&mut view),
            )?;
            view.context("no output view")
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn wh(r: RECT) -> (i32, i32, i32, i32) {
        (r.left, r.top, r.right - r.left, r.bottom - r.top)
    }

    #[test]
    fn zoom_rectangles() {
        let r = |i, z| {
            let (s, d) = rects(i, (1920, 1080), z);
            (wh(s), wh(d))
        };
        // 16:10 screen to 16:9 video
        assert_eq!(
            r((1920, 1200), Zoom::Fit),
            ((0, 0, 1920, 1200), (96, 0, 1728, 1080))
        );
        assert_eq!(
            r((1920, 1200), Zoom::Fill),
            ((0, 60, 1920, 1080), (0, 0, 1920, 1080))
        );
        assert_eq!(
            r((1920, 1200), Zoom::Stretch),
            ((0, 0, 1920, 1200), (0, 0, 1920, 1080))
        );
        // 21:9 screen
        assert_eq!(
            r((3440, 1440), Zoom::Fit),
            ((0, 0, 3440, 1440), (0, 138, 1920, 802))
        );
        assert_eq!(
            r((3440, 1440), Zoom::Fill),
            ((440, 0, 2560, 1440), (0, 0, 1920, 1080))
        );
    }

    /// Red, then blue, with bars left and right.
    #[test]
    fn shader_makes_nv12() {
        const RED: [u8; 4] = [0, 0, 255, 255];
        const BLUE: [u8; 4] = [255, 0, 0, 255];
        let device = Device::without_video().unwrap();
        let pixels = [RED.repeat(8 * 4), BLUE.repeat(8 * 4)].concat();
        let picture = device.picture((8, 8), &pixels).unwrap();
        let mut scaler = Scaler::new(&device, &picture, (8, 8), (16, 8), Zoom::Fit, 30).unwrap();
        let (format, height) = scaler.output_format(8);
        let frame = device
            .texture(&D3D11_TEXTURE2D_DESC {
                Width: 16,
                Height: height,
                MipLevels: 1,
                ArraySize: 1,
                Format: format,
                SampleDesc: DXGI_SAMPLE_DESC {
                    Count: 1,
                    Quality: 0,
                },
                BindFlags: D3D11_BIND_RENDER_TARGET.0 as u32,
                ..Default::default()
            })
            .unwrap();
        scaler.blit(&device, &frame, 0).unwrap();
        let frame = device.read(&frame).unwrap();
        // y, Cb, Cr of BT.709, 16-235
        let row = |bar: [u8; 2], c: [u8; 2]| [bar.repeat(2), c.repeat(4), bar.repeat(2)].concat();
        let expected = [
            row([16; 2], [63; 2]).repeat(4),
            row([16; 2], [32; 2]).repeat(4),
            row([128; 2], [102, 240]).repeat(2),
            row([128; 2], [240, 118]).repeat(2),
        ];
        assert_eq!(frame, expected.concat());
    }
}
