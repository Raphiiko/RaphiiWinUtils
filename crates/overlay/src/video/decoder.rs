//! Decodes H.264 on the GPU into a texture that another D3D11 device can read.

use std::{ffi::c_void, mem::ManuallyDrop};

use anyhow::{Context, Result, bail};
use windows::{
    Win32::{
        Foundation::{HANDLE, HMODULE, RECT},
        Graphics::{
            Direct3D::{D3D_DRIVER_TYPE_HARDWARE, D3D_DRIVER_TYPE_UNKNOWN},
            Direct3D11::*,
            Dxgi::{Common::*, CreateDXGIFactory1, IDXGIFactory1, IDXGIKeyedMutex, IDXGIResource},
        },
        Media::MediaFoundation::*,
        System::Com::{
            CLSCTX_INPROC_SERVER, COINIT_MULTITHREADED, CoCreateInstance, CoInitializeEx,
        },
    },
    core::Interface,
};

/// Decoded pictures are scaled to this size, which is how large the card shows them.
pub const WIDTH: u32 = 1024;
pub const HEIGHT: u32 = 768;

const LOCK_TIMEOUT_MS: u32 = 100;

/// Media Foundation on the current thread.
struct MediaFoundation;

impl MediaFoundation {
    fn start() -> Result<Self> {
        unsafe {
            CoInitializeEx(None, COINIT_MULTITHREADED).ok()?;
            MFStartup(MF_VERSION, MFSTARTUP_NOSOCKET)?;
        }
        Ok(Self)
    }
}

impl Drop for MediaFoundation {
    fn drop(&mut self) {
        _ = unsafe { MFShutdown() };
    }
}

pub struct Decoder {
    transform: IMFTransform,
    scaler: Option<Scaler>,
    device: ID3D11Device,
    context: ID3D11DeviceContext,
    picture: ID3D11Texture2D,
    lock: IDXGIKeyedMutex,
    handle: HANDLE,
    _manager: IMFDXGIDeviceManager,
    // Fields drop in order, so this one shuts down last.
    _media_foundation: MediaFoundation,
}

impl Decoder {
    /// `adapter` is the DXGI index of the GPU that reads the pictures.
    pub fn new(adapter: Option<u32>) -> Result<Self> {
        let media_foundation = MediaFoundation::start()?;
        let (device, context) = create_device(adapter)?;
        unsafe {
            // The decoder uses the device from its own threads.
            _ = device
                .cast::<ID3D11Multithread>()?
                .SetMultithreadProtected(true);
            let (mut token, mut manager) = (0, None);
            MFCreateDXGIDeviceManager(&mut token, &mut manager)?;
            let manager = manager.context("No DXGI device manager")?;
            manager.ResetDevice(&device, token)?;

            let transform: IMFTransform =
                CoCreateInstance(&CLSID_MSH264DecoderMFT, None, CLSCTX_INPROC_SERVER)
                    .context("Could not create the H.264 decoder")?;
            transform.GetAttributes()?.SetUINT32(&MF_LOW_LATENCY, 1)?;
            transform.ProcessMessage(MFT_MESSAGE_SET_D3D_MANAGER, manager.as_raw() as usize)?;
            let input = MFCreateMediaType()?;
            input.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video)?;
            input.SetGUID(&MF_MT_SUBTYPE, &MFVideoFormat_H264)?;
            transform.SetInputType(0, &input, 0)?;
            choose_output(&transform)?;
            transform.ProcessMessage(MFT_MESSAGE_NOTIFY_BEGIN_STREAMING, 0)?;

            let picture = create_picture(&device)?;
            let handle = picture.cast::<IDXGIResource>()?.GetSharedHandle()?;
            Ok(Self {
                transform,
                scaler: None,
                lock: picture.cast()?,
                picture,
                handle,
                device,
                context,
                _manager: manager,
                _media_foundation: media_foundation,
            })
        }
    }

    /// The shared handle of the picture texture. It is guarded by a keyed mutex with key 0.
    pub fn handle(&self) -> *mut c_void {
        self.handle.0
    }

    /// Returns whether the picture texture holds a new picture.
    pub fn decode(&mut self, data: &[u8], time_ms: u32) -> Result<bool> {
        unsafe {
            let buffer = MFCreateMemoryBuffer(data.len() as u32)?;
            let mut bytes = std::ptr::null_mut();
            buffer.Lock(&mut bytes, None, None)?;
            bytes.copy_from_nonoverlapping(data.as_ptr(), data.len());
            buffer.Unlock()?;
            buffer.SetCurrentLength(data.len() as u32)?;
            let sample = MFCreateSample()?;
            sample.AddBuffer(&buffer)?;
            sample.SetSampleTime(i64::from(time_ms) * 10_000)?;
            self.transform.ProcessInput(0, &sample, 0)?;
        }
        let mut updated = false;
        while let Some(sample) = self.output()? {
            self.show(&sample)?;
            updated = true;
        }
        Ok(updated)
    }

    fn output(&mut self) -> Result<Option<IMFSample>> {
        loop {
            let mut outputs = [MFT_OUTPUT_DATA_BUFFER::default()];
            let mut status = 0;
            let result = unsafe { self.transform.ProcessOutput(0, &mut outputs, &mut status) };
            let [output] = outputs;
            let sample = ManuallyDrop::into_inner(output.pSample);
            drop(ManuallyDrop::into_inner(output.pEvents));
            match result {
                Ok(()) => return Ok(sample),
                Err(error) if error.code() == MF_E_TRANSFORM_NEED_MORE_INPUT => return Ok(None),
                Err(error) if error.code() == MF_E_TRANSFORM_STREAM_CHANGE => {
                    choose_output(&self.transform)?;
                    self.scaler = None;
                }
                Err(error) => return Err(error).context("The H.264 decoder failed"),
            }
        }
    }

    fn show(&mut self, sample: &IMFSample) -> Result<()> {
        unsafe {
            let buffer: IMFDXGIBuffer = sample
                .GetBufferByIndex(0)?
                .cast()
                .context("The decoder does not run on the GPU")?;
            let mut texture = None::<ID3D11Texture2D>;
            buffer.GetResource(&ID3D11Texture2D::IID, (&raw mut texture).cast())?;
            let texture = texture.context("The decoder returned no texture")?;
            let slice = buffer.GetSubresourceIndex()?;
            if self.scaler.is_none() {
                let source = visible_area(&self.transform.GetOutputCurrentType(0)?)?;
                self.scaler = Some(Scaler::new(
                    &self.device,
                    &self.context,
                    source,
                    &self.picture,
                )?);
            }
            let scaler = self.scaler.as_ref().unwrap();
            self.lock.AcquireSync(0, LOCK_TIMEOUT_MS)?;
            let scaled = scaler.run(&texture, slice);
            self.lock.ReleaseSync(0)?;
            // Without a flush, the other device waits for work this device has not submitted.
            self.context.Flush();
            scaled
        }
    }
}

fn create_device(adapter: Option<u32>) -> Result<(ID3D11Device, ID3D11DeviceContext)> {
    let (mut device, mut context) = (None, None);
    unsafe {
        let adapter = match adapter {
            Some(index) => CreateDXGIFactory1::<IDXGIFactory1>()?
                .EnumAdapters(index)
                .ok(),
            None => None,
        };
        let driver = if adapter.is_some() {
            D3D_DRIVER_TYPE_UNKNOWN
        } else {
            D3D_DRIVER_TYPE_HARDWARE
        };
        D3D11CreateDevice(
            adapter.as_ref(),
            driver,
            HMODULE::default(),
            D3D11_CREATE_DEVICE_VIDEO_SUPPORT | D3D11_CREATE_DEVICE_BGRA_SUPPORT,
            None,
            D3D11_SDK_VERSION,
            Some(&mut device),
            None,
            Some(&mut context),
        )
        .context("Could not create the video device")?;
    }
    Ok((
        device.context("No video device")?,
        context.context("No video device context")?,
    ))
}

fn create_picture(device: &ID3D11Device) -> Result<ID3D11Texture2D> {
    let mut texture = None;
    let desc = D3D11_TEXTURE2D_DESC {
        Width: WIDTH,
        Height: HEIGHT,
        MipLevels: 1,
        ArraySize: 1,
        Format: DXGI_FORMAT_B8G8R8A8_UNORM,
        SampleDesc: DXGI_SAMPLE_DESC {
            Count: 1,
            Quality: 0,
        },
        Usage: D3D11_USAGE_DEFAULT,
        BindFlags: (D3D11_BIND_RENDER_TARGET.0 | D3D11_BIND_SHADER_RESOURCE.0) as u32,
        CPUAccessFlags: 0,
        MiscFlags: D3D11_RESOURCE_MISC_SHARED_KEYEDMUTEX.0 as u32,
    };
    unsafe { device.CreateTexture2D(&desc, None, Some(&mut texture))? };
    texture.context("No picture texture")
}

fn choose_output(transform: &IMFTransform) -> Result<()> {
    unsafe {
        for index in 0.. {
            let Ok(output) = transform.GetOutputAvailableType(0, index) else {
                break;
            };
            if output.GetGUID(&MF_MT_SUBTYPE)? == MFVideoFormat_NV12 {
                transform.SetOutputType(0, &output, 0)?;
                return Ok(());
            }
        }
    }
    bail!("The H.264 decoder offers no NV12 output")
}

/// The part of the decoded texture that is picture. The rest pads it to whole macroblocks.
fn visible_area(output: &IMFMediaType) -> Result<RECT> {
    let mut area = MFVideoArea::default();
    let bytes = unsafe {
        std::slice::from_raw_parts_mut((&raw mut area).cast::<u8>(), size_of::<MFVideoArea>())
    };
    if unsafe { output.GetBlob(&MF_MT_MINIMUM_DISPLAY_APERTURE, bytes, None) }.is_ok() {
        let (left, top) = (i32::from(area.OffsetX.value), i32::from(area.OffsetY.value));
        return Ok(RECT {
            left,
            top,
            right: left + area.Area.cx,
            bottom: top + area.Area.cy,
        });
    }
    let size = unsafe { output.GetUINT64(&MF_MT_FRAME_SIZE)? };
    Ok(RECT {
        left: 0,
        top: 0,
        right: (size >> 32) as i32,
        bottom: size as u32 as i32,
    })
}

/// Converts NV12 to BGRA and scales it to the picture size.
struct Scaler {
    device: ID3D11VideoDevice,
    context: ID3D11VideoContext1,
    enumerator: ID3D11VideoProcessorEnumerator,
    processor: ID3D11VideoProcessor,
    target: ID3D11VideoProcessorOutputView,
}

impl Scaler {
    fn new(
        device: &ID3D11Device,
        context: &ID3D11DeviceContext,
        source: RECT,
        target: &ID3D11Texture2D,
    ) -> Result<Self> {
        let device: ID3D11VideoDevice = device.cast()?;
        let context: ID3D11VideoContext1 = context.cast()?;
        let rate = DXGI_RATIONAL {
            Numerator: 20,
            Denominator: 1,
        };
        let content = D3D11_VIDEO_PROCESSOR_CONTENT_DESC {
            InputFrameFormat: D3D11_VIDEO_FRAME_FORMAT_PROGRESSIVE,
            InputFrameRate: rate,
            InputWidth: source.right as u32,
            InputHeight: source.bottom as u32,
            OutputFrameRate: rate,
            OutputWidth: WIDTH,
            OutputHeight: HEIGHT,
            Usage: D3D11_VIDEO_USAGE_OPTIMAL_QUALITY,
        };
        unsafe {
            let enumerator = device.CreateVideoProcessorEnumerator(&content)?;
            let processor = device.CreateVideoProcessor(&enumerator, 0)?;
            context.VideoProcessorSetStreamSourceRect(&processor, 0, true, Some(&source));
            context.VideoProcessorSetStreamFrameFormat(
                &processor,
                0,
                D3D11_VIDEO_FRAME_FORMAT_PROGRESSIVE,
            );
            // The doorbell sends full range BT.709.
            context.VideoProcessorSetStreamColorSpace1(
                &processor,
                0,
                DXGI_COLOR_SPACE_YCBCR_FULL_G22_LEFT_P709,
            );
            context.VideoProcessorSetOutputColorSpace1(
                &processor,
                DXGI_COLOR_SPACE_RGB_FULL_G22_NONE_P709,
            );
            context.VideoProcessorSetStreamAutoProcessingMode(&processor, 0, false);
            let desc = D3D11_VIDEO_PROCESSOR_OUTPUT_VIEW_DESC {
                ViewDimension: D3D11_VPOV_DIMENSION_TEXTURE2D,
                ..Default::default()
            };
            let mut view = None;
            device.CreateVideoProcessorOutputView(target, &enumerator, &desc, Some(&mut view))?;
            Ok(Self {
                device,
                context,
                enumerator,
                processor,
                target: view.context("No video output view")?,
            })
        }
    }

    fn run(&self, texture: &ID3D11Texture2D, slice: u32) -> Result<()> {
        let desc = D3D11_VIDEO_PROCESSOR_INPUT_VIEW_DESC {
            FourCC: 0,
            ViewDimension: D3D11_VPIV_DIMENSION_TEXTURE2D,
            Anonymous: D3D11_VIDEO_PROCESSOR_INPUT_VIEW_DESC_0 {
                Texture2D: D3D11_TEX2D_VPIV {
                    MipSlice: 0,
                    ArraySlice: slice,
                },
            },
        };
        unsafe {
            let mut view = None;
            self.device.CreateVideoProcessorInputView(
                texture,
                &self.enumerator,
                &desc,
                Some(&mut view),
            )?;
            let mut stream = D3D11_VIDEO_PROCESSOR_STREAM {
                Enable: true.into(),
                pInputSurface: ManuallyDrop::new(view),
                ..Default::default()
            };
            let result = self.context.VideoProcessorBlt(
                &self.processor,
                &self.target,
                0,
                std::slice::from_ref(&stream),
            );
            ManuallyDrop::drop(&mut stream.pInputSurface);
            result.context("Could not convert the picture")
        }
    }
}
