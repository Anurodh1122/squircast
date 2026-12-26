//! The default output device in WASAPI shared mode. Used only from the audio thread.

use crate::jitter::Jitter;
use std::time::{Duration, Instant};
use windows::Win32::Media::Audio::*;
use windows::core::{Error, HRESULT};
use windows::Win32::System::Com::{CLSCTX_ALL, COINIT_MULTITHREADED, CoCreateInstance, CoInitializeEx, CoTaskMemFree};

/// How often to retry a failed device and to look for a new default device.
const CHECK: Duration = Duration::from_millis(500);
/// Device buffer asked for, in 100 ns units (20 ms). Windows may round it up.
const BUFFER: i64 = 200_000;

struct Stream {
    client: IAudioClient,
    render: IAudioRenderClient,
    frames: u32,
    device: String,
}

impl Drop for Stream {
    fn drop(&mut self) {
        unsafe {
            let _ = self.client.Stop();
        }
    }
}

pub struct Output {
    // Field order matters: the stream is released before the enumerator.
    stream: Option<Stream>,
    devices: Option<IMMDeviceEnumerator>,
    checked: Option<Instant>,
    /// The device that could not be opened and why, so that each reason is logged once.
    refused: Option<(String, HRESULT)>,
}

impl Output {
    pub fn new() -> Self {
        // SAFETY: called once on the audio thread, which lives as long as the COM objects.
        let devices = unsafe {
            let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
            CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL).ok()
        };
        Self { stream: None, devices, checked: None, refused: None }
    }

    /// Move what the jitter buffer has ready into the device, opening or reopening it as needed.
    pub fn feed(&mut self, jitter: &mut Jitter, muted: bool) {
        if self.checked.is_none_or(|t| t.elapsed() >= CHECK) {
            self.checked = Some(Instant::now());
            self.follow_default();
        }
        let Some(s) = &self.stream else {
            jitter.clear(); // no device: never let sound pile up
            return;
        };
        if unsafe { write(s, jitter, muted) }.is_err() {
            // Unplugged or reconfigured: reopen on the next pass.
            self.stream = None;
            self.checked = None;
        }
    }

    /// Lets go of the device. A running stream keeps the PC from going to sleep, even a silent one.
    pub fn rest(&mut self) {
        (self.stream, self.checked) = (None, None);
    }

    fn follow_default(&mut self) {
        let Some(devices) = &self.devices else { return };
        // SAFETY: plain COM calls on this thread.
        let found = unsafe { devices.GetDefaultAudioEndpoint(eRender, eConsole).and_then(|d| Ok((id(&d)?, d))) };
        match found {
            Ok((id, device)) => {
                if self.stream.as_ref().is_none_or(|s| s.device != id) {
                    self.stream = None;
                    match unsafe { open(&device, id.clone()) } {
                        Ok(stream) => (self.stream, self.refused) = (Some(stream), None),
                        Err(e) => {
                            if let Some(line) = self.refusal(id, &e) {
                                eprintln!("{line}");
                            }
                        }
                    }
                }
            }
            Err(_) => self.stream = None,
        }
    }

    /// What to log about a device that could not be opened; `None` while it keeps failing the same way.
    fn refusal(&mut self, id: String, e: &Error) -> Option<String> {
        let now = Some((id, e.code()));
        if self.refused == now {
            return None;
        }
        self.refused = now;
        Some(format!("audio: sound device not opened, trying again: {e}"))
    }
}

unsafe fn id(device: &IMMDevice) -> windows::core::Result<String> {
    unsafe {
        let p = device.GetId()?;
        let s = String::from_utf16_lossy(p.as_wide());
        CoTaskMemFree(Some(p.0 as *const _));
        Ok(s)
    }
}

unsafe fn open(device: &IMMDevice, id: String) -> windows::core::Result<Stream> {
    // 48 kHz 16-bit stereo; Windows converts to the device's mix format.
    let format = WAVEFORMATEX {
        wFormatTag: WAVE_FORMAT_PCM as u16,
        nChannels: 2,
        nSamplesPerSec: 48_000,
        nAvgBytesPerSec: 48_000 * 4,
        nBlockAlign: 4,
        wBitsPerSample: 16,
        cbSize: 0,
    };
    unsafe {
        let client: IAudioClient = device.Activate(CLSCTX_ALL, None)?;
        let flags = AUDCLNT_STREAMFLAGS_AUTOCONVERTPCM | AUDCLNT_STREAMFLAGS_SRC_DEFAULT_QUALITY;
        client.Initialize(AUDCLNT_SHAREMODE_SHARED, flags, BUFFER, 0, &format, None)?;
        let frames = client.GetBufferSize()?;
        let render: IAudioRenderClient = client.GetService()?;
        client.Start()?;
        Ok(Stream { client, render, frames, device: id })
    }
}

unsafe fn write(s: &Stream, jitter: &mut Jitter, muted: bool) -> windows::core::Result<()> {
    unsafe {
        let queued = s.client.GetCurrentPadding()?;
        let ready = jitter.ready();
        if queued == 0 && ready == 0 {
            jitter.underrun(); // an empty device buffer plays silence by itself
        }
        let n = ready.min(s.frames.saturating_sub(queued) as usize);
        if n == 0 {
            return Ok(());
        }
        let data = s.render.GetBuffer(n as u32)?;
        // SAFETY: the buffer holds n frames of two i16, as initialised above.
        let out = std::slice::from_raw_parts_mut(data.cast::<i16>(), n * 2);
        jitter.pop(out);
        let flags = if muted { AUDCLNT_BUFFERFLAGS_SILENT.0 as u32 } else { 0 };
        s.render.ReleaseBuffer(n as u32, flags)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_device_that_cannot_be_opened_is_logged_once_per_reason() {
        let mut output = Output { stream: None, devices: None, checked: None, refused: None };
        let held = Error::from(AUDCLNT_E_DEVICE_IN_USE);
        let line = output.refusal("a".into(), &held).expect("the first failure is logged");
        assert!(line.to_uppercase().contains("8889000A"), "names the error: {line}");
        assert_eq!(output.refusal("a".into(), &held), None, "a retry that fails the same way is not");
        assert!(output.refusal("a".into(), &AUDCLNT_E_SERVICE_NOT_RUNNING.into()).is_some(), "another reason");
        assert!(output.refusal("b".into(), &AUDCLNT_E_SERVICE_NOT_RUNNING.into()).is_some(), "another device");
    }

    /// Opens the real device and plays 100 ms of digital silence. Skips quietly without one.
    #[test]
    fn drains_silence_into_the_default_device() {
        let mut output = Output::new();
        let mut jitter = Jitter::new();
        output.follow_default();
        if output.stream.is_none() {
            eprintln!("no output device: not checked");
            return;
        }
        output.checked = Some(Instant::now());
        jitter.push(&[0; 9600]);
        for _ in 0..60 {
            output.feed(&mut jitter, true);
            std::thread::sleep(Duration::from_millis(5));
        }
        assert!(output.stream.is_some(), "the device stayed open");
        assert_eq!(jitter.ready(), 0, "everything was taken");
        output.rest();
        assert!(output.stream.is_none());
        output.feed(&mut jitter, true);
        assert!(output.stream.is_some(), "opened again for the next sound");
    }
}
