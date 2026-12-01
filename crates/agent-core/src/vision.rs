//! Version 1 local vision contracts: one question about one frame, answered
//! by an isolated helper process, and the messages that cross its private
//! socket. A question has two phases: the helper takes the picture in first
//! and gets the text that follows it afterwards, so that the host can prepare
//! that text meanwhile. Nothing here keeps a pixel or a word after it is
//! dropped.

use std::io::{self, Read, Write};

use serde::{Deserialize, Serialize, de::DeserializeOwned};
use zeroize::Zeroizing;

use crate::{
    capability::{Capability, CapabilityId, SCREEN_VISION},
    classification::{Classified, Labels, MODEL_OUTPUT, SCREEN_IMAGE, SCREEN_TEXT, SYSTEM_TEXT},
    inference::Result,
    screen::{self, FrameError},
};

/// Longest side, in pixels, of a screen frame as the vision model sees it.
///
/// Provisional. Stage 06-C1 required the smallest size up to 1024 that answers
/// 80% of text lookups on dense 1920x1080 screens, and none did: 0 of 8 at
/// 512, 1 of 8 at 768, 2 of 8 at 1024. This is the fastest of those and reads
/// large dialog text. The owner decides; see
/// docs/stage-06-c1-screen-vision.md.
pub const VISION_LONGEST_SIDE: u32 = 512;
/// Most tokens in one typed answer about the screen, as measured in 06-C1b.
pub const VISION_ANSWER_TOKENS: u32 = 64;

/// Largest prompt for one job: the instruction, at most 4 KiB of screen text
/// and a 2 KiB question.
pub const MAX_VISION_PROMPT_BYTES: usize = 8 * 1024;
/// Largest text, and most lines, in one token count.
pub const MAX_VISION_COUNT_BYTES: usize = 64 * 1024;
pub const MAX_VISION_COUNT_LINES: usize = 1024;
/// Largest answer accepted from the helper.
pub const MAX_VISION_ANSWER_BYTES: usize = 8 * 1024;
/// Most tokens one answer may be asked for.
pub const MAX_VISION_ANSWER_TOKENS: u32 = 512;
/// Bounds of the longest side of the image given to the model.
pub const MIN_VISION_LONGEST_SIDE: u32 = 64;
pub const MAX_VISION_LONGEST_SIDE: u32 = 1024;

/// Byte order of an uncompressed frame handed to the helper.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum VisionPixels {
    Rgb,
    Bgrx,
}

impl VisionPixels {
    pub fn layout(self) -> screen::PixelFormat {
        match self {
            Self::Rgb => screen::PixelFormat::Rgb,
            Self::Bgrx => screen::PixelFormat::Bgrx,
        }
    }
}

/// One uncompressed frame in native memory, wiped when dropped. It has no
/// serialization: it is never written to disk, logged or sent to a webview.
pub struct VisionFrame {
    width: u32,
    height: u32,
    stride: u32,
    format: VisionPixels,
    pixels: Zeroizing<Vec<u8>>,
}

impl VisionFrame {
    /// `stride` is the distance between rows in bytes. The buffer must hold
    /// every row and no more than `stride * height` bytes.
    pub fn new(
        width: u32,
        height: u32,
        stride: u32,
        format: VisionPixels,
        pixels: Zeroizing<Vec<u8>>,
    ) -> std::result::Result<Self, FrameError> {
        check_layout(width, height, stride, format, pixels.len())?;
        Ok(Self {
            width,
            height,
            stride,
            format,
            pixels,
        })
    }

    pub fn width(&self) -> u32 {
        self.width
    }

    pub fn height(&self) -> u32 {
        self.height
    }

    pub fn stride(&self) -> u32 {
        self.stride
    }

    pub fn format(&self) -> VisionPixels {
        self.format
    }

    pub fn pixels(&self) -> &[u8] {
        &self.pixels
    }

    /// A second copy in native memory, wiped like the first.
    pub fn duplicate(&self) -> Self {
        Self {
            width: self.width,
            height: self.height,
            stride: self.stride,
            format: self.format,
            pixels: self.pixels.clone(),
        }
    }

    /// Whether two frames have the same shape and the same bytes.
    pub fn same_picture(&self, other: &Self) -> bool {
        self.width == other.width
            && self.height == other.height
            && self.stride == other.stride
            && self.format == other.format
            && *self.pixels == *other.pixels
    }
}

impl std::fmt::Debug for VisionFrame {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            formatter,
            "VisionFrame({}x{} {:?})",
            self.width, self.height, self.format
        )
    }
}

/// Whether a buffer of `length` bytes is exactly one frame of this shape.
pub fn check_layout(
    width: u32,
    height: u32,
    stride: u32,
    format: VisionPixels,
    length: usize,
) -> std::result::Result<(), FrameError> {
    let side = 1..=screen::MAX_DIMENSION;
    // The helper converts every frame to four bytes a pixel.
    if !side.contains(&width)
        || !side.contains(&height)
        || u64::from(width) * u64::from(height) * 4 > screen::MAX_FRAME_BYTES as u64
    {
        return Err(FrameError::Size);
    }
    let row = u64::from(width) * format.layout().bytes_per_pixel() as u64;
    let (stride, length) = (u64::from(stride), length as u64);
    let rows = u64::from(height);
    if length > screen::MAX_FRAME_BYTES as u64 {
        return Err(FrameError::Size);
    }
    if stride < row || length < stride * (rows - 1) + row || length > stride * rows {
        return Err(FrameError::Layout);
    }
    Ok(())
}

/// Content-free measurements of one job.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct VisionReport {
    /// The image given to the model, after downscaling.
    pub sent_width: u32,
    pub sent_height: u32,
    pub image_tokens: u32,
    /// Every prompt position, image tokens included.
    pub prompt_tokens: u32,
    pub output_tokens: u32,
    /// The answer stopped at the token limit, not at the model's end.
    pub truncated: bool,
    /// Zero when the model was already loaded.
    pub load_ms: u64,
    /// Filling the chat template.
    pub template_ms: u64,
    /// Preparing and encoding the picture, up to where the text after it
    /// begins.
    pub image_ms: u64,
    /// Waiting for the text after the picture, once the picture was taken in.
    pub wait_ms: u64,
    /// Tokenizing that text.
    pub suffix_ms: u64,
    /// Evaluating it.
    pub prompt_ms: u64,
    /// Both from the moment the helper holds the frame.
    pub first_token_ms: u64,
    pub total_ms: u64,
}

/// The first phase of a question: the picture.
pub struct VisionRequest<'a> {
    pub frame: &'a VisionFrame,
    pub max_tokens: u32,
    /// Longest side of the image given to the model.
    pub longest_side: u32,
}

/// The model's own token count of each line of a text, in order, every line
/// with its line break. The text is read as data: it cannot become a special
/// token.
pub type CountLines<'a> = dyn FnMut(&str) -> Result<Vec<u32>> + 'a;

/// Writes the second phase of a question, the text that follows the picture,
/// counting lines with the model's tokenizer as it needs to.
pub type Compose<'a> = dyn FnMut(&mut CountLines<'_>) -> Result<Zeroizing<String>> + 'a;

/// A host-supplied local text recogniser for one screen frame. It runs on a
/// thread of its own while the model takes the picture in.
pub trait ScreenReader: Send {
    /// Identity of the recogniser, recorded in receipts.
    fn engine(&self) -> &str;

    /// The text on the frame in reading order, empty when there is none.
    /// `check` is polled while recognising; its error stops the work promptly
    /// and is returned.
    fn read(
        &mut self,
        frame: &VisionFrame,
        check: &dyn Fn() -> Result<()>,
    ) -> Result<Zeroizing<String>>;
}

/// A host-supplied local vision model.
pub trait VisionRuntime {
    /// Identity of the model files this runtime holds.
    fn model_id(&self) -> &str;

    /// Answer one question about one frame, passing text on as it is
    /// produced. The model is given the picture first. `compose` is then
    /// called once, on this thread, for the text that follows it, which is
    /// read as data; the model keeps working on the picture while the caller
    /// prepares that text on other threads. `check` is polled while waiting;
    /// its error stops the job promptly and is returned, as are errors from
    /// `compose` and `on_text`.
    fn observe(
        &mut self,
        request: &VisionRequest<'_>,
        compose: &mut Compose<'_>,
        check: &mut dyn FnMut() -> Result<()>,
        on_text: &mut dyn FnMut(&str) -> Result<()>,
    ) -> Result<VisionReport>;
}

/// A vision model a host keeps ready while the user allows screen watching.
/// Dropping it releases the model.
pub trait WatchedVision: VisionRuntime {
    /// Load the model now rather than on the first question. `check` is
    /// polled while loading; its error stops the load and is returned.
    fn load(&mut self, check: &mut dyn FnMut() -> Result<()>) -> Result<()>;

    /// Keep a loaded model from retiring while no question is asked. False
    /// when it is no longer loaded.
    fn keep_loaded(&mut self) -> bool;
}

/// A question the user asked about one frame of their screen.
pub struct ScreenQuestion {
    pub frame: VisionFrame,
    /// With the classes of how it was asked.
    pub question: Classified<Zeroizing<String>>,
}

/// Text a model read from the screen, still classified as screen content.
pub type ScreenText = Classified<Zeroizing<String>>;

/// Answering a [`ScreenQuestion`] on this device.
pub struct ScreenVision;

impl Capability for ScreenVision {
    const ID: CapabilityId = SCREEN_VISION;
    type Input = ScreenQuestion;
    type Output = ScreenText;
    type Delta = ScreenText;
}

/// Whether the helper accepts a prompt. Line breaks are its only control
/// characters.
pub fn prompt_usable(prompt: &str) -> bool {
    !prompt.is_empty()
        && prompt.len() <= MAX_VISION_PROMPT_BYTES
        && !prompt.chars().any(|c| c.is_control() && c != '\n')
}

/// Whether the helper accepts a text to count: every line ends in a line
/// break.
pub fn count_usable(lines: &str) -> bool {
    lines.ends_with('\n')
        && lines.len() <= MAX_VISION_COUNT_BYTES
        && lines.split_inclusive('\n').count() <= MAX_VISION_COUNT_LINES
}

/// Classes of everything one screen question processes: the frame, the text
/// recognised on it, the question with its own classes, and the built-in
/// instruction.
pub fn screen_input_labels(question: &Labels) -> Labels {
    let mut labels = question.clone();
    labels.insert(SCREEN_IMAGE);
    labels.insert(SCREEN_TEXT);
    labels.insert(SYSTEM_TEXT);
    labels
}

/// What the model says about a screen is text read from it. It keeps every
/// input class: reading does not declassify.
pub fn screen_answer_labels(inputs: &Labels) -> Labels {
    let mut labels = Labels::derived([inputs.clone()], SCREEN_TEXT);
    labels.insert(MODEL_OUTPUT);
    labels
}

/// Framing on the helper's private socket: two little-endian lengths, a JSON
/// message and a raw body (pixels or UTF-8 text).
pub mod wire {
    use super::*;
    use zeroize::Zeroize;

    /// Largest JSON message: the longest usable prompt with every byte
    /// escaped to two, and the other fields.
    pub const MAX_MESSAGE: usize = 2 * MAX_VISION_PROMPT_BYTES + 1024;
    const PREFIX: usize = 8;

    #[derive(Serialize, Deserialize)]
    #[serde(tag = "type", rename_all = "snake_case", deny_unknown_fields)]
    pub enum Request {
        /// Paths name files the host already opened for the helper.
        Load {
            model: String,
            projector: String,
            threads: u32,
        },
        /// Opens a job: the first phase. The body is the frame.
        Observe {
            job: u64,
            width: u32,
            height: u32,
            stride: u32,
            format: VisionPixels,
            max_tokens: u32,
            longest_side: u32,
        },
        /// Within the open job. The body is the UTF-8 lines to count, each
        /// ending in a line break.
        Count {
            job: u64,
        },
        /// The second phase of the open job: the text after the picture.
        Ask {
            job: u64,
            prompt: String,
        },
        Cancel {
            job: u64,
        },
        Unload,
        Shutdown,
    }

    #[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
    #[serde(rename_all = "snake_case")]
    pub enum Failure {
        Load,
        Request,
        Cancelled,
        ContextLimit,
        Inference,
        /// The text after the picture did not arrive in time. The job is over
        /// and the helper is ready for the next one.
        Abandoned,
    }

    #[derive(Debug, PartialEq, Serialize, Deserialize)]
    #[serde(tag = "type", rename_all = "snake_case", deny_unknown_fields)]
    pub enum Reply {
        Loaded,
        /// The picture of this job is taken in.
        Prepared {
            job: u64,
        },
        /// The body is one little-endian `u32` for each line.
        Counted {
            job: u64,
        },
        /// The body is the next piece of the answer.
        Text {
            job: u64,
        },
        Done {
            job: u64,
            report: VisionReport,
        },
        Failed {
            failure: Failure,
        },
        Unloaded,
    }

    /// Everything before the body, so a body can be sent without copying it.
    pub fn head(message: &impl Serialize, body: usize) -> io::Result<Zeroizing<Vec<u8>>> {
        let message = Zeroizing::new(serde_json::to_vec(message)?);
        let body = u32::try_from(body).map_err(|_| io::ErrorKind::InvalidInput)?;
        if message.len() > MAX_MESSAGE {
            return Err(io::ErrorKind::InvalidInput.into());
        }
        let mut head = Zeroizing::new(Vec::with_capacity(PREFIX + message.len()));
        head.extend_from_slice(&(message.len() as u32).to_le_bytes());
        head.extend_from_slice(&body.to_le_bytes());
        head.extend_from_slice(&message);
        Ok(head)
    }

    pub fn write(out: &mut impl Write, message: &impl Serialize, body: &[u8]) -> io::Result<()> {
        out.write_all(&head(message, body.len())?)?;
        out.write_all(body)?;
        out.flush()
    }

    fn lengths(prefix: &[u8], max_body: usize) -> io::Result<(usize, usize)> {
        let length = |at: usize| {
            u32::from_le_bytes(prefix[at..at + 4].try_into().expect("four bytes")) as usize
        };
        let (message, body) = (length(0), length(4));
        if message == 0 || message > MAX_MESSAGE || body > max_body {
            return Err(io::ErrorKind::InvalidData.into());
        }
        Ok((message, body))
    }

    fn parse<M: DeserializeOwned>(message: &[u8]) -> io::Result<M> {
        serde_json::from_slice(message).map_err(|_| io::ErrorKind::InvalidData.into())
    }

    /// Read one frame, blocking. `None` is a clean end of the stream.
    pub fn read<M: DeserializeOwned>(
        input: &mut impl Read,
        max_body: usize,
    ) -> io::Result<Option<(M, Zeroizing<Vec<u8>>)>> {
        let mut prefix = [0; PREFIX];
        loop {
            match input.read(&mut prefix[..1]) {
                Ok(0) => return Ok(None),
                Ok(_) => break,
                Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
                Err(error) => return Err(error),
            }
        }
        input.read_exact(&mut prefix[1..])?;
        let (message, body) = lengths(&prefix, max_body)?;
        let mut bytes = Zeroizing::new(vec![0; message]);
        input.read_exact(&mut bytes)?;
        let message = parse(&bytes)?;
        let mut bytes = Zeroizing::new(vec![0; body]);
        input.read_exact(&mut bytes)?;
        Ok(Some((message, bytes)))
    }

    /// Assembles frames from a nonblocking stream. Its buffer never grows, so
    /// no unwiped copy of a reply is left behind by reallocation.
    pub struct Decoder {
        buffer: Zeroizing<Vec<u8>>,
        max_body: usize,
    }

    impl Decoder {
        pub fn new(max_body: usize) -> Self {
            Self {
                buffer: Zeroizing::new(Vec::with_capacity(PREFIX + MAX_MESSAGE + max_body)),
                max_body,
            }
        }

        /// How many more bytes may be pushed before a frame is taken out.
        pub fn room(&self) -> usize {
            self.buffer.capacity() - self.buffer.len()
        }

        /// At most [`Self::room`] bytes.
        pub fn push(&mut self, bytes: &[u8]) {
            assert!(bytes.len() <= self.room(), "decoder overflow");
            self.buffer.extend_from_slice(bytes);
        }

        /// The next complete frame, if one has arrived.
        pub fn take<M: DeserializeOwned>(&mut self) -> io::Result<Option<(M, Zeroizing<Vec<u8>>)>> {
            let Some(prefix) = self.buffer.get(..PREFIX) else {
                return Ok(None);
            };
            let (message, body) = lengths(prefix, self.max_body)?;
            let end = PREFIX + message + body;
            if self.buffer.len() < end {
                return Ok(None);
            }
            let parsed = parse(&self.buffer[PREFIX..PREFIX + message])?;
            let body = Zeroizing::new(self.buffer[PREFIX + message..end].to_vec());
            let rest = self.buffer.len() - end;
            self.buffer.copy_within(end.., 0);
            self.buffer[rest..].zeroize();
            self.buffer.truncate(rest);
            Ok(Some((parsed, body)))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::wire::{Decoder, Reply, Request};
    use super::*;
    use crate::classification::{AUDIO_MIC, USER_INPUT};

    fn frame(
        width: u32,
        height: u32,
        stride: u32,
        format: VisionPixels,
        length: usize,
    ) -> std::result::Result<VisionFrame, FrameError> {
        VisionFrame::new(
            width,
            height,
            stride,
            format,
            Zeroizing::new(vec![7; length]),
        )
    }

    #[test]
    fn a_duplicate_is_the_same_picture_until_a_byte_or_the_shape_differs() {
        use VisionPixels::{Bgrx, Rgb};
        let first = frame(3, 2, 16, Bgrx, 32).unwrap();
        let copy = first.duplicate();
        assert!(first.same_picture(&copy));
        assert_ne!(first.pixels().as_ptr(), copy.pixels().as_ptr());
        let mut pixels = Zeroizing::new(vec![7; 32]);
        pixels[5] = 8;
        let changed = VisionFrame::new(3, 2, 16, Bgrx, pixels).unwrap();
        assert!(!first.same_picture(&changed));
        for other in [
            frame(2, 2, 16, Bgrx, 32),
            frame(3, 2, 16, Bgrx, 28),
            frame(3, 2, 12, Rgb, 32 - 8),
        ] {
            assert!(!first.same_picture(&other.unwrap()));
        }
    }

    #[test]
    fn frames_must_describe_exactly_their_buffer() {
        use VisionPixels::{Bgrx, Rgb};
        // Padding after every row, with or without it after the last one.
        for length in [28, 32] {
            assert!(frame(3, 2, 16, Bgrx, length).is_ok(), "{length}");
        }
        assert!(frame(3, 2, 9, Rgb, 18).is_ok());
        assert_eq!(frame(0, 2, 16, Bgrx, 32).unwrap_err(), FrameError::Size);
        assert_eq!(frame(3, 0, 16, Bgrx, 32).unwrap_err(), FrameError::Size);
        let side = screen::MAX_DIMENSION + 1;
        assert_eq!(
            frame(side, 1, side * 3, Rgb, 8).unwrap_err(),
            FrameError::Size
        );
        let side = screen::MAX_DIMENSION;
        assert_eq!(
            frame(side, side, side * 4, Bgrx, 8).unwrap_err(),
            FrameError::Size
        );
        assert_eq!(frame(3, 2, 11, Bgrx, 22).unwrap_err(), FrameError::Layout);
        assert_eq!(frame(3, 2, 16, Bgrx, 27).unwrap_err(), FrameError::Layout);
        assert_eq!(frame(3, 2, 16, Bgrx, 33).unwrap_err(), FrameError::Layout);
        assert_eq!(
            frame(3, u32::MAX, u32::MAX, Rgb, 8).unwrap_err(),
            FrameError::Size
        );
    }

    #[test]
    fn a_frame_never_prints_its_pixels() {
        let frame = frame(3, 2, 9, VisionPixels::Rgb, 18).unwrap();
        assert_eq!(format!("{frame:?}"), "VisionFrame(3x2 Rgb)");
    }

    #[test]
    fn a_prompt_is_bounded_and_holds_no_control_character_but_line_breaks() {
        assert!(prompt_usable("two\nlines"));
        assert!(prompt_usable(&"x".repeat(MAX_VISION_PROMPT_BYTES)));
        for refused in [
            "",
            "nul\0",
            "tab\t",
            "return\r",
            "escape\u{1b}",
            "next\u{85}",
        ] {
            assert!(!prompt_usable(refused), "{refused:?}");
        }
        assert!(!prompt_usable(&"x".repeat(MAX_VISION_PROMPT_BYTES + 1)));
        // Bytes are counted, not characters.
        assert!(!prompt_usable(&"é".repeat(MAX_VISION_PROMPT_BYTES / 2 + 1)));
    }

    #[test]
    fn the_longest_usable_prompt_fits_one_message() {
        // Quotes, backslashes and line breaks take two bytes each as JSON.
        for worst in ["\"", "\\", "\n"] {
            let request = Request::Ask {
                job: u64::MAX,
                prompt: worst.repeat(MAX_VISION_PROMPT_BYTES),
            };
            assert!(wire::head(&request, 0).is_ok(), "{worst:?}");
        }
    }

    #[test]
    fn screen_labels_keep_every_input_class() {
        let mut question = Labels::from_source(USER_INPUT);
        question.insert(AUDIO_MIC);
        let inputs = screen_input_labels(&question);
        let expect = |labels: &Labels, ids: &[&str]| {
            let mut found: Vec<_> = labels.ids().collect();
            found.sort_unstable();
            let mut ids = ids.to_vec();
            ids.sort_unstable();
            assert_eq!(found, ids);
        };
        expect(
            &inputs,
            &[
                SCREEN_IMAGE.id,
                SCREEN_TEXT.id,
                SYSTEM_TEXT.id,
                USER_INPUT.id,
                AUDIO_MIC.id,
            ],
        );
        expect(
            &screen_answer_labels(&inputs),
            &[
                SCREEN_IMAGE.id,
                SCREEN_TEXT.id,
                MODEL_OUTPUT.id,
                SYSTEM_TEXT.id,
                USER_INPUT.id,
                AUDIO_MIC.id,
            ],
        );
    }

    #[test]
    fn frames_cross_a_stream_with_their_bodies() {
        let mut bytes = Vec::new();
        wire::write(
            &mut bytes,
            &Request::Observe {
                job: 4,
                width: 1,
                height: 1,
                stride: 3,
                format: VisionPixels::Rgb,
                max_tokens: 8,
                longest_side: 512,
            },
            &[1, 2, 3],
        )
        .unwrap();
        wire::write(
            &mut bytes,
            &Request::Ask {
                job: 4,
                prompt: "what".into(),
            },
            &[],
        )
        .unwrap();
        wire::write(&mut bytes, &Request::Unload, &[]).unwrap();
        let mut input = bytes.as_slice();
        let (first, body) = wire::read::<Request>(&mut input, 3).unwrap().unwrap();
        assert!(matches!(first, Request::Observe { job: 4, .. }));
        assert_eq!(body.as_slice(), [1, 2, 3]);
        let (asked, _) = wire::read::<Request>(&mut input, 3).unwrap().unwrap();
        assert!(matches!(asked, Request::Ask { job: 4, ref prompt } if prompt == "what"));
        let (second, body) = wire::read::<Request>(&mut input, 3).unwrap().unwrap();
        assert!(matches!(second, Request::Unload) && body.is_empty());
        assert!(wire::read::<Request>(&mut input, 3).unwrap().is_none());
    }

    #[test]
    fn oversized_truncated_and_unknown_frames_are_refused() {
        let mut bytes = Vec::new();
        wire::write(&mut bytes, &Reply::Text { job: 1 }, b"four").unwrap();
        // The body is above the reader's limit.
        assert!(wire::read::<Reply>(&mut bytes.as_slice(), 3).is_err());
        // The stream ends inside a frame.
        assert!(wire::read::<Reply>(&mut &bytes[..bytes.len() - 1], 4).is_err());
        assert!(wire::read::<Reply>(&mut &bytes[..5], 4).is_err());
        let mut huge = (wire::MAX_MESSAGE as u32 + 1).to_le_bytes().to_vec();
        huge.extend_from_slice(&0u32.to_le_bytes());
        assert!(wire::read::<Reply>(&mut huge.as_slice(), 4).is_err());
        let mut decoder = Decoder::new(4);
        decoder.push(&huge);
        assert!(decoder.take::<Reply>().is_err());
        let mut unknown = Vec::new();
        wire::write(
            &mut unknown,
            &serde_json::json!({"type": "text", "job": 1, "path": "/etc"}),
            &[],
        )
        .unwrap();
        assert!(wire::read::<Reply>(&mut unknown.as_slice(), 4).is_err());
    }

    #[test]
    fn the_decoder_assembles_frames_from_any_split() {
        let mut bytes = Vec::new();
        wire::write(&mut bytes, &Reply::Text { job: 1 }, b"abc").unwrap();
        wire::write(&mut bytes, &Reply::Loaded, &[]).unwrap();
        let mut decoder = Decoder::new(3);
        let mut seen = Vec::new();
        for byte in &bytes {
            decoder.push(std::slice::from_ref(byte));
            while let Some((reply, body)) = decoder.take::<Reply>().unwrap() {
                seen.push((reply, body.to_vec()));
            }
        }
        assert_eq!(
            seen,
            [
                (Reply::Text { job: 1 }, b"abc".to_vec()),
                (Reply::Loaded, Vec::new())
            ]
        );
        assert_eq!(decoder.room(), Decoder::new(3).room());
    }
}
