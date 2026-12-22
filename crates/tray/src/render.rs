//! Draws the strip: from what it shows to pixels, with no window involved.

use std::ptr::null_mut;

use windows::{
    Win32::{
        Graphics::{Gdi::*, GdiPlus::*},
        UI::WindowsAndMessaging::{
            CreateIconFromResourceEx, DI_NORMAL, DrawIconEx, HICON, LR_DEFAULTCOLOR,
        },
    },
    core::{PCWSTR, w},
};

use crate::{
    popup::View,
    status::{Device, State},
};

const EARBUDS: &str = "\u{f4c0}";
const MICROPHONE: &str = "\u{e720}";
const CHARGING: &str = "\u{e945}";
const ICON: &[u8] = include_bytes!("../assets/tray-icon.ico");

/// What a click on a part of the strip opens (`None`: a status, which takes
/// no clicks) and how wide that part is.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Section {
    pub view: Option<View>,
    pub width: i32,
}

/// The drawn strip: a premultiplied BGRA bitmap and its parts, left to right.
pub struct Strip {
    pub bitmap: HBITMAP,
    pub width: i32,
    pub height: i32,
    pub sections: Vec<Section>,
    #[cfg(test)]
    bits: *const u8,
}

impl Drop for Strip {
    fn drop(&mut self) {
        let _ = unsafe { DeleteObject(self.bitmap.into()) };
    }
}

struct Font {
    font: *mut GpFont,
    height: f32,
}

/// The fonts and the icon for one display scale.
/// ponytail: never freed, a new one is made only when the taskbar's DPI changes.
pub struct Renderer {
    pub dpi: u32,
    scale: f32,
    measure: *mut GpGraphics,
    format: *mut GpStringFormat,
    text: Font,
    small: Font,
    glyphs: Font,
    small_glyphs: Font,
    icon: HICON,
}

impl Renderer {
    pub fn new(dpi: u32) -> Self {
        let scale = dpi as f32 / 96.0;
        unsafe {
            let mut token = 0;
            let input = GdiplusStartupInput {
                GdiplusVersion: 1,
                ..Default::default()
            };
            check(GdiplusStartup(&mut token, &input, null_mut()));
            let mut measure = null_mut();
            check(GdipCreateFromHDC(CreateCompatibleDC(None), &mut measure));
            let mut generic = null_mut();
            check(GdipStringFormatGetGenericTypographic(&mut generic));
            let mut format = null_mut();
            check(GdipCloneStringFormat(generic, &mut format));
            check(GdipSetStringFormatLineAlign(format, StringAlignmentCenter));
            check(GdipSetStringFormatFlags(format, StringFormatFlagsNoWrap.0));
            let font = |family: PCWSTR, size: f32| {
                let (mut loaded, mut font, mut height) = (null_mut(), null_mut(), 0.0);
                check(GdipCreateFontFamilyFromName(
                    family,
                    null_mut(),
                    &mut loaded,
                ));
                check(GdipCreateFont(
                    loaded,
                    size * scale,
                    FontStyleRegular.0,
                    UnitPixel,
                    &mut font,
                ));
                check(GdipGetFontHeight(font, measure, &mut height));
                Font {
                    font,
                    height: height.ceil(),
                }
            };
            Self {
                dpi,
                scale,
                measure,
                format,
                text: font(w!("Segoe UI"), 12.0),
                small: font(w!("Segoe UI"), 11.0),
                glyphs: font(w!("Segoe Fluent Icons"), 14.0),
                small_glyphs: font(w!("Segoe Fluent Icons"), 11.0),
                icon: load_icon((20.0 * scale) as i32),
            }
        }
    }

    fn width(&self, text: &str, font: &Font) -> i32 {
        if text.is_empty() {
            return 0;
        }
        let text: Vec<u16> = text.encode_utf16().collect();
        let (layout, mut bounds) = (RectF::default(), RectF::default());
        unsafe {
            check(GdipMeasureString(
                self.measure,
                PCWSTR(text.as_ptr()),
                text.len() as i32,
                font.font,
                &layout,
                self.format,
                &mut bounds,
                null_mut(),
                null_mut(),
            ));
        }
        bounds.Width.ceil() as i32
    }

    /// Draws `state` for a taskbar `height` pixels high.
    pub fn draw(&self, state: &State, height: i32, hovered: Option<usize>, pressed: bool) -> Strip {
        let px = |points: f32| (points * self.scale) as i32;
        let (padding, gap, icon) = (px(10.0), px(6.0), px(20.0));
        let audio_width = self
            .width(&state.mode, &self.text)
            .max(self.width(&state.mic, &self.small));
        let devices: Vec<_> = [(MICROPHONE, &state.lav_mic), (EARBUDS, &state.earbuds)]
            .into_iter()
            .filter_map(|(glyph, device)| Some((glyph, device.as_ref()?)))
            .map(|(glyph, device)| {
                let text = label(device);
                let glyph_width = self.width(glyph, &self.glyphs);
                let text_width = self.width(&text, &self.text);
                let charge = if device.charging {
                    self.width(CHARGING, &self.small_glyphs)
                } else {
                    0
                };
                let width = padding * 2 + glyph_width + gap + text_width + charge;
                (glyph, text, glyph_width, text_width, device.charging, width)
            })
            .collect();

        // The strip grows leftward from the tray, so what comes and goes is on
        // the left and the rest keeps its position.
        let mut sections: Vec<_> = devices
            .iter()
            .map(|device| Section {
                view: None,
                width: device.5,
            })
            .collect();
        if audio_width > 0 {
            sections.push(Section {
                view: Some(View::Audio),
                width: padding * 2 + audio_width,
            });
        }
        sections.push(Section {
            view: Some(View::Home),
            width: padding * 2 + icon,
        });

        let width = sections.iter().map(|section| section.width).sum();
        let mut bits = null_mut();
        unsafe {
            let info = BITMAPINFO {
                bmiHeader: BITMAPINFOHEADER {
                    biSize: size_of::<BITMAPINFOHEADER>() as u32,
                    biWidth: width,
                    biHeight: -height,
                    biPlanes: 1,
                    biBitCount: 32,
                    ..Default::default()
                },
                ..Default::default()
            };
            let bitmap = CreateDIBSection(None, &info, DIB_RGB_COLORS, &mut bits, None, 0)
                .expect("could not make the strip's bitmap");
            // Layered windows let clicks through where alpha is 0, so the
            // background never is.
            std::slice::from_raw_parts_mut(bits.cast::<u32>(), (width * height) as usize)
                .fill(0x0100_0000);

            let (mut image, mut graphics) = (null_mut(), null_mut());
            check(GdipCreateBitmapFromScan0(
                width,
                height,
                width * 4,
                PIXEL_FORMAT_32BPP_PARGB,
                Some(bits.cast()),
                &mut image,
            ));
            check(GdipGetImageGraphicsContext(image.cast(), &mut graphics));
            check(GdipSetSmoothingMode(graphics, SmoothingModeAntiAlias));
            check(GdipSetTextRenderingHint(
                graphics,
                TextRenderingHintAntiAliasGridFit,
            ));

            if let Some(section) = hovered.and_then(|index| sections.get(index)) {
                let left = sections[..hovered.unwrap()]
                    .iter()
                    .map(|section| section.width)
                    .sum();
                let color = match (state.light_theme, pressed) {
                    (true, false) => 0x1400_0000,
                    (true, true) => 0x2c00_0000,
                    (false, false) => 0x18ff_ffff,
                    (false, true) => 0x38ff_ffff,
                };
                let inset = px(4.0);
                fill_rounded(
                    graphics,
                    color,
                    left,
                    inset,
                    section.width - 1,
                    height - inset * 2 - 1,
                    px(4.0),
                );
            }

            let foreground: u32 = if state.light_theme {
                0xff00_0000
            } else {
                0xffff_ffff
            };
            let dim = foreground & 0x00ff_ffff | 170 << 24;
            let text = |text: &str, font: &Font, color, x: i32, y: f32, height: f32| {
                self.text(graphics, text, font, color, x, y, height);
            };
            let full = height as f32;
            let mut x = padding;
            for (glyph, label, glyph_width, text_width, charging, width) in &devices {
                text(glyph, &self.glyphs, foreground, x, 0.0, full);
                let after = x + glyph_width + gap;
                text(label, &self.text, foreground, after, 0.0, full);
                if *charging {
                    text(
                        CHARGING,
                        &self.small_glyphs,
                        foreground,
                        after + text_width,
                        0.0,
                        full,
                    );
                }
                x += width;
            }
            if audio_width > 0 {
                let (middle, line) = (full / 2.0, self.text.height);
                text(&state.mode, &self.text, foreground, x, middle - line, line);
                text(&state.mic, &self.small, dim, x, middle, self.small.height);
                x += padding * 2 + audio_width;
            }
            GdipDeleteGraphics(graphics);
            GdipDisposeImage(image.cast());

            let dc = CreateCompatibleDC(None);
            let previous = SelectObject(dc, bitmap.into());
            let _ = DrawIconEx(
                dc,
                x,
                (height - icon) / 2,
                self.icon,
                icon,
                icon,
                0,
                None,
                DI_NORMAL,
            );
            SelectObject(dc, previous);
            let _ = DeleteDC(dc);

            Strip {
                bitmap,
                width,
                height,
                sections,
                #[cfg(test)]
                bits: bits.cast(),
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn text(
        &self,
        graphics: *mut GpGraphics,
        text: &str,
        font: &Font,
        color: u32,
        x: i32,
        y: f32,
        height: f32,
    ) {
        let text: Vec<u16> = text.encode_utf16().collect();
        let layout = RectF {
            X: x as f32,
            Y: y,
            Width: 10_000.0,
            Height: height,
        };
        let mut brush = null_mut();
        unsafe {
            check(GdipCreateSolidFill(color, &mut brush));
            check(GdipDrawString(
                graphics,
                PCWSTR(text.as_ptr()),
                text.len() as i32,
                font.font,
                &layout,
                self.format,
                brush.cast(),
            ));
            GdipDeleteBrush(brush.cast());
        }
    }
}

const PIXEL_FORMAT_32BPP_PARGB: i32 = 0x000e_200b;

fn check(status: Status) {
    assert_eq!(status, Ok, "GDI+ failed");
}

fn label(device: &Device) -> String {
    match (device.note, device.percent) {
        (Some(note), _) => note.into(),
        (None, Some(percent)) => format!("{percent}%"),
        (None, None) => "?".into(),
    }
}

unsafe fn fill_rounded(
    graphics: *mut GpGraphics,
    color: u32,
    x: i32,
    y: i32,
    width: i32,
    height: i32,
    radius: i32,
) {
    let size = radius * 2;
    let (right, bottom) = (x + width - size, y + height - size);
    let (mut path, mut brush) = (null_mut(), null_mut());
    unsafe {
        check(GdipCreatePath(FillModeAlternate, &mut path));
        for (x, y, start) in [
            (x, y, 180.0),
            (right, y, 270.0),
            (right, bottom, 0.0),
            (x, bottom, 90.0),
        ] {
            check(GdipAddPathArcI(path, x, y, size, size, start, 90.0));
        }
        check(GdipClosePathFigure(path));
        check(GdipCreateSolidFill(color, &mut brush));
        check(GdipFillPath(graphics, brush.cast(), path));
        GdipDeleteBrush(brush.cast());
        GdipDeletePath(path);
    }
}

/// The smallest image of the `.ico` that is at least `size` pixels wide.
fn load_icon(size: i32) -> HICON {
    let number = |at: usize| u32::from_le_bytes(ICON[at..at + 4].try_into().unwrap()) as usize;
    let count = ICON[4] as usize;
    // Entries of 16 bytes: the width (0: 256) comes first, the image's
    // length and offset last.
    let width = |entry: usize| ICON[entry].wrapping_sub(1) as i32 + 1;
    let entries = (0..count).map(|index| 6 + index * 16);
    let entry = entries
        .clone()
        .filter(|&entry| width(entry) >= size)
        .min_by_key(|&entry| width(entry))
        .or_else(|| entries.max_by_key(|&entry| width(entry)))
        .unwrap();
    let image = &ICON[number(entry + 12)..][..number(entry + 8)];
    unsafe { CreateIconFromResourceEx(image, true, 0x0003_0000, size, size, LR_DEFAULTCOLOR) }
        .expect("could not load the icon")
}

/// Saves `bitmap` as a PNG.
#[cfg(test)]
pub fn save_png(bitmap: HBITMAP, path: &std::path::Path) {
    use windows::core::{GUID, HSTRING};
    let encoder = GUID::from_u128(0x557cf406_1a04_11d3_9a73_0000f81ef32e);
    let mut image = null_mut();
    unsafe {
        check(GdipCreateBitmapFromHBITMAP(
            bitmap,
            HPALETTE::default(),
            &mut image,
        ));
        check(GdipSaveImageToFile(
            image.cast(),
            &HSTRING::from(path),
            &encoder,
            std::ptr::null(),
        ));
        GdipDisposeImage(image.cast());
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn state(light_theme: bool) -> State {
        State {
            mode: "Desk Speakers".into(),
            mic: "Headset".into(),
            light_theme,
            earbuds: Some(Device {
                percent: Some(80),
                ..Default::default()
            }),
            lav_mic: Some(Device {
                percent: Some(50),
                charging: true,
                note: None,
            }),
        }
    }

    fn pixel(strip: &Strip, x: i32, y: i32) -> [u8; 4] {
        let at = ((y * strip.width + x) * 4) as usize;
        let bits = unsafe {
            std::slice::from_raw_parts(strip.bits, (strip.width * strip.height * 4) as usize)
        };
        bits[at..at + 4].try_into().unwrap()
    }

    fn ink(strip: &Strip, from: i32, width: i32) -> usize {
        (0..strip.height)
            .flat_map(|y| (from..from + width).map(move |x| (x, y)))
            .filter(|&(x, y)| pixel(strip, x, y)[3] > 100)
            .count()
    }

    #[test]
    fn draws_every_section_and_nothing_is_click_through() {
        let strip = Renderer::new(96).draw(&state(false), 48, None, false);
        assert_eq!(
            strip
                .sections
                .iter()
                .map(|section| section.view)
                .collect::<Vec<_>>(),
            [None, None, Some(View::Audio), Some(View::Home)]
        );
        assert_eq!(strip.sections[3].width, 40);
        let mut left = 0;
        for section in &strip.sections {
            assert!(
                ink(&strip, left, section.width) > 20,
                "{section:?} is empty"
            );
            left += section.width;
        }
        assert_eq!(left, strip.width);
        for y in 0..strip.height {
            assert!((0..strip.width).all(|x| pixel(&strip, x, y)[3] > 0));
        }
    }

    #[test]
    fn leaves_out_what_is_unknown_and_marks_the_hovered_section() {
        let renderer = Renderer::new(144);
        let plain = renderer.draw(&State::default(), 72, None, false);
        assert_eq!(
            plain.sections,
            [Section {
                view: Some(View::Home),
                width: 60
            }]
        );
        assert_eq!(pixel(&plain, 5, 36), [0, 0, 0, 1]);
        let hovered = renderer.draw(&State::default(), 72, Some(0), false);
        assert!(pixel(&hovered, 5, 36)[3] > 20);
        let pressed = renderer.draw(&State::default(), 72, Some(0), true);
        assert!(pixel(&pressed, 5, 36)[3] > pixel(&hovered, 5, 36)[3]);
    }

    #[test]
    fn labels_a_device() {
        let device = |percent, note| {
            label(&Device {
                percent,
                note,
                charging: false,
            })
        };
        assert_eq!(device(Some(42), None), "42%");
        assert_eq!(device(None, None), "?");
        assert_eq!(device(None, Some("DJI app open")), "DJI app open");
    }

    /// `STRIP_PNG=<dir> cargo test -p rwu-tray strip_png -- --ignored`
    #[test]
    #[ignore = "writes PNGs to look at"]
    fn strip_png() {
        let dir = std::path::PathBuf::from(std::env::var_os("STRIP_PNG").unwrap());
        for (theme, light, background) in [("dark", false, 0x00202020), ("light", true, 0x00ededed)]
        {
            for (dpi, height) in [(96, 48), (144, 72)] {
                let strip = Renderer::new(dpi).draw(&state(light), height, Some(2), false);
                unsafe {
                    let screen = GetDC(None);
                    let (from, to) = (CreateCompatibleDC(None), CreateCompatibleDC(None));
                    let taskbar = CreateCompatibleBitmap(screen, strip.width, height);
                    SelectObject(from, strip.bitmap.into());
                    SelectObject(to, taskbar.into());
                    let brush = CreateSolidBrush(windows::Win32::Foundation::COLORREF(background));
                    let area = windows::Win32::Foundation::RECT {
                        right: strip.width,
                        bottom: height,
                        ..Default::default()
                    };
                    FillRect(to, &area, brush);
                    let blend = BLENDFUNCTION {
                        SourceConstantAlpha: 255,
                        AlphaFormat: AC_SRC_ALPHA as u8,
                        ..Default::default()
                    };
                    let _ = AlphaBlend(
                        to,
                        0,
                        0,
                        strip.width,
                        height,
                        from,
                        0,
                        0,
                        strip.width,
                        height,
                        blend,
                    );
                    let _ = DeleteDC(to);
                    save_png(taskbar, &dir.join(format!("strip-{theme}-{dpi}.png")));
                }
            }
        }
    }
}
