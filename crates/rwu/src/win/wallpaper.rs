//! Monitors and wallpapers through `IDesktopWallpaper`, and the cropped images it shows.
//! Everything here blocks, so call it from a blocking thread.

use std::{
    collections::HashMap,
    path::{Path, PathBuf},
    time::UNIX_EPOCH,
};

use anyhow::{Context, Result, ensure};
use image::{
    DynamicImage, ImageDecoder, ImageFormat, ImageReader, RgbImage,
    imageops::{self, FilterType},
};
use serde::Serialize;
use sha2::{Digest, Sha256};
use windows::{
    Win32::{
        Devices::Display::{
            DISPLAYCONFIG_DEVICE_INFO_GET_TARGET_NAME, DISPLAYCONFIG_DEVICE_INFO_HEADER,
            DISPLAYCONFIG_TARGET_DEVICE_NAME, DisplayConfigGetDeviceInfo,
            GetDisplayConfigBufferSizes, QDC_ONLY_ACTIVE_PATHS, QueryDisplayConfig,
        },
        System::Com::{
            CLSCTX_ALL, COINIT_APARTMENTTHREADED, CoCreateInstance, CoInitializeEx, CoTaskMemFree,
            CoUninitialize,
        },
        UI::Shell::{DWPOS_FILL, DesktopWallpaper, IDesktopWallpaper},
    },
    core::{HSTRING, PWSTR},
};

use crate::wallpaper::{Assignment, CropRect};

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct MonitorInfo {
    /// Device path, the id that `IDesktopWallpaper` takes.
    pub id: String,
    pub x: i32,
    pub y: i32,
    pub width: i32,
    pub height: i32,
    /// EDID friendly name. Identical panels share one.
    pub name: String,
    pub connector: &'static str,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Applied {
    pub monitor_id: String,
    pub path: PathBuf,
    pub reused: bool,
    pub width: u32,
    pub height: u32,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Failed {
    pub monitor_id: String,
    pub error: String,
}

pub fn list_monitors() -> Result<Vec<MonitorInfo>> {
    let _com = ComApartment::enter();
    let desktop = desktop_wallpaper()?;
    // Empty when the display query failed; then every monitor the shell knows is listed.
    let active = active_targets();
    let mut monitors = Vec::new();
    for index in 0..unsafe { desktop.GetMonitorDevicePathCount() }? {
        let id = take_string(unsafe { desktop.GetMonitorDevicePathAt(index) }?);
        let target = active.get(&id.to_lowercase());
        if id.is_empty() || (!active.is_empty() && target.is_none()) {
            continue;
        }
        // The shell keeps reporting device paths of monitors that are no longer attached.
        let Ok(rect) = (unsafe { desktop.GetMonitorRECT(&HSTRING::from(&id)) }) else {
            continue;
        };
        monitors.push(MonitorInfo {
            id,
            x: rect.left,
            y: rect.top,
            width: rect.right - rect.left,
            height: rect.bottom - rect.top,
            name: target
                .map(|target| target.0.clone())
                .filter(|name| !name.is_empty())
                .unwrap_or_else(|| "Display".into()),
            connector: target.map_or("unknown", |target| target.1),
        });
    }
    Ok(monitors)
}

/// Crops each library image to its monitor and sets it. One monitor failing does not stop the rest.
pub fn apply(
    library_dir: &Path,
    cache_dir: &Path,
    assignments: &[Assignment],
) -> Result<(Vec<Applied>, Vec<Failed>)> {
    let _com = ComApartment::enter();
    let desktop = desktop_wallpaper()?;
    let mut applied = Vec::new();
    let mut failed = Vec::new();
    for assignment in assignments {
        let set = || -> Result<Applied> {
            let id = HSTRING::from(&assignment.monitor_id);
            let rect = unsafe { desktop.GetMonitorRECT(&id) }?;
            let width = u32::try_from(rect.right - rect.left).unwrap_or(0);
            let height = u32::try_from(rect.bottom - rect.top).unwrap_or(0);
            let source = library_dir.join(&assignment.file);
            let (path, reused) = render_crop(&source, assignment.crop, (width, height), cache_dir)?;
            unsafe { desktop.SetWallpaper(&id, &HSTRING::from(path.as_path())) }?;
            Ok(Applied {
                monitor_id: assignment.monitor_id.clone(),
                path,
                reused,
                width,
                height,
            })
        };
        match set() {
            Ok(result) => applied.push(result),
            Err(error) => failed.push(Failed {
                monitor_id: assignment.monitor_id.clone(),
                error: format!("{error:#}"),
            }),
        }
    }
    // Every image already has its monitor's size; Fill keeps it sane when a resolution changes.
    if !applied.is_empty() {
        unsafe { desktop.SetPosition(DWPOS_FILL) }?;
    }
    Ok((applied, failed))
}

/// Writes the crop, scaled to `target`, to the cache and returns its path and whether it was
/// already there. Windows caches wallpapers per path, so the name covers everything that changes
/// the picture.
fn render_crop(
    source: &Path,
    crop: CropRect,
    target: (u32, u32),
    cache_dir: &Path,
) -> Result<(PathBuf, bool)> {
    ensure!(
        target.0 > 0 && target.1 > 0,
        "Monitor reported an empty rect"
    );
    let meta = std::fs::metadata(source)
        .with_context(|| format!("Source image not found: {}", source.display()))?;
    let key = format!(
        "{}|{}|{}|{},{},{},{}|{}x{}",
        source.display().to_string().to_lowercase(),
        meta.modified()?.duration_since(UNIX_EPOCH)?.as_nanos(),
        meta.len(),
        crop.x,
        crop.y,
        crop.width,
        crop.height,
        target.0,
        target.1
    );
    let hash: String = Sha256::digest(key)[..12]
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect();
    let path = cache_dir.join(format!("{hash}.png"));
    if path.exists() {
        return Ok((path, true));
    }

    let mut decoder = ImageReader::open(source)?
        .with_guessed_format()?
        .into_decoder()?;
    // Browsers measure crops on the upright image.
    let orientation = decoder.orientation()?;
    let mut image = DynamicImage::from_decoder(decoder)?;
    image.apply_orientation(orientation);
    let x = crop.x.min(image.width() - 1);
    let y = crop.y.min(image.height() - 1);
    let width = crop.width.clamp(1, image.width() - x);
    let height = crop.height.clamp(1, image.height() - y);
    let cropped = on_black(image.crop_imm(x, y, width, height));
    let resized = imageops::resize(&cropped, target.0, target.1, FilterType::CatmullRom);

    // Moved into place whole, because a truncated file would be reused forever.
    std::fs::create_dir_all(cache_dir)?;
    let temp = path.with_extension("tmp");
    resized.save_with_format(&temp, ImageFormat::Png)?;
    std::fs::rename(&temp, &path)?;
    Ok((path, false))
}

fn on_black(image: DynamicImage) -> RgbImage {
    if !image.color().has_alpha() {
        return image.into_rgb8();
    }
    let mut image = image.into_rgba8();
    for pixel in image.pixels_mut() {
        let alpha = u16::from(pixel[3]);
        for channel in 0..3 {
            pixel[channel] = (u16::from(pixel[channel]) * alpha / 255) as u8;
        }
    }
    DynamicImage::from(image).into_rgb8()
}

/// COM on the current thread for as long as this lives.
struct ComApartment(bool);

impl ComApartment {
    fn enter() -> Self {
        // Fails when the thread already has another kind of apartment, which works too.
        Self(unsafe { CoInitializeEx(None, COINIT_APARTMENTTHREADED) }.is_ok())
    }
}

impl Drop for ComApartment {
    fn drop(&mut self) {
        if self.0 {
            unsafe { CoUninitialize() };
        }
    }
}

fn desktop_wallpaper() -> Result<IDesktopWallpaper> {
    unsafe { CoCreateInstance(&DesktopWallpaper, None, CLSCTX_ALL) }
        .context("DesktopWallpaper COM class is unavailable")
}

fn take_string(value: PWSTR) -> String {
    if value.is_null() {
        return String::new();
    }
    unsafe {
        let text = String::from_utf16_lossy(value.as_wide());
        CoTaskMemFree(Some(value.0 as _));
        text
    }
}

/// Lowercased device path to friendly name and connector of the displays in use.
/// `IDesktopWallpaper` knows neither, and also reports monitors that are only remembered.
fn active_targets() -> HashMap<String, (String, &'static str)> {
    let mut targets = HashMap::new();
    let (mut path_count, mut mode_count) = (0, 0);
    let mut paths;
    unsafe {
        if GetDisplayConfigBufferSizes(QDC_ONLY_ACTIVE_PATHS, &mut path_count, &mut mode_count).0
            != 0
        {
            return targets;
        }
        paths = vec![std::mem::zeroed(); path_count as usize];
        let mut modes = vec![std::mem::zeroed(); mode_count as usize];
        if QueryDisplayConfig(
            QDC_ONLY_ACTIVE_PATHS,
            &mut path_count,
            paths.as_mut_ptr(),
            &mut mode_count,
            modes.as_mut_ptr(),
            None,
        )
        .0 != 0
        {
            return targets;
        }
    }
    paths.truncate(path_count as usize);
    for path in paths {
        let mut request = DISPLAYCONFIG_TARGET_DEVICE_NAME {
            header: DISPLAYCONFIG_DEVICE_INFO_HEADER {
                r#type: DISPLAYCONFIG_DEVICE_INFO_GET_TARGET_NAME,
                size: size_of::<DISPLAYCONFIG_TARGET_DEVICE_NAME>() as u32,
                adapterId: path.targetInfo.adapterId,
                id: path.targetInfo.id,
            },
            ..Default::default()
        };
        // The whole struct is passed through a pointer to its first field.
        if unsafe { DisplayConfigGetDeviceInfo((&raw mut request).cast()) } != 0 {
            continue;
        }
        let device_path = from_wide(&request.monitorDevicePath);
        if !device_path.is_empty() {
            targets.insert(
                device_path.to_lowercase(),
                (
                    from_wide(&request.monitorFriendlyDeviceName).trim().into(),
                    connector(request.outputTechnology.0),
                ),
            );
        }
    }
    targets
}

fn from_wide(text: &[u16]) -> String {
    let end = text.iter().position(|&c| c == 0).unwrap_or(text.len());
    String::from_utf16_lossy(&text[..end])
}

fn connector(technology: i32) -> &'static str {
    match technology {
        0 => "VGA",
        1 => "S-Video",
        2 => "Composite",
        3 => "Component",
        4 => "DVI",
        5 => "HDMI",
        6 => "LVDS",
        8 => "D-Jpn",
        9 => "SDI",
        10 | 11 => "DisplayPort",
        12 | 13 => "UDI",
        15 | i32::MIN => "Internal",
        _ => "unknown",
    }
}

#[cfg(test)]
mod tests {
    use image::{ExtendedColorType, ImageEncoder, Rgb, Rgba, RgbaImage, codecs::jpeg::JpegEncoder};

    use super::*;

    const RED: Rgb<u8> = Rgb([255, 0, 0]);
    const BLUE: Rgb<u8> = Rgb([0, 0, 255]);

    fn crop(x: u32, y: u32, width: u32, height: u32) -> CropRect {
        CropRect {
            x,
            y,
            width,
            height,
        }
    }

    /// Left half red, right half blue.
    fn halves(width: u32, height: u32) -> RgbImage {
        RgbImage::from_fn(width, height, |x, _| if x < width / 2 { RED } else { BLUE })
    }

    fn close(pixel: &Rgb<u8>, expected: Rgb<u8>) -> bool {
        (0..3).all(|i| pixel[i].abs_diff(expected[i]) < 12)
    }

    #[test]
    fn lists_the_monitors_of_this_pc() {
        let monitors = list_monitors().unwrap();
        println!("{}", serde_json::to_string(&monitors).unwrap());
        assert!(!monitors.is_empty());
        for monitor in &monitors {
            assert!(monitor.id.starts_with(r"\\?\DISPLAY#"), "{monitor:?}");
            assert!(monitor.width > 0 && monitor.height > 0, "{monitor:?}");
        }
        assert!(monitors.iter().any(|m| m.x == 0 && m.y == 0));
    }

    #[test]
    fn crops_scales_and_reuses_until_something_changes() {
        let dir = tempfile::tempdir().unwrap();
        let source = dir.path().join("a.png");
        let cache = dir.path().join("cache");
        halves(200, 100).save(&source).unwrap();

        let (path, reused) =
            render_crop(&source, crop(100, 0, 100, 100), (50, 40), &cache).unwrap();
        assert!(!reused);
        let image = image::open(&path).unwrap().into_rgb8();
        assert_eq!(image.dimensions(), (50, 40));
        assert!(image.pixels().all(|pixel| *pixel == BLUE));

        let again = render_crop(&source, crop(100, 0, 100, 100), (50, 40), &cache).unwrap();
        assert_eq!(again, (path.clone(), true));
        let moved = render_crop(&source, crop(99, 0, 100, 100), (50, 40), &cache).unwrap();
        assert!(!moved.1 && moved.0 != path);
        assert_eq!(std::fs::read_dir(&cache).unwrap().count(), 2);
    }

    #[test]
    fn clamps_a_crop_to_the_image() {
        let dir = tempfile::tempdir().unwrap();
        let source = dir.path().join("a.png");
        halves(20, 10).save(&source).unwrap();
        let (path, _) = render_crop(&source, crop(900, 5, 900, 900), (8, 8), dir.path()).unwrap();
        let image = image::open(path).unwrap().into_rgb8();
        assert!(image.pixels().all(|pixel| *pixel == BLUE));
    }

    #[test]
    fn turns_photos_upright_before_cropping() {
        let dir = tempfile::tempdir().unwrap();
        let source = dir.path().join("a.jpg");
        // Big-endian TIFF header with one entry: orientation (0x0112) 6, rotate 90 clockwise.
        let exif = b"MM\0\x2a\0\0\0\x08\0\x01\x01\x12\0\x03\0\0\0\x01\0\x06\0\0\0\0\0\0";
        let mut encoder =
            JpegEncoder::new_with_quality(std::fs::File::create(&source).unwrap(), 95);
        encoder.set_exif_metadata(exif.to_vec()).unwrap();
        encoder
            .write_image(&halves(64, 32), 64, 32, ExtendedColorType::Rgb8)
            .unwrap();

        // Upright it is 32x64 with red on top.
        let (path, _) = render_crop(&source, crop(0, 0, 32, 64), (32, 64), dir.path()).unwrap();
        let image = image::open(path).unwrap().into_rgb8();
        assert!(close(image.get_pixel(16, 4), RED));
        assert!(close(image.get_pixel(16, 60), BLUE));
    }

    #[test]
    fn puts_transparency_on_black() {
        let dir = tempfile::tempdir().unwrap();
        let source = dir.path().join("a.png");
        RgbaImage::from_pixel(8, 8, Rgba([200, 100, 0, 128]))
            .save(&source)
            .unwrap();
        let (path, _) = render_crop(&source, crop(0, 0, 8, 8), (4, 4), dir.path()).unwrap();
        let image = image::open(path).unwrap().into_rgb8();
        assert_eq!(*image.get_pixel(1, 1), Rgb([100, 50, 0]));
    }

    #[test]
    fn reports_a_missing_monitor_without_touching_the_desktop() {
        let dir = tempfile::tempdir().unwrap();
        let assignment = Assignment {
            monitor_id: "not-a-monitor".into(),
            file: "a.png".into(),
            crop: crop(0, 0, 1, 1),
        };
        let (applied, failed) = apply(dir.path(), dir.path(), &[assignment]).unwrap();
        assert!(applied.is_empty());
        assert_eq!(failed[0].monitor_id, "not-a-monitor");
    }
}
