//! Icon in the desktop's panel while streaming, with a menu to stop.

#[cfg(target_os = "linux")]
mod linux;
#[cfg(target_os = "linux")]
pub use linux::show;
#[cfg(windows)]
mod windows;
#[cfg(windows)]
pub use windows::show;

/// Width, height, ARGB pixels (big endian).
#[cfg_attr(windows, allow(dead_code))] // until the Windows icon is done
type Pixmap = (i32, i32, Vec<u8>);

/// The usual sign for casting (a screen with radio waves), white on the orange
/// GNOME uses for screen sharing; visible on light and dark panels. Based on
/// `screen-shared-symbolic` from the Adwaita icon theme by the GNOME Project
/// (LGPL-3.0 or CC-BY-SA), <https://www.gnome.org>.
#[cfg_attr(windows, allow(dead_code))]
fn icon(size: i32) -> Pixmap {
    const ORANGE: [u8; 3] = [0xff, 0x78, 0x00];
    const SAMPLES: i32 = 4;
    // Coordinates on a 24x24 grid
    let rounded = |x: f32, y: f32, [l, t, r, b]: [f32; 4], radius: f32| {
        let dx = (l + radius - x).max(x - r + radius).max(0.0);
        let dy = (t + radius - y).max(y - b + radius).max(0.0);
        dx.hypot(dy) <= radius
    };
    let background = |x, y| f32::from(rounded(x, y, [0.0, 0.0, 24.0, 24.0], 5.0));
    // Opacity of the white parts
    let symbol = |x: f32, y: f32| {
        let dot = |cx: f32, cy: f32| (x - cx).hypot(y - cy) <= 1.0;
        // The waves start in the lower left corner, where the frame is open
        let distance = (x - 5.0).hypot(y - 18.0);
        let wave = |radius: f32| {
            let arc = x >= 5.0 && y <= 18.0 && (distance - radius).abs() <= 1.0;
            arc || dot(5.0, 18.0 - radius) || dot(5.0 + radius, 18.0)
        };
        let frame = rounded(x, y, [5.0, 5.0, 20.0, 18.0], 3.0)
            && !rounded(x, y, [7.0, 7.0, 18.0, 16.0], 1.0)
            && (x >= 14.0 || y <= 9.0);
        if frame || dot(6.0, 9.0) || dot(14.0, 17.0) || dot(5.0, 18.0) || wave(3.0) || wave(6.0) {
            1.0
        } else if rounded(x, y, [8.0, 8.0, 17.0, 15.0], 0.5) && distance >= 8.2 {
            0.35
        } else {
            0.0
        }
    };
    let mut pixels = Vec::with_capacity((size * size * 4) as usize);
    for y in 0..size {
        for x in 0..size {
            let at = |p: i32, s: i32| {
                (p as f32 + (s as f32 + 0.5) / SAMPLES as f32) * 24.0 / size as f32
            };
            let average = |part: &dyn Fn(f32, f32) -> f32| {
                let samples = 0..SAMPLES * SAMPLES;
                let sum: f32 = samples
                    .map(|s| part(at(x, s % SAMPLES), at(y, s / SAMPLES)))
                    .sum();
                sum / (SAMPLES * SAMPLES) as f32
            };
            pixels.push((average(&background) * 255.0) as u8);
            let white = average(&symbol);
            pixels.extend(ORANGE.map(|c| c + (white * f32::from(255 - c)) as u8));
        }
    }
    (size, size, pixels)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn icon_is_white_on_orange() {
        let (w, h, pixels) = icon(24);
        assert_eq!(pixels.len() as i32, w * h * 4);
        let at = |x: usize, y: usize| &pixels[(y * 24 + x) * 4..][..4];
        assert_eq!(at(0, 0)[0], 0);
        assert_eq!(at(1, 12), [255, 0xff, 0x78, 0]);
        assert_eq!(at(12, 5), [255; 4]);
    }
}
