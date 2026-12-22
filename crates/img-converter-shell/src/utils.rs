use img_converter_common::{ConversionMatrix, ImageFormat, IniConfig};
use std::path::PathBuf;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, Instant};
use windows::core::{HRESULT, PWSTR};
use windows::Win32::Foundation::E_OUTOFMEMORY;
use windows::Win32::System::Com::{CoTaskMemAlloc, CoTaskMemFree};
use windows::Win32::UI::Shell::{IShellItem, IShellItemArray, SIGDN_FILESYSPATH};

/// How long a loaded configuration is reused: Explorer asks for the title, state
/// and icon of every entry each time a menu opens.
const CONFIG_LIFETIME: Duration = Duration::from_secs(1);

/// The user configuration, read from disk at most once per menu.
pub fn config() -> Arc<IniConfig> {
    static CACHE: Mutex<Option<(Instant, Arc<IniConfig>)>> = Mutex::new(None);
    let mut cache = CACHE.lock().unwrap_or_else(PoisonError::into_inner);
    match &*cache {
        Some((loaded, config)) if loaded.elapsed() < CONFIG_LIFETIME => config.clone(),
        _ => {
            let config = Arc::new(IniConfig::load_or_default());
            *cache = Some((Instant::now(), config.clone()));
            config
        }
    }
}

/// Encodes a string as NUL-terminated UTF-16.
pub fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

/// Allocates and copies a UTF-16 string using CoTaskMemAlloc for Windows COM return values.
pub unsafe fn alloc_co_task_str(s: &str) -> Result<PWSTR, HRESULT> {
    let wide = wide(s);
    let ptr = CoTaskMemAlloc(std::mem::size_of_val(wide.as_slice())) as *mut u16;
    if ptr.is_null() {
        return Err(E_OUTOFMEMORY);
    }
    std::ptr::copy_nonoverlapping(wide.as_ptr(), ptr, wide.len());
    Ok(PWSTR(ptr))
}

unsafe fn item_path(item: &IShellItem) -> Option<PathBuf> {
    let name = item.GetDisplayName(SIGDN_FILESYSPATH).ok()?;
    let path = name.to_string().unwrap_or_default();
    CoTaskMemFree(Some(name.as_ptr().cast()));
    (!path.is_empty()).then(|| path.into())
}

/// Extracts file paths from an IShellItemArray.
pub unsafe fn get_paths_from_item_array(items: Option<&IShellItemArray>) -> Vec<PathBuf> {
    let Some(items) = items else {
        return Vec::new();
    };
    (0..items.GetCount().unwrap_or(0))
        .filter_map(|i| item_path(&items.GetItemAt(i).ok()?))
        .collect()
}

/// Whether `files` were read from the same selection as `items`, told by the
/// number of files and the first and last ones: reading every path is slow for
/// large selections.
pub unsafe fn is_same_selection(items: &IShellItemArray, files: &[PathBuf]) -> bool {
    let (Some(first), Some(last)) = (files.first(), files.last()) else {
        return false;
    };
    let count = items.GetCount().unwrap_or(0);
    let is_item = |i: u32, path: &PathBuf| {
        items
            .GetItemAt(i)
            .is_ok_and(|item| item_path(&item).as_ref() == Some(path))
    };
    count as usize == files.len() && is_item(0, first) && is_item(count - 1, last)
}

/// Target formats offered for a selection. None when it includes an unsupported file.
pub fn get_available_targets_for_files(paths: &[PathBuf]) -> Vec<ImageFormat> {
    let formats: Option<Vec<ImageFormat>> =
        paths.iter().map(|p| ImageFormat::from_path(p)).collect();
    match formats {
        Some(formats) if !formats.is_empty() => {
            ConversionMatrix::get_targets_for_selection_with_config(&formats, &config())
        }
        _ => Vec::new(),
    }
}

/// Returns the context menu icon bitmap, created once and kept for the lifetime of
/// the DLL (Explorer does not take ownership of `hbmpItem`, so creating one per
/// menu invocation would leak a GDI object every time the menu opens).
pub fn get_app_icon_bitmap() -> windows::Win32::Graphics::Gdi::HBITMAP {
    use std::sync::OnceLock;
    static BITMAP: OnceLock<isize> = OnceLock::new();
    let handle = *BITMAP.get_or_init(|| unsafe { create_app_icon_bitmap().0 as isize });
    windows::Win32::Graphics::Gdi::HBITMAP(handle as *mut _)
}

/// Loads the application icon and converts it into a 32-bit PARGB HBITMAP.
unsafe fn create_app_icon_bitmap() -> windows::Win32::Graphics::Gdi::HBITMAP {
    use windows::core::PCWSTR;
    use windows::Win32::Graphics::Gdi::{
        CreateCompatibleDC, CreateDIBSection, DeleteDC, GetDC, ReleaseDC, SelectObject, BITMAPINFO,
        BITMAPINFOHEADER, BI_RGB, DIB_RGB_COLORS, HBITMAP,
    };
    use windows::Win32::UI::WindowsAndMessaging::{
        DestroyIcon, DrawIconEx, GetSystemMetrics, LoadImageW, DI_NORMAL, HICON, IMAGE_ICON,
        LR_DEFAULTCOLOR, LR_LOADFROMFILE, SM_CXSMICON, SM_CYSMICON,
    };

    let cx = GetSystemMetrics(SM_CXSMICON);
    let cy = GetSystemMetrics(SM_CYSMICON);
    let cx = if cx > 0 { cx } else { 16 };
    let cy = if cy > 0 { cy } else { 16 };

    let mut hicon = HICON::default();

    // Icon resource of this DLL, or app.ico next to it.
    let hinst = crate::get_instance_handle();
    if !hinst.0.is_null() {
        #[allow(clippy::manual_dangling_ptr)]
        if let Ok(handle) = LoadImageW(
            hinst,
            PCWSTR(1 as *const u16),
            IMAGE_ICON,
            cx,
            cy,
            LR_DEFAULTCOLOR,
        ) {
            if !handle.0.is_null() {
                hicon = HICON(handle.0);
            }
        }
    }

    if hicon.0.is_null() {
        if let Some(dir) = crate::module_dir() {
            let ico_path = dir.join("app.ico");
            let wide = wide(&ico_path.to_string_lossy());
            if let Ok(handle) = LoadImageW(
                None,
                PCWSTR(wide.as_ptr()),
                IMAGE_ICON,
                cx,
                cy,
                LR_LOADFROMFILE,
            ) {
                if !handle.0.is_null() {
                    hicon = HICON(handle.0);
                }
            }
        }
    }

    if hicon.0.is_null() {
        return HBITMAP::default();
    }

    let hdc_screen = GetDC(None);
    let hdc_mem = CreateCompatibleDC(hdc_screen);

    let bi = BITMAPINFO {
        bmiHeader: BITMAPINFOHEADER {
            biSize: std::mem::size_of::<BITMAPINFOHEADER>() as u32,
            biWidth: cx,
            biHeight: cy, // Standard bottom-up DIB
            biPlanes: 1,
            biBitCount: 32,
            biCompression: BI_RGB.0,
            biSizeImage: (cx * cy * 4) as u32,
            ..Default::default()
        },
        ..Default::default()
    };

    let mut ppv_bits: *mut std::ffi::c_void = std::ptr::null_mut();
    let hbmp = CreateDIBSection(hdc_mem, &bi, DIB_RGB_COLORS, &mut ppv_bits, None, 0);

    let mut result_hbmp = HBITMAP::default();

    if let Ok(hbmp) = hbmp {
        if !hbmp.0.is_null() && !ppv_bits.is_null() {
            let old_obj = SelectObject(hdc_mem, hbmp);
            let _ = DrawIconEx(hdc_mem, 0, 0, hicon, cx, cy, 0, None, DI_NORMAL);
            SelectObject(hdc_mem, old_obj);

            // Ensure 32-bit PARGB menu bitmap alpha channel is populated
            let pixel_count = (cx * cy) as usize;
            let pixels = std::slice::from_raw_parts_mut(ppv_bits as *mut u32, pixel_count);
            let has_any_alpha = pixels.iter().any(|&p| (p >> 24) > 0);
            if !has_any_alpha {
                for p in pixels.iter_mut() {
                    if *p & 0x00FFFFFF != 0 {
                        *p |= 0xFF000000;
                    }
                }
            }

            result_hbmp = hbmp;
        }
    }

    let _ = DeleteDC(hdc_mem);
    let _ = ReleaseDC(None, hdc_screen);
    let _ = DestroyIcon(hicon);

    result_hbmp
}
