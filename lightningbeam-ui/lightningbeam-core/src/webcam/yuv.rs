//! Turning pictures from Android cameras into ones we can use

/// A picture as Android gives it: brightness, and two colours at half the size
pub struct Planes<'a> {
    pub y: &'a [u8],
    pub u: &'a [u8],
    pub v: &'a [u8],
    pub y_stride: usize,
    /// Between rows and between pixels
    pub uv_stride: (usize, usize),
    pub width: usize,
    pub height: usize,
}

/// Convert a picture to RGBA while turning it clockwise. `None` if there's less of it than there should be.
pub fn to_rgba(planes: &Planes, turn: u32) -> Option<(Vec<u8>, usize, usize)> {
    let Planes { y, u, v, y_stride, uv_stride: (uv_stride, uv_step), width, height } = *planes;
    let (last_x, last_y) = (width.checked_sub(1)?, height.checked_sub(1)?);
    let last_uv = last_y / 2 * uv_stride + last_x / 2 * uv_step;
    if y.len() <= last_y * y_stride + last_x || u.len() <= last_uv || v.len() <= last_uv {
        return None;
    }
    let (out_width, out_height) = if turn % 180 == 0 { (width, height) } else { (height, width) };
    let mut rgba = vec![0; out_width * out_height * 4];
    for (out_y, row) in rgba.chunks_exact_mut(out_width * 4).enumerate() {
        for (out_x, pixel) in row.chunks_exact_mut(4).enumerate() {
            let (px, py) = match turn {
                90 => (out_y, last_y - out_x),
                180 => (last_x - out_x, last_y - out_y),
                270 => (last_x - out_y, out_x),
                _ => (out_x, out_y),
            };
            let uv = py / 2 * uv_stride + px / 2 * uv_step;
            // BT.601 with the full range, as in JPEG, in 1/65536ths
            let (l, cb, cr) = ((y[py * y_stride + px] as i32) << 16, u[uv] as i32 - 128, v[uv] as i32 - 128);
            let channel = |value: i32| ((value + 32768) >> 16).clamp(0, 255) as u8;
            pixel.copy_from_slice(&[
                channel(l + 91881 * cr),
                channel(l - 22554 * cb - 46802 * cr),
                channel(l + 116130 * cb),
                255,
            ]);
        }
    }
    Some((rgba, out_width, out_height))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A 4×2 picture, red on the left and blue on the right, whose top left pixel is black
    fn turned(turn: u32) -> (Vec<[u8; 3]>, usize, usize) {
        let planes = Planes {
            // With a byte of padding after the first row
            y: &[0, 76, 29, 29, 99, 76, 76, 29, 29],
            // The colours are interleaved, so each plane has the other's values in between
            u: &[85, 0, 255],
            v: &[255, 0, 107],
            y_stride: 5,
            uv_stride: (4, 2),
            width: 4,
            height: 2,
        };
        let (rgba, width, height) = to_rgba(&planes, turn).unwrap();
        (rgba.chunks(4).map(|p| [p[0], p[1], p[2]]).collect(), width, height)
    }

    #[test]
    fn colours_and_turning() {
        let near = |a: [u8; 3], b: [u8; 3]| a.iter().zip(b).all(|(a, b)| a.abs_diff(b) <= 2);
        let (red, blue) = ([254, 0, 0], [0, 0, 254]);
        // The corners, clockwise from the top left, and where the black pixel ends up
        for (turn, size, corners, dark) in [
            (0, (4, 2), [None, Some(blue), Some(blue), Some(red)], 0),
            (90, (2, 4), [Some(red), None, Some(blue), Some(blue)], 1),
            (180, (4, 2), [Some(blue), Some(red), None, Some(blue)], 7),
            (270, (2, 4), [Some(blue), Some(blue), Some(red), None], 6),
        ] {
            let (pixels, width, height) = turned(turn);
            assert_eq!((width, height), size, "{turn}");
            let last = pixels.len() - 1;
            for (at, corner) in [0, width - 1, last, last + 1 - width].into_iter().zip(corners) {
                match corner {
                    Some(colour) => assert!(near(pixels[at], colour), "{turn} {at} {:?}", pixels[at]),
                    None => assert_eq!(at, dark),
                }
            }
            assert!(pixels[dark][0] < 200, "{turn}");
        }
    }

    #[test]
    fn incomplete_pictures_are_refused() {
        let planes = Planes { y: &[0; 7], u: &[0; 2], v: &[0; 2], y_stride: 4, uv_stride: (2, 1), width: 4, height: 2 };
        assert!(to_rgba(&planes, 0).is_none());
    }
}
