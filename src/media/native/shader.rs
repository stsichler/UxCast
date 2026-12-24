//! Drawing with a pixel shader, one triangle that covers all of the target.

use anyhow::{Context, Result};
use windows::Win32::Graphics::Direct3D::Fxc::D3DCompile;
use windows::Win32::Graphics::Direct3D::*;
use windows::Win32::Graphics::Direct3D11::*;
use windows::core::{PCSTR, s};

use super::screen::Device;

const CORNER: &str = "
float4 corner(uint id : SV_VertexID) : SV_Position {
    return float4(id == 2 ? 3 : -1, id == 1 ? 3 : -1, 0, 1);
}
";

fn compile(source: &str, entry: PCSTR, target: PCSTR) -> Result<ID3DBlob> {
    let mut code = None;
    // SAFETY: the source has the given length
    unsafe {
        D3DCompile(
            source.as_ptr().cast(),
            source.len(),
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

/// A pixel shader with constants of type `C`, whose size is a multiple of 16.
pub struct Shader<C> {
    corner: ID3D11VertexShader,
    colour: ID3D11PixelShader,
    constants: ID3D11Buffer,
    /// Between the pixels of a picture, for `register(s0)`.
    sampler: Option<ID3D11SamplerState>,
    _constants: std::marker::PhantomData<C>,
}

impl<C: Copy> Shader<C> {
    /// From HLSL with the function `colour`.
    pub fn new(device: &Device, source: &str) -> Result<Self> {
        let (mut corner, mut colour, mut constants) = (None, None, None);
        let mut sampler = None;
        let buffer = D3D11_BUFFER_DESC {
            ByteWidth: size_of::<C>() as u32,
            Usage: D3D11_USAGE_DEFAULT,
            BindFlags: D3D11_BIND_CONSTANT_BUFFER.0 as u32,
            ..Default::default()
        };
        let linear = D3D11_SAMPLER_DESC {
            Filter: D3D11_FILTER_MIN_MAG_MIP_LINEAR,
            AddressU: D3D11_TEXTURE_ADDRESS_CLAMP,
            AddressV: D3D11_TEXTURE_ADDRESS_CLAMP,
            AddressW: D3D11_TEXTURE_ADDRESS_CLAMP,
            ComparisonFunc: D3D11_COMPARISON_NEVER,
            ..Default::default()
        };
        // SAFETY: valid pointers
        unsafe {
            let d = &device.device;
            let code = compile(CORNER, s!("corner"), s!("vs_4_0"))?;
            d.CreateVertexShader(bytes(&code), None, Some(&mut corner))?;
            let code = compile(source, s!("colour"), s!("ps_4_0"))?;
            d.CreatePixelShader(bytes(&code), None, Some(&mut colour))?;
            d.CreateBuffer(&buffer, None, Some(&mut constants))?;
            d.CreateSamplerState(&linear, Some(&mut sampler))?;
        }
        Ok(Self {
            corner: corner.context("no shader")?,
            colour: colour.context("no shader")?,
            constants: constants.context("no buffer")?,
            sampler,
            _constants: std::marker::PhantomData,
        })
    }

    /// Draw into `area` of `target`, reading `pictures`.
    pub fn draw<const N: usize>(
        &self,
        device: &Device,
        constants: &C,
        pictures: [Option<ID3D11ShaderResourceView>; N],
        target: &Option<ID3D11RenderTargetView>,
        (x, y, width, height): (i32, i32, u32, u32),
    ) {
        let viewport = D3D11_VIEWPORT {
            TopLeftX: x as f32,
            TopLeftY: y as f32,
            Width: width as f32,
            Height: height as f32,
            MinDepth: 0.0,
            MaxDepth: 1.0,
        };
        // SAFETY: valid objects of the same device
        unsafe {
            let c = &device.context;
            c.UpdateSubresource(
                &self.constants,
                0,
                None,
                std::ptr::from_ref(constants).cast(),
                0,
                0,
            );
            c.IASetPrimitiveTopology(D3D_PRIMITIVE_TOPOLOGY_TRIANGLELIST);
            c.VSSetShader(&self.corner, None);
            c.PSSetShader(&self.colour, None);
            c.PSSetConstantBuffers(0, Some(&[Some(self.constants.clone())]));
            c.PSSetSamplers(0, Some(std::slice::from_ref(&self.sampler)));
            c.PSSetShaderResources(0, Some(&pictures));
            c.OMSetRenderTargets(Some(std::slice::from_ref(target)), None);
            c.RSSetViewports(Some(&[viewport]));
            c.Draw(3, 0);
            // The pictures are used elsewhere, too
            c.OMSetRenderTargets(None, None);
            c.PSSetShaderResources(0, Some(&[const { None }; N]));
        }
    }
}
