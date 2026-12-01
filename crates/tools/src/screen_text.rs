//! Reading a captured frame's text for a screen question: the frame is encoded
//! in memory and recognised by the sandboxed Tesseract of [`crate::ocr`],
//! which never writes the image to disk. Nothing here keeps the frame or its
//! text.

use std::{
    cell::RefCell,
    time::{Duration, Instant},
};

use agent_core::{
    inference::{ErrorCode, InferenceError, Result},
    screen,
    vision::{ScreenReader, VisionFrame},
};
use zeroize::Zeroizing;

use crate::ocr::{OcrError, OcrErrorKind, Tesseract};

/// The language measured for screen questions.
const LANGUAGE: &str = "eng";
/// Longest wait for one frame. The sandbox bounds CPU time, not waiting.
const DEADLINE: Duration = Duration::from_secs(30);

/// The installed English recogniser.
pub struct ScreenOcr {
    tesseract: Tesseract,
}

impl ScreenOcr {
    pub fn new(tesseract: Tesseract) -> Self {
        Self { tesseract }
    }
}

/// Space for the PNG of an image of this size, even one that does not
/// compress, so its buffer never grows and leaves an unwiped copy.
fn room(width: u32, height: u32) -> usize {
    let pixels = width as usize * height as usize * 4;
    // A filter byte per row, deflate's block headers and the PNG chunks.
    pixels + pixels / 128 + 2 * height as usize + 4096
}

/// The frame as an RGBA PNG in memory.
fn encode(frame: &VisionFrame) -> Result<Zeroizing<Vec<u8>>> {
    let failed =
        || InferenceError::new(ErrorCode::InvalidConfig, "The frame could not be encoded.");
    let (width, height) = (frame.width(), frame.height());
    let image = screen::Frame::from_raw(
        frame.pixels(),
        width,
        height,
        frame.stride() as usize,
        0,
        frame.format().layout(),
    )
    .map_err(|_| failed())?;
    let rgba = image.rgba();
    drop(image);
    let mut out = Zeroizing::new(Vec::with_capacity(room(width, height)));
    {
        let mut encoder = png::Encoder::new(&mut *out, width, height);
        encoder.set_color(png::ColorType::Rgba);
        encoder.set_depth(png::BitDepth::Eight);
        let mut writer = encoder.write_header().map_err(|_| failed())?;
        writer
            .write_image_data(rgba.as_slice())
            .map_err(|_| failed())?;
        writer.finish().map_err(|_| failed())?;
    }
    Ok(out)
}

fn refused(error: OcrError) -> InferenceError {
    let code = match error.kind {
        OcrErrorKind::Cancelled => ErrorCode::Cancelled,
        OcrErrorKind::Unavailable => ErrorCode::UnsupportedCapability,
        OcrErrorKind::Limit => ErrorCode::MemoryLimit,
        OcrErrorKind::Invalid | OcrErrorKind::Language => ErrorCode::InvalidConfig,
    };
    InferenceError::new(code, error.message)
}

impl ScreenReader for ScreenOcr {
    fn engine(&self) -> &str {
        self.tesseract.engine()
    }

    fn read(
        &mut self,
        frame: &VisionFrame,
        check: &dyn Fn() -> Result<()>,
    ) -> Result<Zeroizing<String>> {
        check()?;
        let png = encode(frame)?;
        let started = Instant::now();
        // The caller's own reason for stopping is what it gets back.
        let stopped = RefCell::new(None);
        let outcome = self.tesseract.recognize(&png, &[LANGUAGE.to_owned()], &|| {
            let go_on = check().and_then(|()| {
                (started.elapsed() < DEADLINE).then_some(()).ok_or_else(|| {
                    InferenceError::new(
                        ErrorCode::TimedOut,
                        "Reading the screen's text took too long.",
                    )
                })
            });
            go_on.map_err(|error| {
                *stopped.borrow_mut() = Some(error);
                OcrError::cancelled()
            })
        });
        if let Some(error) = stopped.into_inner() {
            return Err(error);
        }
        outcome
            .map(|output| Zeroizing::new(output.text))
            .map_err(refused)
    }
}

#[cfg(test)]
mod tests {
    use std::{
        cell::Cell,
        time::{Duration, Instant},
    };

    use agent_core::{
        inference::{ErrorCode, InferenceError},
        vision::VisionPixels,
    };

    use super::*;

    /// A frame as a capture delivers it: BGRx with padded rows.
    fn captured(width: u32, height: u32, rgb: &[u8]) -> VisionFrame {
        let stride = width * 4 + 12;
        let mut pixels = Zeroizing::new(vec![0xaa; (stride * height) as usize]);
        for (row, line) in rgb.chunks_exact(width as usize * 3).enumerate() {
            for (column, pixel) in line.as_chunks::<3>().0.iter().enumerate() {
                let at = row * stride as usize + column * 4;
                pixels[at..at + 3].copy_from_slice(&[pixel[2], pixel[1], pixel[0]]);
            }
        }
        VisionFrame::new(width, height, stride, VisionPixels::Bgrx, pixels).unwrap()
    }

    fn decode(png: &[u8]) -> (u32, u32, png::ColorType, Vec<u8>) {
        let mut reader = png::Decoder::new(std::io::Cursor::new(png))
            .read_info()
            .expect("a PNG");
        let mut pixels = vec![0; reader.output_buffer_size().expect("size")];
        let info = reader.next_frame(&mut pixels).expect("pixels");
        pixels.truncate(info.buffer_size());
        (info.width, info.height, info.color_type, pixels)
    }

    fn fixture() -> VisionFrame {
        let (width, height, color, rgb) =
            decode(include_bytes!("../tests/fixtures/ocr-latin-eng-14.png"));
        assert_eq!(color, png::ColorType::Rgb);
        captured(width, height, &rgb)
    }

    #[test]
    fn the_frame_is_encoded_with_its_own_pixels_and_no_row_padding() {
        let rgb = [10, 20, 30, 40, 50, 60, 70, 80, 90, 100, 110, 120];
        let png = encode(&captured(2, 2, &rgb)).unwrap();
        let (width, height, color, pixels) = decode(&png);
        assert_eq!((width, height, color), (2, 2, png::ColorType::Rgba));
        let expected: Vec<u8> = rgb
            .as_chunks::<3>()
            .0
            .iter()
            .flat_map(|p| [p[0], p[1], p[2], 255])
            .collect();
        assert_eq!(pixels, expected);
        // Noise does not compress; the buffer still never has to grow.
        let mut state = 1_u32;
        let noise: Vec<u8> = (0..320 * 200 * 3)
            .map(|_| {
                state = state.wrapping_mul(1_103_515_245).wrapping_add(12_345);
                (state >> 16) as u8
            })
            .collect();
        let png = encode(&captured(320, 200, &noise)).unwrap();
        assert!(png.len() <= room(320, 200), "{}", png.len());
    }

    #[test]
    #[ignore = "uses the system Tesseract (English) with Bubblewrap isolation"]
    fn a_captured_frame_is_read_in_the_sandbox() {
        let mut ocr = ScreenOcr::new(Tesseract::discover().expect("Tesseract"));
        assert!(ocr.engine().starts_with("tesseract "));
        let text = ocr.read(&fixture(), &|| Ok(())).unwrap();
        assert!(
            text.contains("Notifications") && text.contains("closing"),
            "{}",
            text.as_str()
        );
    }

    #[test]
    #[ignore = "uses the system Tesseract (English) with Bubblewrap isolation"]
    fn stopping_returns_the_callers_error_and_stops_tesseract() {
        let mut ocr = ScreenOcr::new(Tesseract::discover().expect("Tesseract"));
        // A large frame of noise keeps Tesseract busy for a while.
        let mut state = 1_u32;
        let noise: Vec<u8> = (0..1920 * 1080 * 3)
            .map(|_| {
                state = state.wrapping_mul(1_103_515_245).wrapping_add(12_345);
                (state >> 16) as u8
            })
            .collect();
        let frame = captured(1920, 1080, &noise);
        for after in [0, 100] {
            let asked = Cell::new(None::<Instant>);
            let started = Instant::now();
            let result = ocr.read(&frame, &|| {
                if started.elapsed() < Duration::from_millis(after) {
                    return Ok(());
                }
                asked.set(asked.get().or_else(|| Some(Instant::now())));
                Err(InferenceError::new(
                    ErrorCode::Cancelled,
                    "the session ended",
                ))
            });
            let error = result.expect_err("stopped");
            assert_eq!(error.code, ErrorCode::Cancelled);
            assert_eq!(error.message, "the session ended");
            let stopped = asked.get().expect("checked").elapsed();
            assert!(stopped < Duration::from_millis(500), "{after}: {stopped:?}");
        }
    }
}
