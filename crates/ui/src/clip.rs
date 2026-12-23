//! Pictures on the Windows clipboard, converted with WIC (COM must be set up on the thread).
use anyhow::{Result, ensure};
use windows::Win32::Foundation::{GlobalFree, HANDLE, HGLOBAL, HWND};
use windows::Win32::Graphics::Gdi::{BI_BITFIELDS, BITMAPV5HEADER, HBITMAP, HPALETTE};
use windows::Win32::Graphics::Imaging::*;
use windows::Win32::System::Com::{CLSCTX_INPROC_SERVER, CoCreateInstance, IStream, STREAM_SEEK_SET};
use windows::Win32::System::Com::StructuredStorage::CreateStreamOnHGlobal;
use windows::Win32::System::DataExchange::*;
use windows::Win32::System::Memory::*;
use windows::Win32::System::Ole::{CF_BITMAP, CF_DIBV5};
use windows::core::w;

/// Opens the clipboard, waiting a moment while another program (a clipboard tool) has it.
pub fn open(hwnd: HWND) -> windows::core::Result<()> {
    let mut result = Ok(());
    for _ in 0..10 {
        result = unsafe { OpenClipboard(Some(hwnd)) };
        if result.is_ok() {
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(10));
    }
    result
}

/// The same text apart from line endings. Writing it again would set off clipboard sync tools,
/// which send it back to the phone, and so on without end.
pub fn same_text(a: &str, b: &str) -> bool {
    a == b || a.replace("\r\n", "\n") == b.replace("\r\n", "\n")
}

fn is_png(data: &[u8]) -> bool {
    data.starts_with(b"\x89PNG\r\n\x1a\n")
}

fn factory() -> windows::core::Result<IWICImagingFactory> {
    unsafe { CoCreateInstance(&CLSID_WICImagingFactory, None, CLSCTX_INPROC_SERVER) }
}

/// PNG or JPEG -> width, height and top-down BGRA.
fn decode(data: &[u8]) -> Result<(u32, u32, Vec<u8>)> {
    unsafe {
        let f = factory()?;
        let stream = f.CreateStream()?;
        stream.InitializeFromMemory(data)?;
        let frame = f.CreateDecoderFromStream(&stream, std::ptr::null(), WICDecodeMetadataCacheOnDemand)?.GetFrame(0)?;
        let convert = f.CreateFormatConverter()?;
        convert.Initialize(&frame, &GUID_WICPixelFormat32bppBGRA, WICBitmapDitherTypeNone, None, 0.0, WICBitmapPaletteTypeCustom)?;
        let (mut w, mut h) = (0, 0);
        convert.GetSize(&mut w, &mut h)?;
        ensure!(w > 0 && h > 0 && u64::from(w) * u64::from(h) <= 64_000_000, "picture size {w}x{h}");
        let mut pixels = vec![0; w as usize * h as usize * 4];
        convert.CopyPixels(std::ptr::null(), w * 4, &mut pixels)?;
        Ok((w, h, pixels))
    }
}

/// A CF_DIBV5 block: header, then the rows from the bottom up.
fn dib_v5(w: u32, h: u32, bgra: &[u8]) -> Vec<u8> {
    let header = BITMAPV5HEADER {
        bV5Size: size_of::<BITMAPV5HEADER>() as u32,
        bV5Width: w as i32,
        bV5Height: h as i32,
        bV5Planes: 1,
        bV5BitCount: 32,
        bV5Compression: BI_BITFIELDS,
        bV5SizeImage: bgra.len() as u32,
        bV5RedMask: 0x00FF_0000,
        bV5GreenMask: 0x0000_FF00,
        bV5BlueMask: 0x0000_00FF,
        bV5AlphaMask: 0xFF00_0000,
        // "sRGB"
        bV5CSType: 0x7352_4742,
        ..Default::default()
    };
    // The header is plain numbers without padding.
    let bytes = unsafe { std::slice::from_raw_parts((&raw const header).cast::<u8>(), size_of::<BITMAPV5HEADER>()) };
    let mut out = bytes.to_vec();
    for row in bgra.chunks(w as usize * 4).rev() {
        out.extend_from_slice(row);
    }
    out
}

/// Puts one format on the open clipboard; on success the system owns the memory.
unsafe fn put(format: u32, data: &[u8]) -> Result<()> {
    unsafe {
        let g = GlobalAlloc(GMEM_MOVEABLE, data.len())?;
        let p = GlobalLock(g) as *mut u8;
        if !p.is_null() {
            std::ptr::copy_nonoverlapping(data.as_ptr(), p, data.len());
            let _ = GlobalUnlock(g);
            if SetClipboardData(format, Some(HANDLE(g.0))).is_ok() {
                return Ok(());
            }
        }
        let _ = GlobalFree(Some(g));
        anyhow::bail!("the clipboard refused the picture")
    }
}

/// A picture copied on the phone -> the Windows clipboard.
pub fn set_image(hwnd: HWND, data: &[u8]) -> Result<()> {
    let (w, h, pixels) = decode(data)?;
    let dib = dib_v5(w, h, &pixels);
    unsafe {
        open(hwnd)?;
        let result = (|| {
            EmptyClipboard()?;
            if is_png(data) {
                put(RegisterClipboardFormatW(w!("PNG")), data)?;
            }
            put(CF_DIBV5.0 as u32, &dib)
        })();
        let _ = CloseClipboard();
        result
    }
}

fn encode(f: &IWICImagingFactory, source: &IWICBitmap) -> Result<Vec<u8>> {
    unsafe {
        let stream: IStream = CreateStreamOnHGlobal(HGLOBAL::default(), true)?;
        let encoder = f.CreateEncoder(&GUID_ContainerFormatPng, std::ptr::null())?;
        encoder.Initialize(&stream, WICBitmapEncoderNoCache)?;
        let mut frame = None;
        encoder.CreateNewFrame(&mut frame, std::ptr::null_mut())?;
        let frame = frame.ok_or_else(|| anyhow::anyhow!("no PNG frame"))?;
        frame.Initialize(None)?;
        frame.WriteSource(source, std::ptr::null())?;
        frame.Commit()?;
        encoder.Commit()?;
        let mut end = 0;
        stream.Seek(0, windows::Win32::System::Com::STREAM_SEEK_CUR, Some(&mut end))?;
        stream.Seek(0, STREAM_SEEK_SET, None)?;
        let mut out = vec![0u8; end as usize];
        let mut read = 0;
        stream.Read(out.as_mut_ptr().cast(), out.len() as u32, Some(&mut read)).ok()?;
        out.truncate(read as usize);
        Ok(out)
    }
}

/// Top-down RGBA as a PNG file.
pub fn png(w: u32, h: u32, rgba: &[u8]) -> Result<Vec<u8>> {
    let bgra: Vec<u8> = rgba.chunks_exact(4).flat_map(|p| [p[2], p[1], p[0], p[3]]).collect();
    let f = factory()?;
    let bitmap = unsafe { f.CreateBitmapFromMemory(w, h, &GUID_WICPixelFormat32bppBGRA, w * 4, &bgra)? };
    encode(&f, &bitmap)
}

/// The picture on the Windows clipboard as PNG, if there is one.
pub fn get_image(hwnd: HWND) -> Option<Vec<u8>> {
    unsafe {
        open(hwnd).ok()?;
        // Programs that offer PNG keep transparency; otherwise Windows makes a bitmap from any DIB.
        let png = GetClipboardData(RegisterClipboardFormatW(w!("PNG"))).ok().and_then(|h| {
            let g = HGLOBAL(h.0);
            let p = GlobalLock(g) as *const u8;
            if p.is_null() {
                return None;
            }
            let data = std::slice::from_raw_parts(p, GlobalSize(g)).to_vec();
            let _ = GlobalUnlock(g);
            is_png(&data).then_some(data)
        });
        let png = png.or_else(|| {
            let bitmap = HBITMAP(GetClipboardData(CF_BITMAP.0 as u32).ok()?.0);
            let f = factory().ok()?;
            // Alpha in clipboard bitmaps is often all zero.
            let source = f.CreateBitmapFromHBITMAP(bitmap, HPALETTE::default(), WICBitmapIgnoreAlpha).ok()?;
            encode(&f, &source).ok()
        });
        let _ = CloseClipboard();
        png
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use windows::Win32::System::Com::{COINIT_APARTMENTTHREADED, CoInitializeEx};

    #[test]
    fn png_is_decoded_encoded_and_turned_into_a_dib() {
        let _ = unsafe { CoInitializeEx(None, COINIT_APARTMENTTHREADED) };
        // Red over blue, one pixel wide.
        let path = std::env::temp_dir().join(format!("iphone-mirror-clip-{}.png", std::process::id()));
        crate::hooks::write_png(&path, 1, 2, &[255, 0, 0, 255, 0, 0, 255, 255]).unwrap();
        let png = std::fs::read(&path).unwrap();
        let _ = std::fs::remove_file(path);
        assert!(is_png(&png) && !is_png(b"\xFF\xD8\xFF"));
        let (w, h, pixels) = decode(&png).unwrap();
        assert_eq!((w, h, &pixels[..]), (1, 2, &[0, 0, 255, 255, 255, 0, 0, 255][..]));
        let dib = dib_v5(w, h, &pixels);
        assert_eq!(dib.len(), 124 + 8);
        assert_eq!(&dib[124..128], &[255, 0, 0, 255], "bottom row first");
        let f = factory().unwrap();
        let bitmap = unsafe { f.CreateBitmapFromMemory(w, h, &GUID_WICPixelFormat32bppBGRA, w * 4, &pixels) }.unwrap();
        assert_eq!(decode(&encode(&f, &bitmap).unwrap()).unwrap(), (w, h, pixels.clone()));
        assert!(decode(b"not a picture").is_err());
        // A bitmap read without its alpha, as from CF_BITMAP.
        let clear: Vec<u8> = pixels.chunks(4).flat_map(|p| [p[0], p[1], p[2], 0]).collect();
        let bitmap = unsafe { f.CreateBitmapFromMemory(w, h, &GUID_WICPixelFormat32bppBGR, w * 4, &clear) }.unwrap();
        assert_eq!(decode(&encode(&f, &bitmap).unwrap()).unwrap(), (w, h, pixels));
    }

    #[test]
    fn text_already_on_the_clipboard_is_recognised() {
        assert!(same_text("a\r\nb", "a\nb") && same_text("", ""));
        assert!(!same_text("a", "a "));
    }
}
