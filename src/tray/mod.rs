//! Icon in the desktop's panel while streaming, with a menu to stop.

#[cfg(target_os = "linux")]
mod linux;
#[cfg(target_os = "linux")]
pub use linux::{hide, show};
#[cfg(windows)]
mod windows;
#[cfg(windows)]
pub use windows::{hide, show};

/// Width, height, ARGB pixels (big endian).
type Pixmap = (i32, i32, Vec<u8>);

/// The logo reduced to what can be seen in a panel: a screen and an arrow,
/// white on orange. The same as `data/uxcast-small.svg`.
fn icon(size: i32) -> Pixmap {
    const SAMPLES: i32 = 4;
    // Coordinates on a 24x24 grid
    let rounded = |x: f32, y: f32, [l, t, r, b]: [f32; 4], radius: f32| {
        let dx = (l + radius - x).max(x - r + radius).max(0.0);
        let dy = (t + radius - y).max(y - b + radius).max(0.0);
        dx.hypot(dy) <= radius
    };
    let pixel = 24.0 / size as f32;
    // Edges of the screen on whole pixels, so that they are sharp
    let whole = |v: f32| (v / pixel).round().max(1.0) * pixel;
    let [l, t, r, b] = [2.0, 4.0, 20.0, 17.5].map(whole);
    let line = whole(2.0);
    let arrow = arrow();
    let background = |x, y| f32::from(rounded(x, y, [0.0, 0.0, 24.0, 24.0], 5.4));
    let symbol = |x: f32, y: f32| {
        let screen = rounded(x, y, [l, t, r, b], 2.8)
            && !rounded(x, y, [l + line, t + line, r - line, b - line], 0.8);
        let distance = distance(&arrow, x, y);
        // With a gap around the arrow
        f32::from(distance <= 0.25 || screen && distance > 1.5)
    };
    let mut pixels = Vec::with_capacity((size * size * 4) as usize);
    for y in 0..size {
        for x in 0..size {
            let at = |p: i32, s: i32| (p as f32 + (s as f32 + 0.5) / SAMPLES as f32) * pixel;
            let average = |part: &dyn Fn(f32, f32) -> f32| {
                let samples = 0..SAMPLES * SAMPLES;
                let sum: f32 = samples
                    .map(|s| part(at(x, s % SAMPLES), at(y, s / SAMPLES)))
                    .sum();
                sum / (SAMPLES * SAMPLES) as f32
            };
            pixels.push((average(&background) * 255.0) as u8);
            let white = average(&symbol);
            let color = orange((x as f32 + 0.5) * pixel, (y as f32 + 0.5) * pixel);
            pixels.extend(color.map(|c| (c + white * (255.0 - c)).round() as u8));
        }
    }
    (size, size, pixels)
}

/// Background: from yellow in the upper left to red in the lower right.
fn orange(x: f32, y: f32) -> [f32; 3] {
    const COLORS: [[f32; 3]; 3] = [
        [255.0, 203.0, 10.0],
        [255.0, 132.0, 15.0],
        [245.0, 58.0, 5.0],
    ];
    let (from, to) = ((2.6, 0.7), (19.9, 24.0));
    let (dx, dy) = (to.0 - from.0, to.1 - from.1);
    let part = ((x - from.0) * dx + (y - from.1) * dy) / (dx * dx + dy * dy);
    let part = part.clamp(0.0, 1.0) * 2.0;
    let i = usize::from(part >= 1.0);
    let part = part - i as f32;
    std::array::from_fn(|c| COLORS[i][c] + part * (COLORS[i + 1][c] - COLORS[i][c]))
}

/// Corners of the arrow, its curves as short lines.
fn arrow() -> Vec<(f32, f32)> {
    let mut points = vec![(18.2, 12.2), (22.2, 16.0), (18.2, 19.8)];
    let curves = [
        [(18.2, 17.6), (15.2, 17.6), (13.3, 18.6), (12.0, 21.2)],
        [(12.0, 21.2), (12.0, 16.8), (14.2, 14.4), (18.2, 14.4)],
    ];
    for [a, b, c, d] in curves {
        points.extend((0..=8).map(|i| {
            let t = i as f32 / 8.0;
            let u = 1.0 - t;
            let at = |a: f32, b: f32, c: f32, d: f32| {
                u * u * u * a + 3.0 * u * u * t * b + 3.0 * u * t * t * c + t * t * t * d
            };
            (at(a.0, b.0, c.0, d.0), at(a.1, b.1, c.1, d.1))
        }));
    }
    points
}

/// Distance of a point from a closed shape; 0 inside.
fn distance(shape: &[(f32, f32)], x: f32, y: f32) -> f32 {
    let mut inside = false;
    let mut nearest = f32::MAX;
    for (i, &(ax, ay)) in shape.iter().enumerate() {
        let (bx, by) = shape[(i + 1) % shape.len()];
        let (dx, dy) = (bx - ax, by - ay);
        if (ay > y) != (by > y) && x < ax + (y - ay) / dy * dx {
            inside = !inside;
        }
        let length = (dx * dx + dy * dy).max(1e-9);
        let along = (((x - ax) * dx + (y - ay) * dy) / length).clamp(0.0, 1.0);
        nearest = nearest.min((x - ax - along * dx).hypot(y - ay - along * dy));
    }
    if inside { 0.0 } else { nearest }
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
        assert_eq!(at(3, 10), [255; 4], "screen");
        assert_eq!(at(19, 16), [255; 4], "arrow");
        let [a, r, g, b] = at(8, 10) else {
            unreachable!()
        };
        assert!(*a == 255 && *r > 250 && (100..200).contains(g) && *b < 20);
    }
}
