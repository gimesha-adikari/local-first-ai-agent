//! The helper's side: one request at a time from the host, a reader thread so
//! cancellation is heard while the model works, and exit when idle.

use std::{
    io::{self, Read, Write},
    sync::{
        Arc,
        atomic::{AtomicU64, Ordering},
        mpsc,
    },
    thread,
    time::{Duration, Instant},
};

use agent_core::{
    screen::{self, Pixels},
    vision::{
        MAX_VISION_ANSWER_BYTES, MAX_VISION_ANSWER_TOKENS, MAX_VISION_LONGEST_SIDE,
        MIN_VISION_LONGEST_SIDE, VisionPixels, VisionReport, check_layout, count_usable,
        prompt_usable,
        wire::{self, Failure, Reply, Request},
    },
};
use zeroize::{Zeroize, Zeroizing};

/// One downscaled frame and what to ask about it.
pub struct Job<'a> {
    pub width: u32,
    pub height: u32,
    /// Packed RGB.
    pub rgb: &'a [u8],
    pub prompt: &'a str,
    pub max_tokens: u32,
}

/// What the model counted while answering.
#[derive(Clone, Copy, Default)]
pub struct Counts {
    pub image_tokens: u32,
    pub prompt_tokens: u32,
    pub output_tokens: u32,
    pub truncated: bool,
    /// Filling the template and tokenizing the text around the picture.
    pub template_ms: u64,
    /// Preparing and encoding the picture.
    pub image_ms: u64,
    /// Evaluating the text after the picture.
    pub prompt_ms: u64,
}

pub trait Model {
    /// Tokens of one line of untrusted text, with its line break.
    fn count(&mut self, line: &str) -> Result<u32, Failure>;

    /// Pass each complete piece of the answer to `emit`. Stop with
    /// [`Failure::Cancelled`] soon after `cancelled` reports true.
    fn answer(
        &mut self,
        job: &Job<'_>,
        cancelled: &dyn Fn() -> bool,
        emit: &mut dyn FnMut(&str) -> Result<(), Failure>,
    ) -> Result<Counts, Failure>;
}

pub trait Loader {
    type Model: Model;
    fn load(&mut self, model: &str, projector: &str, threads: u32) -> Result<Self::Model, Failure>;
}

/// The downscaled copy the model sees. The frame as received is wiped,
/// whether or not it could be used.
fn prepare(
    raw: &mut [u8],
    width: u32,
    height: u32,
    stride: u32,
    format: VisionPixels,
    longest_side: u32,
) -> Result<(u32, u32, Pixels), Failure> {
    let usable = (MIN_VISION_LONGEST_SIDE..=MAX_VISION_LONGEST_SIDE).contains(&longest_side)
        && check_layout(width, height, stride, format, raw.len()).is_ok();
    let frame = usable
        .then(|| screen::Frame::from_raw(raw, width, height, stride as usize, 0, format.layout()));
    raw.zeroize();
    match frame {
        Some(Ok(frame)) => Ok(frame.downscaled_rgb(longest_side)),
        _ => Err(Failure::Request),
    }
}

/// Serve the host until it closes the stream, asks to stop, or sends nothing
/// for `idle`.
pub fn serve<L: Loader>(
    mut loader: L,
    mut input: impl Read + Send + 'static,
    mut output: impl Write,
    idle: Duration,
) -> io::Result<()> {
    // The newest cancelled job. Jobs are numbered from one.
    let cancelled = Arc::new(AtomicU64::new(0));
    let heard = Arc::clone(&cancelled);
    let (send, requests) = mpsc::channel();
    // Ends with the process; a closed or malformed stream closes the queue.
    thread::Builder::new()
        .name("agent-vision-requests".into())
        .spawn(move || {
            while let Ok(Some((request, body))) =
                wire::read::<Request>(&mut input, screen::MAX_FRAME_BYTES)
            {
                match request {
                    Request::Cancel { job } => heard.store(job, Ordering::Release),
                    request => {
                        if send.send((request, body)).is_err() {
                            break;
                        }
                    }
                }
            }
        })?;
    let mut model = None;
    while let Ok((request, mut body)) = requests.recv_timeout(idle) {
        // Only a count answers with bytes of its own.
        let mut counted = Vec::new();
        let reply = match request {
            Request::Load {
                model: path,
                projector,
                threads,
            } => {
                // Release the old weights before reading new ones.
                model = None;
                let loaded = if (1..=64).contains(&threads) {
                    loader.load(&path, &projector, threads)
                } else {
                    Err(Failure::Request)
                };
                match loaded {
                    Ok(loaded) => {
                        model = Some(loaded);
                        Reply::Loaded
                    }
                    Err(failure) => Reply::Failed { failure },
                }
            }
            Request::Observe {
                job,
                width,
                height,
                stride,
                format,
                prompt,
                max_tokens,
                longest_side,
            } => {
                let started = Instant::now();
                let prompt = Zeroizing::new(prompt);
                let image = prepare(&mut body, width, height, stride, format, longest_side);
                drop(body);
                let result = image.and_then(|(width, height, rgb)| {
                    let model = model.as_mut().ok_or(Failure::Request)?;
                    if !prompt_usable(&prompt)
                        || !(1..=MAX_VISION_ANSWER_TOKENS).contains(&max_tokens)
                    {
                        return Err(Failure::Request);
                    }
                    let stop = || cancelled.load(Ordering::Acquire) == job;
                    if stop() {
                        return Err(Failure::Cancelled);
                    }
                    let (mut sent, mut first) = (0, None);
                    let counts = model.answer(
                        &Job {
                            width,
                            height,
                            rgb: rgb.as_slice(),
                            prompt: &prompt,
                            max_tokens,
                        },
                        &stop,
                        &mut |text| {
                            sent += text.len();
                            if sent > MAX_VISION_ANSWER_BYTES {
                                return Err(Failure::ContextLimit);
                            }
                            first.get_or_insert_with(|| millis(started));
                            wire::write(&mut output, &Reply::Text { job }, text.as_bytes())
                                .map_err(|_| Failure::Inference)
                        },
                    )?;
                    let total_ms = millis(started);
                    Ok(VisionReport {
                        sent_width: width,
                        sent_height: height,
                        image_tokens: counts.image_tokens,
                        prompt_tokens: counts.prompt_tokens,
                        output_tokens: counts.output_tokens,
                        truncated: counts.truncated,
                        load_ms: 0,
                        template_ms: counts.template_ms,
                        image_ms: counts.image_ms,
                        prompt_ms: counts.prompt_ms,
                        first_token_ms: first.unwrap_or(total_ms),
                        total_ms,
                    })
                });
                match result {
                    Ok(report) => Reply::Done { job, report },
                    Err(failure) => Reply::Failed { failure },
                }
            }
            Request::Count { job } => {
                let stop = || cancelled.load(Ordering::Acquire) == job;
                match count(model.as_mut(), &body, &stop) {
                    Ok(counts) => {
                        counted = counts;
                        Reply::Counted { job }
                    }
                    Err(failure) => Reply::Failed { failure },
                }
            }
            Request::Unload => {
                model = None;
                Reply::Unloaded
            }
            Request::Shutdown => break,
            // Taken by the reader.
            Request::Cancel { .. } => continue,
        };
        wire::write(&mut output, &reply, &counted)?;
    }
    Ok(())
}

/// One little-endian token count for each line of `text`.
fn count(
    model: Option<&mut impl Model>,
    text: &[u8],
    stop: &dyn Fn() -> bool,
) -> Result<Vec<u8>, Failure> {
    let model = model.ok_or(Failure::Request)?;
    let lines = std::str::from_utf8(text)
        .ok()
        .filter(|lines| count_usable(lines))
        .ok_or(Failure::Request)?;
    let mut counts = Vec::new();
    for line in lines.split_inclusive('\n') {
        if stop() {
            return Err(Failure::Cancelled);
        }
        counts.extend_from_slice(&model.count(line)?.to_le_bytes());
    }
    Ok(counts)
}

fn millis(since: Instant) -> u64 {
    since.elapsed().as_millis().try_into().unwrap_or(u64::MAX)
}

#[cfg(test)]
mod tests {
    use std::os::unix::net::UnixStream;

    use agent_core::vision::MAX_VISION_COUNT_LINES;

    use super::*;

    struct Fake;

    impl Model for Fake {
        fn count(&mut self, line: &str) -> Result<u32, Failure> {
            Ok(line.chars().count() as u32)
        }

        fn answer(
            &mut self,
            job: &Job<'_>,
            _: &dyn Fn() -> bool,
            emit: &mut dyn FnMut(&str) -> Result<(), Failure>,
        ) -> Result<Counts, Failure> {
            assert_eq!(job.rgb.len() as u32, job.width * job.height * 3);
            emit(&format!("{}x{} {}", job.width, job.height, job.prompt))?;
            Ok(Counts {
                image_tokens: 2,
                prompt_tokens: 5,
                output_tokens: 1,
                truncated: false,
                template_ms: 1,
                image_ms: 2,
                prompt_ms: 3,
            })
        }
    }

    impl Loader for Fake {
        type Model = Fake;
        fn load(&mut self, model: &str, _: &str, _: u32) -> Result<Fake, Failure> {
            (model != "broken").then_some(Fake).ok_or(Failure::Load)
        }
    }

    fn start(idle: Duration) -> (UnixStream, thread::JoinHandle<io::Result<()>>) {
        let (host, helper) = UnixStream::pair().unwrap();
        host.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
        let input = helper.try_clone().unwrap();
        let worker = thread::spawn(move || serve(Fake, input, helper, idle));
        (host, worker)
    }

    fn send(host: &mut UnixStream, request: &Request, body: &[u8]) {
        wire::write(host, request, body).unwrap();
    }

    fn reply(host: &mut UnixStream) -> (Reply, Vec<u8>) {
        let (reply, body) = wire::read(host, MAX_VISION_ANSWER_BYTES).unwrap().unwrap();
        (reply, body.to_vec())
    }

    fn load(model: &str) -> Request {
        Request::Load {
            model: model.into(),
            projector: "projector".into(),
            threads: 4,
        }
    }

    fn observe(job: u64, longest_side: u32) -> Request {
        Request::Observe {
            job,
            width: 128,
            height: 64,
            stride: 512,
            format: VisionPixels::Bgrx,
            prompt: "what".into(),
            max_tokens: 8,
            longest_side,
        }
    }

    static FRAME: [u8; 512 * 64] = [9; 512 * 64];

    fn failed(failure: Failure) -> (Reply, Vec<u8>) {
        (Reply::Failed { failure }, Vec::new())
    }

    #[test]
    fn the_received_frame_is_wiped_after_use_and_after_refusal() {
        let mut raw = vec![200; 128 * 64 * 3];
        let (width, height, rgb) = prepare(&mut raw, 128, 64, 384, VisionPixels::Rgb, 64).unwrap();
        assert_eq!((width, height), (64, 32));
        assert!(rgb.as_slice().iter().all(|&value| value == 200));
        assert!(raw.iter().all(|&value| value == 0));

        for (stride, side) in [(12, 64), (384, 32), (384, 4096)] {
            let mut raw = vec![200; 128 * 64 * 3];
            let refused = prepare(&mut raw, 128, 64, stride, VisionPixels::Rgb, side);
            assert_eq!(refused.err(), Some(Failure::Request), "{stride} {side}");
            assert!(raw.iter().all(|&value| value == 0));
        }
    }

    #[test]
    fn a_job_needs_a_loaded_model_and_is_answered_with_its_report() {
        let (mut host, worker) = start(Duration::from_secs(5));
        send(&mut host, &observe(1, 64), &FRAME);
        assert_eq!(reply(&mut host), failed(Failure::Request));
        send(&mut host, &load("broken"), &[]);
        assert_eq!(reply(&mut host), failed(Failure::Load));
        send(&mut host, &load("model"), &[]);
        assert_eq!(reply(&mut host).0, Reply::Loaded);
        send(&mut host, &observe(2, 64), &FRAME);
        assert_eq!(
            reply(&mut host),
            (Reply::Text { job: 2 }, b"64x32 what".to_vec())
        );
        let Reply::Done { job: 2, report } = reply(&mut host).0 else {
            panic!("no report");
        };
        assert_eq!((report.sent_width, report.sent_height), (64, 32));
        assert_eq!((report.image_tokens, report.prompt_tokens), (2, 5));
        assert_eq!((report.output_tokens, report.truncated), (1, false));
        assert_eq!(
            (report.template_ms, report.image_ms, report.prompt_ms),
            (1, 2, 3)
        );

        // A short body, an unusable size and an unloaded model are refused.
        send(&mut host, &observe(3, 64), &FRAME[..100]);
        assert_eq!(reply(&mut host), failed(Failure::Request));
        send(&mut host, &observe(4, 2000), &FRAME);
        assert_eq!(reply(&mut host), failed(Failure::Request));
        send(&mut host, &Request::Unload, &[]);
        assert_eq!(reply(&mut host).0, Reply::Unloaded);
        send(&mut host, &observe(5, 64), &FRAME);
        assert_eq!(reply(&mut host), failed(Failure::Request));
        send(&mut host, &Request::Shutdown, &[]);
        worker.join().unwrap().unwrap();
    }

    #[test]
    fn lines_are_counted_by_a_loaded_model() {
        let (mut host, worker) = start(Duration::from_secs(5));
        let lines = "ab\nété\n".as_bytes();
        send(&mut host, &Request::Count { job: 1 }, lines);
        assert_eq!(reply(&mut host), failed(Failure::Request));
        send(&mut host, &load("model"), &[]);
        assert_eq!(reply(&mut host).0, Reply::Loaded);
        send(&mut host, &Request::Count { job: 2 }, lines);
        let counts = [3u32, 4].map(u32::to_le_bytes).concat();
        assert_eq!(reply(&mut host), (Reply::Counted { job: 2 }, counts));
        // Unfinished, undecodable and excessive texts are refused.
        let many = "\n".repeat(MAX_VISION_COUNT_LINES + 1);
        for (job, refused) in [&b""[..], b"open", b"\xff\n", many.as_bytes()]
            .into_iter()
            .enumerate()
        {
            send(
                &mut host,
                &Request::Count {
                    job: job as u64 + 3,
                },
                refused,
            );
            assert_eq!(reply(&mut host), failed(Failure::Request), "{job}");
        }
        send(&mut host, &Request::Cancel { job: 9 }, &[]);
        send(&mut host, &Request::Count { job: 9 }, lines);
        assert_eq!(reply(&mut host), failed(Failure::Cancelled));
        drop(host);
        worker.join().unwrap().unwrap();
    }

    #[test]
    fn a_prompt_with_control_characters_never_reaches_the_model() {
        let (mut host, worker) = start(Duration::from_secs(5));
        send(&mut host, &load("model"), &[]);
        assert_eq!(reply(&mut host).0, Reply::Loaded);
        for (job, text) in ["a\u{0}b", "a\rb", ""].into_iter().enumerate() {
            let mut request = observe(job as u64 + 1, 64);
            let Request::Observe { prompt, .. } = &mut request else {
                unreachable!()
            };
            *prompt = text.into();
            send(&mut host, &request, &FRAME);
            assert_eq!(reply(&mut host), failed(Failure::Request), "{text:?}");
        }
        drop(host);
        worker.join().unwrap().unwrap();
    }

    #[test]
    fn a_job_cancelled_before_it_starts_never_reaches_the_model() {
        let (mut host, worker) = start(Duration::from_secs(5));
        // The cancellation overtakes the queued job it names.
        send(&mut host, &Request::Cancel { job: 7 }, &[]);
        send(&mut host, &load("model"), &[]);
        assert_eq!(reply(&mut host).0, Reply::Loaded);
        send(&mut host, &observe(7, 64), &FRAME);
        assert_eq!(reply(&mut host), failed(Failure::Cancelled));
        drop(host);
        worker.join().unwrap().unwrap();
    }

    #[test]
    fn an_idle_helper_stops_by_itself() {
        let started = Instant::now();
        let (host, worker) = start(Duration::from_millis(100));
        worker.join().unwrap().unwrap();
        assert!(started.elapsed() >= Duration::from_millis(100));
        drop(host);
    }
}
