//! The mouse pointer: Desktop Duplication delivers it apart from the picture,
//! so it is drawn here, in graphics memory.
//!
//! Pointers may cover, blend with or invert what is below them. All shapes
//! are brought into one form: a picture to blend, and below it in the same
//! texture one of bits to invert afterwards.

use anyhow::{Context, Result};
use windows::Win32::Graphics::Direct3D::Fxc::D3DCompile;
use windows::Win32::Graphics::Direct3D::*;
use windows::Win32::Graphics::Direct3D11::*;
use windows::Win32::Graphics::Dxgi::Common::*;
use windows::Win32::Graphics::Dxgi::*;
use windows::core::{PCSTR, s};

use super::screen::Device;

/// Size of the texture for pointers; it grows if one is larger.
const SIDE: u32 = 256;

const SHADERS: &str = "
Texture2D<float4> screen : register(t0);
Texture2D<float4> pointer : register(t1);
cbuffer Place : register(b0) { int2 origin; int height; int unused; };

// One triangle that covers the viewport
float4 corner(uint id : SV_VertexID) : SV_Position {
    return float4(id == 2 ? 3 : -1, id == 1 ? 3 : -1, 0, 1);
}

float4 colour(float4 position : SV_Position) : SV_Target {
    int2 at = int2(position.xy);
    int2 p = at - origin;
    float4 blend = pointer.Load(int3(p, 0));
    float3 bits = pointer.Load(int3(p.x, p.y + height, 0)).rgb;
    float3 mixed = lerp(screen.Load(int3(at, 0)).rgb, blend.rgb, blend.a);
    uint3 result = uint3(round(mixed * 255)) ^ uint3(round(bits * 255));
    return float4(result / 255.0, 1);
}
";

fn compile(entry: PCSTR, target: PCSTR) -> Result<ID3DBlob> {
    let mut code = None;
    // SAFETY: the source has the given length
    unsafe {
        D3DCompile(
            SHADERS.as_ptr().cast(),
            SHADERS.len(),
            PCSTR::null(),
            None,
            None,
            entry,
            target,
            0,
            0,
            &mut code,
            None,
        )
    }
    .context("cannot compile shader")?;
    code.context("no shader")
}

/// The code in `blob`.
fn bytes(blob: &ID3DBlob) -> &[u8] {
    // SAFETY: the blob owns that memory
    unsafe { std::slice::from_raw_parts(blob.GetBufferPointer().cast(), blob.GetBufferSize()) }
}

/// Texture for pointers up to `side` pixels wide and high.
fn texture(
    device: &Device,
    side: u32,
) -> Result<(ID3D11Texture2D, Option<ID3D11ShaderResourceView>)> {
    let texture = device.texture(&D3D11_TEXTURE2D_DESC {
        Width: side,
        Height: side * 2,
        MipLevels: 1,
        ArraySize: 1,
        Format: DXGI_FORMAT_B8G8R8A8_UNORM,
        SampleDesc: DXGI_SAMPLE_DESC {
            Count: 1,
            Quality: 0,
        },
        Usage: D3D11_USAGE_DEFAULT,
        BindFlags: D3D11_BIND_SHADER_RESOURCE.0 as u32,
        ..Default::default()
    })?;
    let view = device.shader_view(&texture)?;
    Ok((texture, view))
}

/// Bring a pointer into the form described above, in `out` (BGRA). Returns
/// its size.
fn convert(shape: &DXGI_OUTDUPL_POINTER_SHAPE_INFO, raw: &[u8], out: &mut Vec<u8>) -> (u32, u32) {
    let kind = DXGI_OUTDUPL_POINTER_SHAPE_TYPE(shape.Type as i32);
    let monochrome = kind == DXGI_OUTDUPL_POINTER_SHAPE_TYPE_MONOCHROME;
    // Two masks, one below the other
    let height = if monochrome {
        shape.Height / 2
    } else {
        shape.Height
    };
    let (w, h, pitch) = (shape.Width as usize, height as usize, shape.Pitch as usize);
    out.clear();
    out.resize(w * h * 4 * 2, 0);
    let (blend, invert) = out.split_at_mut(w * h * 4);
    let pixels = blend.chunks_exact_mut(4).zip(invert.chunks_exact_mut(4));
    for (i, (blend, invert)) in pixels.enumerate() {
        let (x, y) = (i % w, i / w);
        if monochrome {
            let bit = |row: usize| {
                let byte = raw.get(row * pitch + x / 8).copied().unwrap_or(0);
                byte >> (7 - x % 8) & 1 != 0
            };
            let (keep, flip) = (bit(y), bit(y + h));
            if !keep {
                blend[3] = 255; // black
            }
            if flip {
                invert.fill(255);
            }
            continue;
        }
        let at = y * pitch + x * 4;
        let Some(pixel) = raw.get(at..at + 4) else {
            continue;
        };
        if kind != DXGI_OUTDUPL_POINTER_SHAPE_TYPE_MASKED_COLOR {
            blend.copy_from_slice(pixel);
        } else if pixel[3] == 0 {
            blend[..3].copy_from_slice(&pixel[..3]);
            blend[3] = 255;
        } else {
            invert[..3].copy_from_slice(&pixel[..3]);
        }
    }
    (shape.Width, height)
}

pub struct Cursor {
    corner: ID3D11VertexShader,
    colour: ID3D11PixelShader,
    /// Position and height of the pointer.
    place: ID3D11Buffer,
    texture: ID3D11Texture2D,
    view: Option<ID3D11ShaderResourceView>,
    side: u32,
    raw: Vec<u8>,
    pixels: Vec<u8>,
    size: (u32, u32),
    /// Upper left corner on the screen; `None` while hidden.
    position: Option<(i32, i32)>,
}

impl Cursor {
    pub fn new(device: &Device) -> Result<Self> {
        let (texture, view) = texture(device, SIDE)?;
        let (mut corner, mut colour, mut place) = (None, None, None);
        let desc = D3D11_BUFFER_DESC {
            ByteWidth: size_of::<[i32; 4]>() as u32,
            Usage: D3D11_USAGE_DEFAULT,
            BindFlags: D3D11_BIND_CONSTANT_BUFFER.0 as u32,
            ..Default::default()
        };
        // SAFETY: valid pointers
        unsafe {
            let d = &device.device;
            let code = compile(s!("corner"), s!("vs_4_0"))?;
            d.CreateVertexShader(bytes(&code), None, Some(&mut corner))?;
            let code = compile(s!("colour"), s!("ps_4_0"))?;
            d.CreatePixelShader(bytes(&code), None, Some(&mut colour))?;
            d.CreateBuffer(&desc, None, Some(&mut place))?;
        }
        let bytes = (SIDE * SIDE * 4) as usize;
        Ok(Self {
            corner: corner.context("no shader")?,
            colour: colour.context("no shader")?,
            place: place.context("no buffer")?,
            texture,
            view,
            side: SIDE,
            raw: Vec::with_capacity(bytes),
            pixels: Vec::with_capacity(bytes * 2),
            size: (0, 0),
            position: None,
        })
    }

    /// Take over what `info` of a new frame says about the pointer, before
    /// the frame is released. Returns whether that changes the picture.
    pub fn update(
        &mut self,
        device: &Device,
        duplication: &IDXGIOutputDuplication,
        info: &DXGI_OUTDUPL_FRAME_INFO,
    ) -> Result<bool> {
        let mut changed = false;
        if info.LastMouseUpdateTime != 0 {
            let p = info.PointerPosition;
            let position = p.Visible.as_bool().then_some((p.Position.x, p.Position.y));
            changed = position != self.position;
            self.position = position;
        }
        if info.PointerShapeBufferSize > 0 {
            self.raw.resize(info.PointerShapeBufferSize as usize, 0);
            let (mut shape, mut needed) = (DXGI_OUTDUPL_POINTER_SHAPE_INFO::default(), 0);
            // SAFETY: the buffer has the given size
            unsafe {
                duplication.GetFramePointerShape(
                    info.PointerShapeBufferSize,
                    self.raw.as_mut_ptr().cast(),
                    &mut needed,
                    &mut shape,
                )?;
            }
            self.set_shape(device, &shape)?;
            changed = true;
        }
        Ok(changed)
    }

    /// Take over the shape in `raw`.
    fn set_shape(
        &mut self,
        device: &Device,
        shape: &DXGI_OUTDUPL_POINTER_SHAPE_INFO,
    ) -> Result<()> {
        let (w, h) = convert(shape, &self.raw, &mut self.pixels);
        self.size = (w, h);
        if w == 0 || h == 0 {
            return Ok(());
        }
        if w.max(h) > self.side {
            self.side = w.max(h);
            (self.texture, self.view) = texture(device, self.side)?;
        }
        let area = D3D11_BOX {
            left: 0,
            top: 0,
            front: 0,
            right: w,
            bottom: h * 2,
            back: 1,
        };
        // SAFETY: the data fits the box
        unsafe {
            device.context.UpdateSubresource(
                &self.texture,
                0,
                Some(&area),
                self.pixels.as_ptr().cast(),
                w * 4,
                0,
            );
        }
        Ok(())
    }

    /// Draw the pointer into `target`, which shows the same as `below`.
    pub fn draw(
        &self,
        device: &Device,
        below: &Option<ID3D11ShaderResourceView>,
        target: &Option<ID3D11RenderTargetView>,
    ) {
        let (Some((x, y)), (w @ 1.., h @ 1..)) = (self.position, self.size) else {
            return;
        };
        let place = [x, y, h as i32, 0];
        let viewport = D3D11_VIEWPORT {
            TopLeftX: x as f32,
            TopLeftY: y as f32,
            Width: w as f32,
            Height: h as f32,
            MinDepth: 0.0,
            MaxDepth: 1.0,
        };
        // SAFETY: valid objects of the same device
        unsafe {
            let c = &device.context;
            c.UpdateSubresource(&self.place, 0, None, place.as_ptr().cast(), 0, 0);
            c.IASetPrimitiveTopology(D3D_PRIMITIVE_TOPOLOGY_TRIANGLELIST);
            c.VSSetShader(&self.corner, None);
            c.PSSetShader(&self.colour, None);
            c.PSSetConstantBuffers(0, Some(&[Some(self.place.clone())]));
            c.PSSetShaderResources(0, Some(&[below.clone(), self.view.clone()]));
            c.OMSetRenderTargets(Some(std::slice::from_ref(target)), None);
            c.RSSetViewports(Some(&[viewport]));
            c.Draw(3, 0);
            // Both pictures are used elsewhere, too
            c.OMSetRenderTargets(None, None);
            c.PSSetShaderResources(0, Some(&[None, None]));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const RED: [u8; 4] = [0, 0, 255, 255];

    fn shape(
        kind: DXGI_OUTDUPL_POINTER_SHAPE_TYPE,
        size: (u32, u32),
        pitch: u32,
    ) -> DXGI_OUTDUPL_POINTER_SHAPE_INFO {
        DXGI_OUTDUPL_POINTER_SHAPE_INFO {
            Type: kind.0 as u32,
            Width: size.0,
            Height: size.1,
            Pitch: pitch,
            ..Default::default()
        }
    }

    /// A pointer of 4x1 pixels: black, white, unchanged, inverted.
    fn monochrome() -> (DXGI_OUTDUPL_POINTER_SHAPE_INFO, Vec<u8>) {
        let shape = shape(DXGI_OUTDUPL_POINTER_SHAPE_TYPE_MONOCHROME, (4, 2), 1);
        (shape, vec![0b0011_0000, 0b0101_0000])
    }

    #[test]
    fn colour_pointers() {
        let mut out = Vec::new();
        // one byte of padding per row does not count
        let s = shape(DXGI_OUTDUPL_POINTER_SHAPE_TYPE_COLOR, (1, 2), 5);
        let raw = [1, 2, 3, 128, 9, 4, 5, 6, 255, 9];
        assert_eq!(convert(&s, &raw, &mut out), (1, 2));
        assert_eq!(out, [1, 2, 3, 128, 4, 5, 6, 255, 0, 0, 0, 0, 0, 0, 0, 0]);
        let s = shape(DXGI_OUTDUPL_POINTER_SHAPE_TYPE_MASKED_COLOR, (2, 1), 8);
        let raw = [1, 2, 3, 0, 4, 5, 6, 255];
        assert_eq!(convert(&s, &raw, &mut out), (2, 1));
        assert_eq!(out, [1, 2, 3, 255, 0, 0, 0, 0, 0, 0, 0, 0, 4, 5, 6, 0]);
    }

    /// Draws on red, at the left edge with one pixel outside.
    #[test]
    fn draws_pointers() {
        let Some(device) = Device::for_test() else {
            return;
        };
        let mut cursor = Cursor::new(&device).unwrap();
        let (shape, raw) = monochrome();
        cursor.raw = raw;
        cursor.set_shape(&device, &shape).unwrap();
        let draw = |cursor: &Cursor| {
            let below = device.picture((4, 2), &RED.repeat(8)).unwrap();
            let shown = device.picture((4, 2), &RED.repeat(8)).unwrap();
            let view = device.shader_view(&below).unwrap();
            let target = device.target_view(&shown).unwrap();
            cursor.draw(&device, &view, &target);
            device.read(&shown).unwrap()
        };
        assert_eq!(draw(&cursor), RED.repeat(8), "hidden");
        cursor.position = Some((-1, 1));
        let pixels = draw(&cursor);
        assert_eq!(pixels[..16], RED.repeat(4), "other row");
        let cyan = [255, 255, 0, 255];
        let expected = [[255; 4], RED, cyan, RED].concat();
        assert_eq!(pixels[16..], expected);
    }
}
