//! HEVC decoding with the Media Foundation decoder MFT (DXVA) on the caller's D3D11 device.

use anyhow::{Context, anyhow, bail, ensure};
use std::mem::ManuallyDrop;
use windows::Win32::Graphics::Direct3D::*;
use windows::Win32::Graphics::Direct3D11::*;
use windows::Win32::Graphics::Dxgi::Common::DXGI_FORMAT_NV12;
use windows::Win32::Graphics::Dxgi::IDXGIAdapter;
use windows::Win32::Media::MediaFoundation::*;
use windows::Win32::System::Com::{COINIT_MULTITHREADED, CoInitializeEx, CoTaskMemFree};
use windows_core::{GUID, Interface};

/// Flags `create_device` uses. A device made elsewhere needs at least these.
pub const DEVICE_FLAGS: D3D11_CREATE_DEVICE_FLAG = D3D11_CREATE_DEVICE_FLAG(
    D3D11_CREATE_DEVICE_VIDEO_SUPPORT.0 | D3D11_CREATE_DEVICE_BGRA_SUPPORT.0,
);

/// Creates a D3D11 device (and immediate context) suitable for [`Decoder`], with
/// multithread protection on. `None` uses the default adapter.
pub fn create_device(
    adapter: Option<&IDXGIAdapter>,
) -> anyhow::Result<(ID3D11Device, ID3D11DeviceContext)> {
    let driver = if adapter.is_some() {
        D3D_DRIVER_TYPE_UNKNOWN
    } else {
        D3D_DRIVER_TYPE_HARDWARE
    };
    let (mut device, mut context) = (None, None);
    unsafe {
        D3D11CreateDevice(
            adapter,
            driver,
            Default::default(),
            DEVICE_FLAGS,
            Some(&[D3D_FEATURE_LEVEL_11_1, D3D_FEATURE_LEVEL_11_0]),
            D3D11_SDK_VERSION,
            Some(&mut device),
            None,
            Some(&mut context),
        )
        .context("D3D11CreateDevice")?;
    }
    let device: ID3D11Device = device.context("no D3D11 device")?;
    protect(&device)?;
    Ok((device, context.context("no D3D11 context")?))
}

fn protect(device: &ID3D11Device) -> anyhow::Result<()> {
    let mt: ID3D11Multithread = device.cast()?;
    // The return value is only the previous setting.
    let _ = unsafe { mt.SetMultithreadProtected(true) };
    Ok(())
}

/// A decoded NV12 picture living on the caller's D3D11 device.
///
/// The slice stays valid while the `Frame` lives; drop it once a newer one is shown,
/// because the decoder's pool is small.
pub struct Frame {
    pub texture: ID3D11Texture2D,
    /// Array slice of `texture` holding this picture.
    pub slice: u32,
    /// Visible size. The texture can be larger (coded size); sample only this
    /// top-left area.
    pub width: u32,
    pub height: u32,
    /// Timestamp of the access unit this picture came from.
    pub pts_us: u64,
    /// Keeps the decoder from reusing the slice.
    _sample: IMFSample,
}

/// Delta frames skipped before `decode` asks for a key frame again.
const ASK_AGAIN: u32 = 30;
/// Access units accepted without any picture before the decoder counts as stuck.
const STUCK: u32 = 16;

pub struct Decoder {
    mft: IMFTransform,
    device: ID3D11Device,
    _manager: IMFDXGIDeviceManager,
    width: u32,
    height: u32,
    /// Set until a key frame arrives (at start and after an error).
    need_key: bool,
    skipped: u32,
    silent: u32,
}

impl Decoder {
    pub fn new(device: &ID3D11Device) -> anyhow::Result<Self> {
        unsafe {
            // Fails harmlessly if the thread already has another apartment.
            let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
            MFStartup(MF_VERSION, MFSTARTUP_LITE).context("MFStartup")?;
        }
        // From here on every early return must undo MFStartup.
        Self::open(device).inspect_err(|_| unsafe {
            let _ = MFShutdown();
        })
    }

    fn open(device: &ID3D11Device) -> anyhow::Result<Self> {
        unsafe {
            protect(device)?;
            // Without this the MFT would silently decode in software and upload.
            let video: ID3D11VideoDevice = device
                .cast()
                .context("D3D11 device has no video interface")?;
            ensure!(
                video
                    .CheckVideoDecoderFormat(&D3D11_DECODER_PROFILE_HEVC_VLD_MAIN, DXGI_FORMAT_NV12)
                    .is_ok_and(|b| b.as_bool()),
                "this GPU cannot decode HEVC to NV12"
            );

            let mut token = 0;
            let mut manager = None;
            MFCreateDXGIDeviceManager(&mut token, &mut manager)?;
            let manager: IMFDXGIDeviceManager = manager.context("no DXGI device manager")?;
            manager.ResetDevice(device, token)?;

            let mft = find_decoder()?;
            let attrs = mft.GetAttributes()?;
            ensure!(
                attrs.GetUINT32(&MF_SA_D3D11_AWARE).unwrap_or(0) != 0,
                "HEVC decoder is not D3D11 aware"
            );
            attrs.SetUINT32(&MF_LOW_LATENCY, 1)?;
            mft.ProcessMessage(MFT_MESSAGE_SET_D3D_MANAGER, manager.as_raw() as usize)
                .context("decoder refused the D3D11 device (created without video support?)")?;

            let input = MFCreateMediaType()?;
            input.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video)?;
            input.SetGUID(&MF_MT_SUBTYPE, &MFVideoFormat_HEVC)?;
            input.SetUINT32(&MF_MT_INTERLACE_MODE, MFVideoInterlace_Progressive.0 as u32)?;
            // A placeholder size so an output type can be set now; the stream's
            // parameter sets correct it through a stream change.
            input.SetUINT64(&MF_MT_FRAME_SIZE, (1280 << 32) | 720)?;
            mft.SetInputType(0, &input, 0).context("SetInputType")?;

            // Let the window sample the pictures, and leave slices for it to hold.
            if let Ok(out) = mft.GetOutputStreamAttributes(0) {
                out.SetUINT32(
                    &MF_SA_D3D11_BINDFLAGS,
                    (D3D11_BIND_DECODER.0 | D3D11_BIND_SHADER_RESOURCE.0) as u32,
                )?;
                out.SetUINT32(&MF_SA_MINIMUM_OUTPUT_SAMPLE_COUNT_PROGRESSIVE, 4)?;
            }

            let mut decoder = Decoder {
                mft,
                device: device.clone(),
                _manager: manager,
                width: 0,
                height: 0,
                need_key: true,
                skipped: 0,
                silent: 0,
            };
            decoder.set_output_type()?;
            decoder
                .mft
                .ProcessMessage(MFT_MESSAGE_NOTIFY_BEGIN_STREAMING, 0)?;
            decoder
                .mft
                .ProcessMessage(MFT_MESSAGE_NOTIFY_START_OF_STREAM, 0)?;
            Ok(decoder)
        }
    }

    /// Feed one Annex B HEVC access unit; returns the newest picture, if one came out.
    ///
    /// After an `Err` the decoder has reset itself and waits for a key frame.
    pub fn decode(&mut self, data: &[u8], pts_us: u64) -> anyhow::Result<Option<Frame>> {
        if data.is_empty() {
            return Ok(None);
        }
        if self.need_key {
            if !is_key_frame(data) {
                self.skipped += 1;
                ensure!(
                    !self.skipped.is_multiple_of(ASK_AGAIN),
                    "still waiting for a key frame"
                );
                return Ok(None);
            }
            self.need_key = false;
            self.skipped = 0;
        }
        let result = self.feed(data, pts_us).and_then(|frame| {
            self.silent = if frame.is_some() { 0 } else { self.silent + 1 };
            ensure!(self.silent < STUCK, "decoder gives no pictures");
            Ok(frame)
        });
        if result.is_err() {
            self.need_key = true;
            self.skipped = 0;
            self.silent = 0;
            unsafe {
                let _ = self.mft.ProcessMessage(MFT_MESSAGE_COMMAND_FLUSH, 0);
                self.device
                    .GetDeviceRemovedReason()
                    .context("D3D11 device lost; create a new device and decoder")?;
            }
        }
        result
    }

    fn feed(&mut self, data: &[u8], pts_us: u64) -> anyhow::Result<Option<Frame>> {
        unsafe {
            let buffer = MFCreateMemoryBuffer(data.len() as u32)?;
            let mut ptr = std::ptr::null_mut();
            buffer.Lock(&mut ptr, None, None)?;
            std::ptr::copy_nonoverlapping(data.as_ptr(), ptr, data.len());
            buffer.Unlock()?;
            buffer.SetCurrentLength(data.len() as u32)?;
            let sample = MFCreateSample()?;
            sample.AddBuffer(&buffer)?;
            sample.SetSampleTime(pts_us as i64 * 10)?;

            let mut newest = None;
            match self.mft.ProcessInput(0, &sample, 0) {
                Err(e) if e.code() == MF_E_NOTACCEPTING => {
                    newest = self.drain()?;
                    self.mft
                        .ProcessInput(0, &sample, 0)
                        .context("ProcessInput")?;
                }
                r => r.context("ProcessInput")?,
            }
            Ok(self.drain()?.or(newest))
        }
    }

    /// Takes every picture that is ready and returns the last one.
    fn drain(&mut self) -> anyhow::Result<Option<Frame>> {
        let mut newest = None;
        let mut changes = 0;
        loop {
            let mut out = [MFT_OUTPUT_DATA_BUFFER::default()];
            let mut status = 0;
            let result = unsafe { self.mft.ProcessOutput(0, &mut out, &mut status) };
            // Take ownership first so nothing leaks on any path.
            let sample = ManuallyDrop::into_inner(std::mem::take(&mut out[0].pSample));
            drop(ManuallyDrop::into_inner(std::mem::take(
                &mut out[0].pEvents,
            )));
            match result {
                Ok(()) => {
                    let sample = sample.context("decoder returned no sample")?;
                    newest = Some(self.frame(sample)?);
                }
                Err(e) if e.code() == MF_E_TRANSFORM_NEED_MORE_INPUT => return Ok(newest),
                Err(e) if e.code() == MF_E_TRANSFORM_STREAM_CHANGE => {
                    changes += 1;
                    ensure!(changes <= 4, "decoder keeps changing its format");
                    // Pictures of the old size are still valid, the pool keeps them.
                    self.set_output_type()?;
                }
                Err(e) => bail!(anyhow!(e).context("ProcessOutput")),
            }
        }
    }

    /// Picks NV12 from the decoder's offers and reads the visible size.
    fn set_output_type(&mut self) -> anyhow::Result<()> {
        unsafe {
            for i in 0.. {
                let ty = self
                    .mft
                    .GetOutputAvailableType(0, i)
                    .context("decoder offers no NV12 output (10-bit stream?)")?;
                if ty.GetGUID(&MF_MT_SUBTYPE)? != MFVideoFormat_NV12 {
                    continue;
                }
                self.mft.SetOutputType(0, &ty, 0).context("SetOutputType")?;
                let mut area = MFVideoArea::default();
                let bytes = std::slice::from_raw_parts_mut(
                    (&raw mut area).cast::<u8>(),
                    size_of::<MFVideoArea>(),
                );
                if ty
                    .GetBlob(&MF_MT_MINIMUM_DISPLAY_APERTURE, bytes, None)
                    .is_ok()
                {
                    self.width = area.Area.cx as u32;
                    self.height = area.Area.cy as u32;
                } else {
                    let size = ty.GetUINT64(&MF_MT_FRAME_SIZE)?;
                    self.width = (size >> 32) as u32;
                    self.height = size as u32;
                }
                break;
            }
        }
        Ok(())
    }

    fn frame(&self, sample: IMFSample) -> anyhow::Result<Frame> {
        unsafe {
            let buffer: IMFDXGIBuffer = sample
                .GetBufferByIndex(0)?
                .cast()
                .context("decoder output is not on the GPU")?;
            let mut texture: Option<ID3D11Texture2D> = None;
            buffer.GetResource(
                &ID3D11Texture2D::IID,
                (&raw mut texture).cast::<*mut core::ffi::c_void>(),
            )?;
            Ok(Frame {
                texture: texture.context("no texture in decoder output")?,
                slice: buffer.GetSubresourceIndex()?,
                width: self.width,
                height: self.height,
                pts_us: sample.GetSampleTime().unwrap_or(0).max(0) as u64 / 10,
                _sample: sample,
            })
        }
    }
}

impl Drop for Decoder {
    fn drop(&mut self) {
        unsafe {
            let _ = self.mft.ProcessMessage(MFT_MESSAGE_COMMAND_FLUSH, 0);
            let _ = self.mft.ProcessMessage(MFT_MESSAGE_SET_D3D_MANAGER, 0);
            let _ = MFShutdown();
        }
    }
}

/// The first synchronous HEVC decoder Windows offers (the HEVC Video Extensions).
fn find_decoder() -> anyhow::Result<IMFTransform> {
    let input = MFT_REGISTER_TYPE_INFO {
        guidMajorType: MFMediaType_Video,
        guidSubtype: MFVideoFormat_HEVC,
    };
    let category: GUID = MFT_CATEGORY_VIDEO_DECODER;
    unsafe {
        let mut list: *mut Option<IMFActivate> = std::ptr::null_mut();
        let mut count = 0;
        MFTEnumEx(
            category,
            MFT_ENUM_FLAG_SYNCMFT | MFT_ENUM_FLAG_LOCALMFT | MFT_ENUM_FLAG_SORTANDFILTER,
            Some(&input),
            None,
            &mut list,
            &mut count,
        )?;
        let mut found = None;
        if !list.is_null() {
            for i in 0..count as usize {
                // Reading out of the array takes over its reference.
                if let Some(activate) = std::ptr::read(list.add(i))
                    && found.is_none()
                {
                    found = activate.ActivateObject::<IMFTransform>().ok();
                }
            }
            CoTaskMemFree(Some(list as *const _));
        }
        found.context("no HEVC decoder: install the HEVC Video Extensions")
    }
}

/// True if the access unit holds an IRAP slice (NAL types 16..=23).
fn is_key_frame(data: &[u8]) -> bool {
    data.windows(4)
        .any(|w| w[..3] == [0, 0, 1] && (16..=23).contains(&((w[3] >> 1) & 0x3f)))
}
