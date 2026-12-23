//! Reads the fingers on a Windows precision touchpad (raw HID input), so that a two-finger
//! swipe can be copied to the phone's screen as it happens: down, move, hold, lift.
use std::cell::RefCell;
use windows::Win32::Devices::HumanInterfaceDevice::*;
use windows::Win32::Foundation::{HANDLE, HWND, LPARAM};
use windows::Win32::UI::Input::*;

/// One report of the pad: fingers down, their centre and spread as fractions of the pad.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct PadFrame {
    pub fingers: u32,
    pub centre: (f32, f32),
    pub spread: f32,
    /// The first two contacts.
    pub points: [(f32, f32); 2],
}

pub fn frame_of(points: &[(f32, f32)]) -> PadFrame {
    let n = points.len().max(1) as f32;
    let centre = points.iter().fold((0.0, 0.0), |a, p| (a.0 + p.0 / n, a.1 + p.1 / n));
    let spread = points.iter().map(|p| (p.0 - centre.0).hypot(p.1 - centre.1)).sum::<f32>() / n;
    let at = |i: usize| points.get(i).copied().unwrap_or_default();
    PadFrame { fingers: points.len() as u32, centre, spread, points: [at(0), at(1)] }
}

/// The pad, reported also while another window has the focus: Windows still scrolls the window under
/// the pointer then, and without the fingers it only gets wheel steps, which stutter.
fn device(hwnd: HWND) -> RAWINPUTDEVICE {
    RAWINPUTDEVICE { usUsagePage: 0x0D, usUsage: 0x05, dwFlags: RIDEV_INPUTSINK, hwndTarget: hwnd }
}

pub fn register(hwnd: HWND) -> windows::core::Result<()> {
    let device = device(hwnd);
    unsafe { RegisterRawInputDevices(&[device], size_of::<RAWINPUTDEVICE>() as u32) }
}

#[derive(Default)]
struct Partial {
    expected: usize,
    seen: usize,
    down: Vec<(f32, f32)>,
}

thread_local! {
    static PARTIAL: RefCell<Partial> = RefCell::default();
}

/// Call from the window procedure on `WM_INPUT`; returns the frames the message completes.
pub fn read(lp: LPARAM) -> Vec<PadFrame> {
    unsafe { read_raw(HRAWINPUT(lp.0 as *mut _)) }.unwrap_or_default()
}

/// What Windows knows about the pad's reports. None if the device is gone (or the report was injected
/// and has no device): the HID calls would then read an invalid address.
fn preparsed(device: HANDLE) -> Option<Vec<u64>> {
    unsafe {
        let mut n = 0u32;
        if GetRawInputDeviceInfoW(Some(device), RIDI_PREPARSEDDATA, None, &mut n) != 0 || n == 0 {
            return None;
        }
        let mut data = vec![0u64; (n as usize).div_ceil(8)];
        let got = GetRawInputDeviceInfoW(Some(device), RIDI_PREPARSEDDATA, Some(data.as_mut_ptr().cast()), &mut n);
        (got != 0 && got != u32::MAX).then_some(data)
    }
}

unsafe fn read_raw(handle: HRAWINPUT) -> Option<Vec<PadFrame>> {
    unsafe {
        let header = size_of::<RAWINPUTHEADER>() as u32;
        let mut size = 0u32;
        GetRawInputData(handle, RID_INPUT, None, &mut size, header);
        // u64s keep the buffer aligned for RAWINPUT.
        let mut buf = vec![0u64; (size as usize).div_ceil(8)];
        if size == 0 || GetRawInputData(handle, RID_INPUT, Some(buf.as_mut_ptr().cast()), &mut size, header) != size {
            return None;
        }
        let raw = &*(buf.as_ptr() as *const RAWINPUT);
        if raw.header.dwType != RIM_TYPEHID.0 {
            return None;
        }
        let hid = &raw.data.hid;
        let (len, count) = (hid.dwSizeHid as usize, hid.dwCount as usize);
        let bytes = std::slice::from_raw_parts(hid.bRawData.as_ptr(), len * count);

        let pre = preparsed(raw.header.hDevice)?;
        let pre = PHIDP_PREPARSED_DATA(pre.as_ptr() as isize);
        let mut caps = HIDP_CAPS::default();
        HidP_GetCaps(pre, &mut caps).ok().ok()?;
        let mut n_values = caps.NumberInputValueCaps;
        let mut values = vec![HIDP_VALUE_CAPS::default(); n_values as usize];
        HidP_GetValueCaps(HidP_Input, values.as_mut_ptr(), &mut n_values, pre).ok().ok()?;
        values.truncate(n_values as usize);
        let usage_of = |v: &HIDP_VALUE_CAPS| if v.IsRange { v.Anonymous.Range.UsageMin } else { v.Anonymous.NotRange.Usage };
        let max_of = |link: u16, usage: u16| {
            values.iter().find(|v| v.UsagePage == 1 && v.LinkCollection == link && usage_of(v) == usage).map(|v| v.LogicalMax.max(1) as f32)
        };
        // One link collection per finger slot.
        let mut slots: Vec<u16> = values.iter().filter(|v| v.UsagePage == 1 && usage_of(v) == 0x30).map(|v| v.LinkCollection).collect();
        slots.sort_unstable();
        slots.dedup();

        let mut frames = Vec::new();
        for report in bytes.chunks_exact(len.max(1)) {
            let mut report = report.to_vec();
            let value = |link: u16, page: u16, usage: u16, report: &[u8]| {
                let mut v = 0u32;
                HidP_GetUsageValue(HidP_Input, page, Some(link), usage, &mut v, pre, report).ok().ok().map(|_| v)
            };
            let contacts = value(0, 0x0D, 0x54, &report).unwrap_or(0) as usize;
            let points: Vec<(bool, (f32, f32))> = slots
                .iter()
                .filter_map(|&link| {
                    let x = value(link, 1, 0x30, &report)? as f32 / max_of(link, 0x30)?;
                    let y = value(link, 1, 0x31, &report)? as f32 / max_of(link, 0x31)?;
                    let mut usages = [0u16; 8];
                    let mut n = usages.len() as u32;
                    let tip = HidP_GetUsages(HidP_Input, 0x0D, Some(link), usages.as_mut_ptr(), &mut n, pre, &mut report).ok().is_ok()
                        && usages[..n as usize].contains(&0x42);
                    Some((tip, (x, y)))
                })
                .collect();
            PARTIAL.with(|p| {
                let mut p = p.borrow_mut();
                // Some pads spread one frame over several reports: only the first has the count.
                if contacts > 0 {
                    *p = Partial { expected: contacts, ..Default::default() };
                }
                let take = p.expected.saturating_sub(p.seen).min(points.len());
                p.seen += take;
                p.down.extend(points.iter().take(take).filter(|c| c.0).map(|c| c.1));
                if p.seen >= p.expected {
                    frames.push(frame_of(&p.down));
                    *p = Partial::default();
                }
            });
        }
        Some(frames)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_fingers_are_read_without_focus() {
        assert!(device(HWND::default()).dwFlags.contains(RIDEV_INPUTSINK));
    }

    #[test]
    fn a_pad_that_is_gone_gives_no_data() {
        assert!(preparsed(HANDLE::default()).is_none());
        assert!(preparsed(HANDLE(0x7FFF_FFF0 as *mut _)).is_none());
        assert!(read(LPARAM(0)).is_empty());
    }
}
