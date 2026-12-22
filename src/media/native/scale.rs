//! Scaling and colour conversion in graphics memory: the video processor of
//! Direct3D 11 turns the picture of the screen into an NV12 frame of the
//! output size.

use std::mem::ManuallyDrop;

use anyhow::{Context, Result};
use windows::Win32::Foundation::RECT;
use windows::Win32::Graphics::Direct3D11::*;
use windows::Win32::Graphics::Dxgi::Common::DXGI_RATIONAL;
use windows::core::Interface;

use crate::media::video::Zoom;

/// Output frames that get a view; the encoder's pool has fewer.
const OUTPUTS: usize = 16;

pub struct Scaler {
    device: ID3D11VideoDevice,
    context: ID3D11VideoContext,
    enumerator: ID3D11VideoProcessorEnumerator,
    processor: ID3D11VideoProcessor,
    input: ID3D11VideoProcessorInputView,
    /// Views of output frames: texture, array slice, view.
    outputs: Vec<(ID3D11Texture2D, u32, ID3D11VideoProcessorOutputView)>,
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

impl Scaler {
    /// From `input` (a picture of `input_size`) to frames of `output_size`.
    pub fn new(
        device: &ID3D11Device,
        context: &ID3D11DeviceContext,
        input: &ID3D11Texture2D,
        input_size: (u32, u32),
        output_size: (u32, u32),
        zoom: Zoom,
        fps: u32,
    ) -> Result<Self> {
        // SAFETY: plain values and valid pointers
        unsafe {
            let video: ID3D11VideoDevice = device.cast().context("no video processor")?;
            let video_context: ID3D11VideoContext = context.cast()?;
            let rate = DXGI_RATIONAL {
                Numerator: fps,
                Denominator: 1,
            };
            let enumerator = video
                .CreateVideoProcessorEnumerator(&D3D11_VIDEO_PROCESSOR_CONTENT_DESC {
                    InputFrameFormat: D3D11_VIDEO_FRAME_FORMAT_PROGRESSIVE,
                    InputFrameRate: rate,
                    InputWidth: input_size.0,
                    InputHeight: input_size.1,
                    OutputFrameRate: rate,
                    OutputWidth: output_size.0,
                    OutputHeight: output_size.1,
                    Usage: D3D11_VIDEO_USAGE_OPTIMAL_SPEED,
                })
                .context("no video processor")?;
            let processor = video.CreateVideoProcessor(&enumerator, 0)?;
            let (source, dest) = rects(input_size, output_size, zoom);
            let c = &video_context;
            c.VideoProcessorSetStreamFrameFormat(
                &processor,
                0,
                D3D11_VIDEO_FRAME_FORMAT_PROGRESSIVE,
            );
            c.VideoProcessorSetStreamSourceRect(&processor, 0, true, Some(&source));
            c.VideoProcessorSetStreamDestRect(&processor, 0, true, Some(&dest));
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
            Ok(Self {
                device: video,
                context: video_context,
                enumerator,
                processor,
                input: view.context("no input view")?,
                outputs: Vec::with_capacity(OUTPUTS),
            })
        }
    }

    /// Draw the picture into `slice` of `output`.
    pub fn blit(&mut self, output: &ID3D11Texture2D, slice: u32) -> Result<()> {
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
}
