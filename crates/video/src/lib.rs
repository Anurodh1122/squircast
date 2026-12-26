//! HEVC decoding with the Media Foundation decoder MFT (DXVA) on the caller's D3D11 device.

use anyhow::{Context, anyhow, bail, ensure};
use std::mem::ManuallyDrop;
use windows::Win32::Graphics::Direct3D::*;
use windows::Win32::Graphics::Direct3D11::*;
use windows::Win32::Graphics::Dxgi::Common::DXGI_FORMAT_NV12;
use windows::Win32::Graphics::Dxgi::{CreateDXGIFactory1, IDXGIAdapter, IDXGIFactory1};
use windows::Win32::Media::MediaFoundation::*;
use windows::Win32::System::Com::{COINIT_MULTITHREADED, CoInitializeEx, CoTaskMemFree};
use windows_core::{GUID, Interface};

/// Flags `create_device` uses. A device made elsewhere needs at least these.
pub const DEVICE_FLAGS: D3D11_CREATE_DEVICE_FLAG = D3D11_CREATE_DEVICE_FLAG(
    D3D11_CREATE_DEVICE_VIDEO_SUPPORT.0 | D3D11_CREATE_DEVICE_BGRA_SUPPORT.0,
);

/// Creates a D3D11 device (and immediate context) suitable for [`Decoder`], with
/// multithread protection on. `None` takes the default adapter, or another one if only that one
/// can decode the video. A PC without a usable graphics card gets Windows' software renderer, so
/// that the window can still say what is wrong.
pub fn create_device(
    adapter: Option<&IDXGIAdapter>,
) -> anyhow::Result<(ID3D11Device, ID3D11DeviceContext)> {
    if let Some(a) = adapter {
        return device_on(Some(a), D3D_DRIVER_TYPE_UNKNOWN, DEVICE_FLAGS);
    }
    // The others are only made if the default one cannot decode.
    let others = adapters().into_iter().filter_map(|a| device_on(Some(&a), D3D_DRIVER_TYPE_UNKNOWN, DEVICE_FLAGS).ok());
    let default = device_on(None, D3D_DRIVER_TYPE_HARDWARE, DEVICE_FLAGS).ok();
    if let Some(made) = choose(default.into_iter().chain(others), |(d, _)| decodes_hevc(d)) {
        return Ok(made);
    }
    eprintln!("video: no usable graphics card, drawing in software");
    device_on(None, D3D_DRIVER_TYPE_WARP, D3D11_CREATE_DEVICE_BGRA_SUPPORT)
}

/// The first one that is able, else the first one.
fn choose<T>(made: impl Iterator<Item = T>, able: impl Fn(&T) -> bool) -> Option<T> {
    let mut first = None;
    for one in made {
        if able(&one) {
            return Some(one);
        }
        first.get_or_insert(one);
    }
    first
}

fn adapters() -> Vec<IDXGIAdapter> {
    let Ok(factory) = (unsafe { CreateDXGIFactory1::<IDXGIFactory1>() }) else { return Vec::new() };
    (0..).map_while(|i| unsafe { factory.EnumAdapters(i) }.ok()).collect()
}

fn decodes_hevc(device: &ID3D11Device) -> bool {
    device.cast::<ID3D11VideoDevice>().is_ok_and(|video| {
        unsafe { video.CheckVideoDecoderFormat(&D3D11_DECODER_PROFILE_HEVC_VLD_MAIN, DXGI_FORMAT_NV12) }
            .is_ok_and(|b| b.as_bool())
    })
}

fn device_on(
    adapter: Option<&IDXGIAdapter>,
    driver: D3D_DRIVER_TYPE,
    flags: D3D11_CREATE_DEVICE_FLAG,
) -> anyhow::Result<(ID3D11Device, ID3D11DeviceContext)> {
    let (mut device, mut context) = (None, None);
    unsafe {
        D3D11CreateDevice(
            adapter,
            driver,
            Default::default(),
            flags,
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

/// What the phone's video is coded in.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Codec {
    Hevc,
    H264,
}

impl Codec {
    fn subtype(self) -> GUID {
        match self {
            Codec::Hevc => MFVideoFormat_HEVC,
            Codec::H264 => MFVideoFormat_H264,
        }
    }

    fn profile(self) -> GUID {
        match self {
            Codec::Hevc => D3D11_DECODER_PROFILE_HEVC_VLD_MAIN,
            Codec::H264 => D3D11_DECODER_PROFILE_H264_VLD_NOFGT,
        }
    }
}

/// What to ask the phone for: HEVC, or H.264 if only that can be decoded here. `MIRROR_H264=1`
/// asks for H.264. Looks on a thread of its own, so the caller's COM is not set up by this.
pub fn preferred_codec() -> Codec {
    if std::env::var_os("MIRROR_H264").is_some() {
        return Codec::H264;
    }
    let look = || {
        let Ok((device, _)) = create_device(None) else { return Codec::Hevc };
        let can = |c| Decoder::new(&device, c).is_ok();
        if !can(Codec::Hevc) && can(Codec::H264) { Codec::H264 } else { Codec::Hevc }
    };
    std::thread::spawn(look).join().unwrap_or(Codec::Hevc)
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

/// Media Foundation, started. Shut down on drop, which must come after every object made with it.
struct Started;

impl Started {
    fn new() -> anyhow::Result<Self> {
        unsafe { MFStartup(MF_VERSION, MFSTARTUP_LITE) }.context("MFStartup")?;
        Ok(Self)
    }
}

impl Drop for Started {
    fn drop(&mut self) {
        #[cfg(test)]
        tests::at_shutdown();
        unsafe {
            let _ = MFShutdown();
        }
    }
}

pub struct Decoder {
    mft: IMFTransform,
    device: ID3D11Device,
    _manager: IMFDXGIDeviceManager,
    width: u32,
    height: u32,
    codec: Codec,
    /// Set until a key frame arrives (at start and after an error).
    need_key: bool,
    skipped: u32,
    silent: u32,
    // Fields are dropped in order: this stays last, so the decoder and manager are released first.
    _started: Started,
}

impl Decoder {
    pub fn new(device: &ID3D11Device, codec: Codec) -> anyhow::Result<Self> {
        unsafe {
            // Fails harmlessly if the thread already has another apartment.
            let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
        }
        let mut decoder = Self::open(device, codec, Started::new()?)?;
        decoder.begin()?;
        Ok(decoder)
    }

    /// An early return drops the locals before `started`, so Media Foundation ends last there too.
    fn open(device: &ID3D11Device, codec: Codec, started: Started) -> anyhow::Result<Self> {
        unsafe {
            protect(device)?;
            // Without this the MFT would silently decode in software and upload.
            let video: ID3D11VideoDevice = device
                .cast()
                .context("D3D11 device has no video interface")?;
            ensure!(
                video
                    .CheckVideoDecoderFormat(&codec.profile(), DXGI_FORMAT_NV12)
                    .is_ok_and(|b| b.as_bool()),
                "this GPU cannot decode {codec:?} to NV12"
            );

            let mut token = 0;
            let mut manager = None;
            MFCreateDXGIDeviceManager(&mut token, &mut manager)?;
            let manager: IMFDXGIDeviceManager = manager.context("no DXGI device manager")?;
            manager.ResetDevice(device, token)?;

            let mft = find_decoder(codec)?;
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
            input.SetGUID(&MF_MT_SUBTYPE, &codec.subtype())?;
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

            Ok(Decoder {
                mft,
                device: device.clone(),
                _manager: manager,
                width: 0,
                height: 0,
                codec,
                need_key: true,
                skipped: 0,
                silent: 0,
                _started: started,
            })
        }
    }

    fn begin(&mut self) -> anyhow::Result<()> {
        self.set_output_type()?;
        unsafe {
            self.mft.ProcessMessage(MFT_MESSAGE_NOTIFY_BEGIN_STREAMING, 0)?;
            self.mft.ProcessMessage(MFT_MESSAGE_NOTIFY_START_OF_STREAM, 0)?;
        }
        Ok(())
    }

    /// Feed one Annex B HEVC access unit; returns the newest picture, if one came out.
    ///
    /// After an `Err` the decoder has reset itself and waits for a key frame.
    pub fn decode(&mut self, data: &[u8], pts_us: u64) -> anyhow::Result<Option<Frame>> {
        if data.is_empty() {
            return Ok(None);
        }
        if self.need_key {
            if !is_key_frame(data, self.codec) {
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
        }
    }
}

/// The first synchronous decoder Windows offers: its own for H.264, the HEVC Video Extensions.
fn find_decoder(codec: Codec) -> anyhow::Result<IMFTransform> {
    let input = MFT_REGISTER_TYPE_INFO {
        guidMajorType: MFMediaType_Video,
        guidSubtype: codec.subtype(),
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
        found.with_context(|| format!("no {codec:?} decoder"))
    }
}

/// True if the access unit holds a picture that stands alone: HEVC IRAP (NAL types 16..=23) or
/// H.264 IDR (5).
fn is_key_frame(data: &[u8], codec: Codec) -> bool {
    data.windows(4).any(|w| {
        w[..3] == [0, 0, 1]
            && match codec {
                Codec::Hevc => (16..=23).contains(&((w[3] >> 1) & 0x3f)),
                Codec::H264 => w[3] & 0x1f == 5,
            }
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::{Cell, RefCell};

    thread_local! {
        static WATCHED: RefCell<Option<IMFDXGIDeviceManager>> = const { RefCell::new(None) };
        static HELD: Cell<Option<u32>> = const { Cell::new(None) };
    }

    /// Counts who still holds the watched manager, besides the test, when Media Foundation ends.
    pub(super) fn at_shutdown() {
        WATCHED.with_borrow(|m| {
            if let Some(m) = m {
                let raw = m.as_raw();
                // SAFETY: `m` is alive; AddRef and Release are paired.
                let left = unsafe {
                    let table = *raw.cast::<*const windows_core::IUnknown_Vtbl>();
                    ((*table).AddRef)(raw);
                    ((*table).Release)(raw)
                };
                HELD.set(Some(left - 1));
            }
        });
    }

    #[test]
    fn media_foundation_is_shut_down_after_the_decoder_is_released() {
        let (device, _context) = create_device(None).unwrap();
        let decoder = Decoder::new(&device, Codec::Hevc).unwrap();
        WATCHED.set(Some(decoder._manager.clone()));
        drop(decoder);
        WATCHED.set(None);
        assert_eq!(HELD.get(), Some(0), "nothing holds the device manager at shutdown");
    }

    #[test]
    fn another_graphics_card_is_taken_only_if_the_first_cannot_decode() {
        let pick = |cards: &[u8]| super::choose(cards.iter().copied(), |&c| c >= 10);
        assert_eq!(pick(&[10, 11]), Some(10));
        assert_eq!(pick(&[1, 2, 12, 13]), Some(12));
        assert_eq!(pick(&[1, 2]), Some(1), "none can: the first, which says so");
        assert_eq!(pick(&[]), None);
    }
}
