//! A still picture is a few seconds old by the time the model answers.
use crate::frame::{RawPixelFormat, VideoFrame};

const RADIUS: u32 = 24;
/// Differences below this are noise.
const NOISE: u8 = 12;

fn pixels(frame: &VideoFrame) -> Option<(u32, u32, &[[u8; 3]])> {
    match frame {
        VideoFrame::Raw {
            format: RawPixelFormat::Rgb24,
            width,
            height,
            data,
        } => Some((*width, *height, data.as_chunks().0)),
        _ => None,
    }
}

/// Whether what the model aimed at is no longer what is there.
pub(super) fn changed(seen: &VideoFrame, now: &VideoFrame, x: f64, y: f64) -> bool {
    let (Some((width, height, seen)), Some((now_width, now_height, now))) =
        (pixels(seen), pixels(now))
    else {
        return true;
    };
    if (width, height) != (now_width, now_height) {
        return true;
    }
    let span = |at: f64, size: u32| {
        let at = (at.max(0.0) as u32).min(size - 1);
        at.saturating_sub(RADIUS)..(at + RADIUS).min(size)
    };
    let (mut different, mut total) = (0u32, 0u32);
    for row in span(y, height) {
        for column in span(x, width) {
            let at = (row * width + column) as usize;
            total += 1;
            different += u32::from(
                seen[at]
                    .iter()
                    .zip(now[at])
                    .any(|(a, b)| a.abs_diff(b) > NOISE),
            );
        }
    }
    // A blinking caret or a hover tint on the edge is not a different target.
    different * 100 > total * 15
}

#[cfg(test)]
mod tests {
    use super::*;
    use image::{Rgb, RgbImage};

    fn changed(seen: &RgbImage, now: &RgbImage, x: f64, y: f64) -> bool {
        let frame = |image: &RgbImage| VideoFrame::from_rgb_image(image.clone()).unwrap();
        super::changed(&frame(seen), &frame(now), x, y)
    }

    #[test]
    fn a_moved_target_is_noticed_but_noise_and_a_caret_are_not() {
        let mut seen = RgbImage::from_pixel(400, 300, Rgb([255; 3]));
        for y in 100..140 {
            for x in 100..200 {
                seen.put_pixel(x, y, Rgb([239; 3]));
            }
        }
        let mut now = seen.clone();
        for y in 110..130 {
            now.put_pixel(150, y, Rgb([0; 3]));
        }
        for pixel in now.pixels_mut() {
            pixel.0[0] = pixel.0[0].saturating_sub(6);
        }
        assert!(!changed(&seen, &now, 150.0, 120.0));
        let gone = RgbImage::from_pixel(400, 300, Rgb([255; 3]));
        assert!(changed(&seen, &gone, 150.0, 120.0));
        assert!(!changed(&seen, &gone, 350.0, 250.0));
        // Edges and a display of another size.
        assert!(!changed(&seen, &seen, 399.0, 299.0));
        assert!(!changed(&seen, &seen, 5000.0, -3.0));
        assert!(changed(&seen, &RgbImage::new(300, 400), 5.0, 5.0));
    }
}
