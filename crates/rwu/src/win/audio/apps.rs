//! Per-app output devices, as in Settings > Sound > Volume mixer. Windows stores the choice per
//! executable path, so it also applies to later launches of the same app.

use std::{collections::HashMap, ffi::c_void, io::Cursor};

use anyhow::{Context, Result};
use image::{ImageFormat, RgbaImage};
use indexmap::IndexMap;
use time::{OffsetDateTime, format_description::well_known::Rfc3339};
use windows::Win32::{
    Foundation::{FILETIME, S_OK},
    Graphics::Gdi::{
        BITMAP, BITMAPINFO, BITMAPINFOHEADER, DIB_RGB_COLORS, GetDC, GetDIBits, GetObjectW,
        HBITMAP, ReleaseDC,
    },
    Media::Audio::{
        AudioSessionStateActive, AudioSessionStateExpired, EDataFlow, ERole,
        Endpoints::IAudioMeterInformation, IAudioSessionControl2, IAudioSessionManager2, eConsole,
        eMultimedia, eRender,
    },
    Storage::FileSystem::{GetFileVersionInfoSizeW, GetFileVersionInfoW, VerQueryValueW},
    System::{
        Com::CLSCTX_ALL,
        Threading::{
            GetProcessTimes, OpenProcess, PROCESS_NAME_WIN32, PROCESS_QUERY_LIMITED_INFORMATION,
            QueryFullProcessImageNameW,
        },
        WinRT::RoGetActivationFactory,
    },
    UI::{
        Shell::SHDefExtractIconW,
        WindowsAndMessaging::{GetIconInfo, HICON, ICONINFO},
    },
};
use windows_core::{HRESULT, HSTRING, IUnknown, Interface, Owned, PWSTR, h, interface};

use super::{active_devices, device_id, enumerator, vtable_slot};
use crate::types::AppSession;

const ICON_SIZE: u32 = 64;

struct App {
    process_ids: Vec<u32>,
    session: AppSession,
}

pub fn list() -> Result<Vec<AppSession>> {
    let config = PolicyConfig::open()?;
    Ok(collect()?
        .into_values()
        .map(|app| AppSession {
            pinned_endpoint_id: config.endpoint(app.process_ids[0]),
            ..app.session
        })
        .collect())
}

pub fn set_endpoint(path: &str, endpoint_id: Option<&str>) -> Result<()> {
    let apps = collect()?;
    let app = apps
        .get(&path.to_lowercase())
        .with_context(|| format!("App is not playing audio: {path}"))?;
    let config = PolicyConfig::open()?;
    for &process_id in &app.process_ids {
        for role in [eMultimedia, eConsole] {
            config.set_endpoint(process_id, role, endpoint_id)?;
        }
    }
    Ok(())
}

/// Apps with an audio session on an active render endpoint, by lowercased path.
fn collect() -> Result<IndexMap<String, App>> {
    let mut apps = IndexMap::<String, App>::new();
    let mut processes = HashMap::new();
    for device in active_devices(&enumerator()?, eRender)? {
        let endpoint_id = device_id(&device)?;
        let sessions = unsafe {
            device
                .Activate::<IAudioSessionManager2>(CLSCTX_ALL, None)?
                .GetSessionEnumerator()?
        };
        for index in 0..unsafe { sessions.GetCount()? } {
            let session: IAudioSessionControl2 = unsafe { sessions.GetSession(index)? }.cast()?;
            let state = unsafe { session.GetState()? };
            if unsafe { session.IsSystemSoundsSession() } == S_OK
                || state == AudioSessionStateExpired
            {
                continue;
            }
            let process_id = unsafe { session.GetProcessId()? };
            let Some((path, started_at)) = processes
                .entry(process_id)
                .or_insert_with(|| process_info(process_id))
                .clone()
            else {
                continue;
            };

            let app = apps.entry(path.to_lowercase()).or_insert_with(|| App {
                process_ids: Vec::new(),
                session: AppSession {
                    name: display_name(&path),
                    path,
                    started_at: None,
                    pinned_endpoint_id: None,
                    active_endpoint_ids: Vec::new(),
                    peak: 0.0,
                },
            });
            if !app.process_ids.contains(&process_id) {
                app.process_ids.push(process_id);
            }
            let info = &mut app.session;
            info.started_at = match (info.started_at.take(), started_at) {
                (Some(a), Some(b)) => Some(a.min(b)),
                (a, b) => a.or(b),
            };
            if state == AudioSessionStateActive {
                if !info.active_endpoint_ids.contains(&endpoint_id) {
                    info.active_endpoint_ids.push(endpoint_id.clone());
                }
                let meter: IAudioMeterInformation = session.cast()?;
                info.peak = info.peak.max(unsafe { meter.GetPeakValue()? });
            }
        }
    }
    Ok(apps)
}

/// Path and start time; `None` for processes this one may not inspect.
fn process_info(process_id: u32) -> Option<(String, Option<String>)> {
    unsafe {
        let process =
            Owned::new(OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, process_id).ok()?);
        let mut path = [0u16; 1024];
        let mut length = path.len() as u32;
        QueryFullProcessImageNameW(
            *process,
            PROCESS_NAME_WIN32,
            PWSTR(path.as_mut_ptr()),
            &mut length,
        )
        .ok()?;

        let [mut created, mut exited, mut kernel, mut user] = [FILETIME::default(); 4];
        let started_at =
            GetProcessTimes(*process, &mut created, &mut exited, &mut kernel, &mut user)
                .ok()
                .and_then(|()| iso_time(created));
        Some((
            String::from_utf16_lossy(&path[..length as usize]),
            started_at,
        ))
    }
}

fn iso_time(time: FILETIME) -> Option<String> {
    const UNIX_EPOCH_TICKS: i128 = 116_444_736_000_000_000;
    let ticks = i128::from(time.dwHighDateTime) << 32 | i128::from(time.dwLowDateTime);
    OffsetDateTime::from_unix_timestamp_nanos((ticks - UNIX_EPOCH_TICKS) * 100)
        .ok()?
        .format(&Rfc3339)
        .ok()
}

/// The name in the executable's version information, or else its file name.
fn display_name(path: &str) -> String {
    version_name(path).unwrap_or_else(|| {
        std::path::Path::new(path)
            .file_stem()
            .unwrap_or_default()
            .to_string_lossy()
            .into_owned()
    })
}

fn version_name(path: &str) -> Option<String> {
    let path = HSTRING::from(path);
    let mut block;
    unsafe {
        let size = GetFileVersionInfoSizeW(&path, None);
        block = vec![0u8; size as usize];
        GetFileVersionInfoW(&path, None, size, block.as_mut_ptr().cast()).ok()?;
    }
    let query = |key: &str| unsafe {
        let mut value = std::ptr::null_mut();
        let mut length = 0;
        VerQueryValueW(
            block.as_ptr().cast(),
            &HSTRING::from(key),
            &mut value,
            &mut length,
        )
        .as_bool()
        .then_some((value.cast::<u16>().cast_const(), length as usize))
        .filter(|(value, length)| !value.is_null() && *length > 0)
    };

    let mut languages = vec!["040904B0".into(), "040904E4".into(), "04090000".into()];
    if let Some((value, _)) = query(r"\VarFileInfo\Translation") {
        let (language, codepage) = unsafe { (value.read(), value.add(1).read()) };
        languages.insert(0, format!("{language:04X}{codepage:04X}"));
    }
    ["FileDescription", "ProductName"].iter().find_map(|key| {
        languages.iter().find_map(|language| {
            let (value, length) = query(&format!(r"\StringFileInfo\{language}\{key}"))?;
            let text =
                String::from_utf16_lossy(unsafe { std::slice::from_raw_parts(value, length) });
            let text = text.split('\0').next()?.trim();
            (!text.is_empty()).then(|| text.to_owned())
        })
    })
}

// ---- Icons ----

pub fn icon_png(path: &str) -> Result<Option<Vec<u8>>> {
    let mut icon = HICON::default();
    let found =
        unsafe { SHDefExtractIconW(&HSTRING::from(path), 0, 0, Some(&mut icon), None, ICON_SIZE) };
    if found != S_OK || icon.is_invalid() {
        return Ok(None);
    }
    let icon = unsafe { Owned::new(icon) };

    let mut info = ICONINFO::default();
    unsafe { GetIconInfo(*icon, &mut info)? };
    let (mask, color) = unsafe { (Owned::new(info.hbmMask), Owned::new(info.hbmColor)) };
    if color.is_invalid() {
        return Ok(None);
    }
    let (width, height, mut pixels) = bitmap_pixels(*color)?;
    if pixels.iter().all(|[_, _, _, alpha]| *alpha == 0) {
        // An icon without an alpha channel is opaque where its mask is black.
        let (_, _, mask) = bitmap_pixels(*mask)?;
        for (pixel, mask) in pixels.iter_mut().zip(&mask) {
            pixel[3] = if mask[0] == 0 { 255 } else { 0 };
        }
    }
    for pixel in &mut pixels {
        pixel.swap(0, 2);
    }

    let image =
        RgbaImage::from_raw(width, height, pixels.into_flattened()).context("Invalid icon size")?;
    let mut png = Cursor::new(Vec::new());
    image.write_to(&mut png, ImageFormat::Png)?;
    Ok(Some(png.into_inner()))
}

/// Width, height and top-down BGRA pixels.
fn bitmap_pixels(bitmap: HBITMAP) -> Result<(u32, u32, Vec<[u8; 4]>)> {
    let mut size = BITMAP::default();
    let read = unsafe {
        GetObjectW(
            bitmap.into(),
            size_of::<BITMAP>() as i32,
            Some((&raw mut size).cast()),
        )
    };
    anyhow::ensure!(read != 0, "Could not read the icon size");
    let mut pixels = vec![[0u8; 4]; size.bmWidth as usize * size.bmHeight as usize];
    let mut info = BITMAPINFO {
        bmiHeader: BITMAPINFOHEADER {
            biSize: size_of::<BITMAPINFOHEADER>() as u32,
            biWidth: size.bmWidth,
            biHeight: -size.bmHeight,
            biPlanes: 1,
            biBitCount: 32,
            ..Default::default()
        },
        ..Default::default()
    };
    let lines = unsafe {
        let screen = GetDC(None);
        let lines = GetDIBits(
            screen,
            bitmap,
            0,
            size.bmHeight as u32,
            Some(pixels.as_mut_ptr().cast()),
            &mut info,
            DIB_RGB_COLORS,
        );
        ReleaseDC(None, screen);
        lines
    };
    anyhow::ensure!(lines == size.bmHeight, "Could not read the icon pixels");
    Ok((size.bmWidth as u32, size.bmHeight as u32, pixels))
}

// ---- Routing ----

/// Undocumented WinRT factory behind the per-app device picker of the Settings app. The vtable
/// slots below are only valid for this interface GUID (Windows 10 21H2 and later).
#[interface("ab3d4648-e242-459f-b02f-541c70306324")]
unsafe trait IAudioPolicyConfigFactory: IUnknown {}

const SET_SLOT: usize = 25;
const GET_SLOT: usize = 26;

struct PolicyConfig(IAudioPolicyConfigFactory);

impl PolicyConfig {
    fn open() -> Result<Self> {
        unsafe { RoGetActivationFactory(h!("Windows.Media.Internal.AudioPolicyConfig")) }
            .map(Self)
            .context("Could not open the Windows per-app audio settings")
    }

    fn set_endpoint(&self, process_id: u32, role: ERole, endpoint_id: Option<&str>) -> Result<()> {
        type Set =
            unsafe extern "system" fn(*mut c_void, u32, EDataFlow, ERole, *mut c_void) -> HRESULT;
        // An empty HSTRING is a null pointer, which clears the pin.
        let device = HSTRING::from(endpoint_id.map(device_path).unwrap_or_default());
        unsafe {
            let set: Set = std::mem::transmute(vtable_slot(&self.0, SET_SLOT));
            set(
                self.0.as_raw(),
                process_id,
                eRender,
                role,
                std::mem::transmute_copy(&device),
            )
            .ok()?;
        }
        Ok(())
    }

    /// `None` when the app follows the default device.
    fn endpoint(&self, process_id: u32) -> Option<String> {
        type Get =
            unsafe extern "system" fn(*mut c_void, u32, EDataFlow, ERole, *mut HSTRING) -> HRESULT;
        let mut device = HSTRING::new();
        let result = unsafe {
            let get: Get = std::mem::transmute(vtable_slot(&self.0, GET_SLOT));
            get(
                self.0.as_raw(),
                process_id,
                eRender,
                eMultimedia,
                &mut device,
            )
        };
        (result == S_OK)
            .then(|| endpoint_id(&device.to_string_lossy()))
            .flatten()
    }
}

fn device_path(endpoint_id: &str) -> String {
    format!(r"\\?\SWD#MMDEVAPI#{endpoint_id}#{{e6327cad-dcec-4949-ae8a-991e976a79d2}}")
}

fn endpoint_id(device_path: &str) -> Option<String> {
    device_path.split('#').nth(2).map(str::to_owned)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn device_paths_round_trip() {
        let id = "{0.0.0.00000000}.{a35c60ba-fc37-4f49-8a14-3e63e1a3a2ea}";
        assert_eq!(endpoint_id(&device_path(id)).as_deref(), Some(id));
        assert_eq!(endpoint_id(""), None);
    }

    #[test]
    fn formats_start_times() {
        let time = |ticks: u64| FILETIME {
            dwLowDateTime: ticks as u32,
            dwHighDateTime: (ticks >> 32) as u32,
        };
        assert_eq!(
            iso_time(time(116_444_736_000_000_000 + 15_000_000)).as_deref(),
            Some("1970-01-01T00:00:01.5Z")
        );
        assert_eq!(
            iso_time(time(116_444_736_000_000_000 + 12_345_678)).as_deref(),
            Some("1970-01-01T00:00:01.2345678Z")
        );
    }

    #[test]
    fn reads_names_from_version_information() {
        assert_eq!(display_name(r"C:\Windows\explorer.exe"), "Windows Explorer");
        assert_eq!(display_name(r"C:\nowhere\My App.exe"), "My App");
    }

    #[test]
    fn reads_icons_and_skips_files_without_one() {
        let icon = icon_png(r"C:\Windows\explorer.exe").unwrap().unwrap();
        assert_eq!(image::load_from_memory(&icon).unwrap().width(), ICON_SIZE);
        assert_eq!(icon_png(r"C:\Windows\win.ini").unwrap(), None);
    }
}
