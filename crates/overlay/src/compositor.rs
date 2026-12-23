//! Draws the video, the UI and the pointers into the one texture that SteamVR shows.

use std::ffi::c_void;

use anyhow::{Context, Result, ensure};
use windows::{
    Win32::{
        Foundation::HANDLE,
        Graphics::{
            Direct3D::{D3D_FEATURE_LEVEL, D3D_PRIMITIVE_TOPOLOGY_TRIANGLELIST, Fxc::*, ID3DBlob},
            Direct3D11::*,
            Dxgi::{Common::*, IDXGIKeyedMutex},
        },
    },
    core::{Interface, PCSTR, s},
};

use crate::{
    layout::{CARD_HEIGHT, CARD_RADIUS, HEIGHT, MARGIN, VIDEO_HEIGHT, VIDEO_WIDTH, WIDTH},
    pointer::Hand,
    video::Picture,
};

const SHADER: &str = include_str!("compositor.hlsl");
/// The decoder holds a picture for well under this long.
const LOCK_TIMEOUT_MS: u32 = 2;

#[repr(C)]
struct Frame {
    video_area: [f32; 4],
    video_radius: f32,
    video_opacity: f32,
    card_size: [f32; 2],
    hands: [[f32; 4]; 2],
}

struct Video {
    stream: u64,
    view: ID3D11ShaderResourceView,
    lock: IDXGIKeyedMutex,
}

pub struct Compositor {
    device: ID3D11Device,
    context: ID3D11DeviceContext1,
    /// Keeps this pipeline apart from the UI renderer's, which shares the device context.
    state: ID3DDeviceContextState,
    frame: ID3D11Buffer,
    output: ID3D11Texture2D,
    target: ID3D11RenderTargetView,
    ui: Option<(*mut c_void, ID3D11ShaderResourceView)>,
    video: Option<Video>,
}

impl Compositor {
    /// `ui` is the UI renderer's texture. The compositor works on the same device.
    pub fn new(ui: *mut c_void) -> Result<Self> {
        let device = device_of(ui)?;
        unsafe {
            let device1: ID3D11Device1 = device.cast()?;
            let mut state = None;
            device1.CreateDeviceContextState(
                0,
                &[device.GetFeatureLevel()],
                D3D11_SDK_VERSION,
                &ID3D11Device1::IID,
                None::<*mut D3D_FEATURE_LEVEL>,
                Some(&mut state),
            )?;
            let state = state.context("No device context state")?;
            let context: ID3D11DeviceContext1 = device.GetImmediateContext()?.cast()?;

            let (mut vertex, mut pixel, mut frame, mut sampler) = (None, None, None, None);
            let code = compile(s!("vertex"), s!("vs_5_0"))?;
            device.CreateVertexShader(bytes(&code), None, Some(&mut vertex))?;
            let code = compile(s!("pixel"), s!("ps_5_0"))?;
            device.CreatePixelShader(bytes(&code), None, Some(&mut pixel))?;
            device.CreateBuffer(
                &D3D11_BUFFER_DESC {
                    ByteWidth: size_of::<Frame>() as u32,
                    Usage: D3D11_USAGE_DEFAULT,
                    BindFlags: D3D11_BIND_CONSTANT_BUFFER.0 as u32,
                    ..Default::default()
                },
                None,
                Some(&mut frame),
            )?;
            device.CreateSamplerState(
                &D3D11_SAMPLER_DESC {
                    Filter: D3D11_FILTER_MIN_MAG_MIP_LINEAR,
                    AddressU: D3D11_TEXTURE_ADDRESS_CLAMP,
                    AddressV: D3D11_TEXTURE_ADDRESS_CLAMP,
                    AddressW: D3D11_TEXTURE_ADDRESS_CLAMP,
                    MaxLOD: D3D11_FLOAT32_MAX,
                    ..Default::default()
                },
                Some(&mut sampler),
            )?;
            let (mut output, mut target) = (None, None);
            device.CreateTexture2D(
                &D3D11_TEXTURE2D_DESC {
                    Width: WIDTH as u32,
                    Height: HEIGHT as u32,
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
                },
                None,
                Some(&mut output),
            )?;
            let output: ID3D11Texture2D = output.context("No overlay texture")?;
            device.CreateRenderTargetView(&output, None, Some(&mut target))?;
            let target: ID3D11RenderTargetView = target.context("No overlay target")?;
            let frame: ID3D11Buffer = frame.context("No constant buffer")?;

            let mut previous = None;
            context.SwapDeviceContextState(&state, Some(&mut previous));
            context.IASetPrimitiveTopology(D3D_PRIMITIVE_TOPOLOGY_TRIANGLELIST);
            context.VSSetShader(vertex.as_ref(), None);
            context.PSSetShader(pixel.as_ref(), None);
            context.PSSetConstantBuffers(0, Some(&[Some(frame.clone())]));
            context.PSSetSamplers(0, Some(&[sampler]));
            context.RSSetViewports(Some(&[D3D11_VIEWPORT {
                Width: WIDTH,
                Height: HEIGHT,
                MaxDepth: 1.0,
                ..Default::default()
            }]));
            context.SwapDeviceContextState(previous.as_ref(), None);
            Ok(Self {
                device,
                context,
                state,
                frame,
                output,
                target,
                ui: None,
                video: None,
            })
        }
    }

    /// Whether `ui` still lives on this compositor's device.
    pub fn matches(&self, ui: *mut c_void) -> bool {
        device_of(ui).is_ok_and(|device| device == self.device)
    }

    /// Draws a frame and returns its texture.
    pub fn draw(
        &mut self,
        ui: *mut c_void,
        picture: Option<&Picture>,
        hands: &[Hand; 2],
    ) -> Result<*mut c_void> {
        if self.ui.as_ref().is_none_or(|(texture, _)| *texture != ui) {
            let texture = borrow_texture(&ui)?;
            self.ui = Some((ui, view(&self.device, texture)?));
        }
        if let Some(picture) = picture
            && self
                .video
                .as_ref()
                .is_none_or(|video| video.stream != picture.stream)
        {
            let mut texture = None::<ID3D11Texture2D>;
            unsafe {
                self.device
                    .OpenSharedResource(HANDLE(picture.handle as *mut c_void), &mut texture)?;
            }
            let texture = texture.context("The picture is gone")?;
            self.video = Some(Video {
                stream: picture.stream,
                view: view(&self.device, &texture)?,
                lock: texture.cast()?,
            });
        }
        let locked = match (&self.video, picture) {
            (Some(video), Some(_)) => {
                // A timeout is a success code here, so the wrapper cannot report it.
                let result = unsafe {
                    (Interface::vtable(&video.lock).AcquireSync)(
                        Interface::as_raw(&video.lock),
                        0,
                        LOCK_TIMEOUT_MS,
                    )
                };
                ensure!(result.0 == 0, "The picture is busy");
                Some(video)
            }
            _ => None,
        };
        let frame = Frame {
            video_area: [MARGIN, MARGIN, VIDEO_WIDTH, VIDEO_HEIGHT],
            video_radius: CARD_RADIUS,
            video_opacity: if picture.is_some() { 1.0 } else { 0.0 },
            card_size: [VIDEO_WIDTH, CARD_HEIGHT],
            hands: hands.map(|hand| {
                let (x, y) = hand.at.unwrap_or_default();
                let on = |condition: bool| if condition { 1.0 } else { 0.0 };
                [x, y, on(hand.at.is_some()), on(hand.trigger)]
            }),
        };
        let ui = self.ui.as_ref().map(|(_, view)| view.clone());
        unsafe {
            let context = &self.context;
            let mut previous = None;
            context.SwapDeviceContextState(&self.state, Some(&mut previous));
            context.UpdateSubresource(&self.frame, 0, None, (&raw const frame).cast(), 0, 0);
            context.OMSetRenderTargets(Some(&[Some(self.target.clone())]), None);
            context.PSSetShaderResources(0, Some(&[ui, locked.map(|video| video.view.clone())]));
            context.Draw(3, 0);
            // The UI renderer draws into its texture again, which must not stay bound here.
            context.PSSetShaderResources(0, Some(&[None, None]));
            context.OMSetRenderTargets(None, None);
            context.SwapDeviceContextState(previous.as_ref(), None);
            if let Some(video) = locked {
                video.lock.ReleaseSync(0)?;
            }
        }
        Ok(self.output.as_raw())
    }

    /// Lets go of the picture, so its memory is freed once the decoder is gone too.
    pub fn close_video(&mut self) {
        self.video = None;
    }

    /// Reads the last frame back as premultiplied RGBA.
    #[cfg(test)]
    pub fn read_back(&self) -> Result<image::RgbaImage> {
        unsafe {
            let mut desc = D3D11_TEXTURE2D_DESC::default();
            self.output.GetDesc(&mut desc);
            desc.Usage = D3D11_USAGE_STAGING;
            desc.BindFlags = 0;
            desc.CPUAccessFlags = D3D11_CPU_ACCESS_READ.0 as u32;
            let mut staging = None;
            self.device
                .CreateTexture2D(&desc, None, Some(&mut staging))?;
            let staging = staging.unwrap();
            self.context.CopyResource(&staging, &self.output);
            let mut map = D3D11_MAPPED_SUBRESOURCE::default();
            self.context
                .Map(&staging, 0, D3D11_MAP_READ, 0, Some(&mut map))?;
            let image = image::RgbaImage::from_fn(desc.Width, desc.Height, |x, y| {
                let offset = (y * map.RowPitch + x * 4) as usize;
                let pixel = map.pData.cast::<u8>().add(offset).cast::<[u8; 4]>().read();
                image::Rgba([pixel[2], pixel[1], pixel[0], pixel[3]])
            });
            self.context.Unmap(&staging, 0);
            Ok(image)
        }
    }
}

fn borrow_texture(texture: &*mut c_void) -> Result<&ID3D11Texture2D> {
    // SAFETY: the UI renderer keeps the texture alive while the compositor draws.
    unsafe { ID3D11Texture2D::from_raw_borrowed(texture) }.context("The UI has no texture")
}

fn device_of(texture: *mut c_void) -> Result<ID3D11Device> {
    Ok(unsafe { borrow_texture(&texture)?.GetDevice() }?)
}

fn view(device: &ID3D11Device, texture: &ID3D11Texture2D) -> Result<ID3D11ShaderResourceView> {
    let mut view = None;
    unsafe { device.CreateShaderResourceView(texture, None, Some(&mut view))? };
    view.context("No texture view")
}

fn compile(entry: PCSTR, profile: PCSTR) -> Result<ID3DBlob> {
    let (mut code, mut errors) = (None, None);
    let result = unsafe {
        D3DCompile(
            SHADER.as_ptr().cast(),
            SHADER.len(),
            None,
            None,
            None,
            entry,
            profile,
            D3DCOMPILE_OPTIMIZATION_LEVEL3,
            0,
            &mut code,
            Some(&mut errors),
        )
    };
    let message = errors.map_or_else(String::new, |errors| {
        String::from_utf8_lossy(bytes(&errors)).into_owned()
    });
    result.with_context(|| format!("The shader does not compile: {message}"))?;
    code.context("No shader code")
}

fn bytes(blob: &ID3DBlob) -> &[u8] {
    unsafe { std::slice::from_raw_parts(blob.GetBufferPointer().cast(), blob.GetBufferSize()) }
}
