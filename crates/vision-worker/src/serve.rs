//! The helper's side: one job at a time from the host, in two phases, a reader
//! thread so cancellation is heard while the model works, and exit when idle.
//!
//! A job opens with the picture. Once the model has taken it in, the helper
//! says so and waits, counting lines of text for the host meanwhile, until the
//! text that follows the picture arrives. Only then does the model answer.

use std::{
    cell::RefCell,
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

/// One downscaled frame to answer about.
pub struct Job<'a> {
    pub width: u32,
    pub height: u32,
    /// Packed RGB.
    pub rgb: &'a [u8],
    pub max_tokens: u32,
}

/// The model's token count of one line of untrusted text, with its line break.
pub type CountLine<'a> = dyn FnMut(&str) -> Result<u32, Failure> + 'a;

/// Waits for the text that follows the picture and returns it. It is given the
/// model's counter, since the host counts lines while it prepares that text.
pub type Rest<'a> = dyn FnMut(&mut CountLine<'_>) -> Result<Zeroizing<String>, Failure> + 'a;

/// What the model counted while answering.
#[derive(Clone, Copy, Default)]
pub struct Counts {
    pub image_tokens: u32,
    pub prompt_tokens: u32,
    pub output_tokens: u32,
    pub truncated: bool,
    /// Filling the chat template.
    pub template_ms: u64,
    /// Preparing and encoding the picture.
    pub image_ms: u64,
    /// Tokenizing the text after the picture.
    pub suffix_ms: u64,
    /// Evaluating it.
    pub prompt_ms: u64,
}

pub trait Model {
    /// Take the picture in, then call `rest` once for the text that follows
    /// it, and pass each complete piece of the answer to `emit`. Stop with
    /// [`Failure::Cancelled`] soon after `cancelled` reports true, and with
    /// the error of `rest` if it fails.
    fn answer(
        &mut self,
        job: &Job<'_>,
        cancelled: &dyn Fn() -> bool,
        rest: &mut Rest<'_>,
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

/// How long the helper waits.
#[derive(Debug, Clone, Copy)]
pub struct Waits {
    /// Without a job, before it exits.
    pub idle: Duration,
    /// Within a job, for the text after the picture, before it gives the job
    /// up.
    pub suffix: Duration,
}

/// Serve the host until it closes the stream, asks to stop, or sends no job
/// for the idle wait.
pub fn serve<L: Loader>(
    mut loader: L,
    mut input: impl Read + Send + 'static,
    mut output: impl Write,
    waits: Waits,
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
                // Recorded at once for a working model, and queued to wake
                // a job that waits for its text.
                if let Request::Cancel { job } = request {
                    heard.store(job, Ordering::Release);
                }
                if send.send((request, body)).is_err() {
                    break;
                }
            }
        })?;
    let mut model = None;
    while let Ok((request, mut body)) = requests.recv_timeout(waits.idle) {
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
                max_tokens,
                longest_side,
            } => {
                let started = Instant::now();
                let image = prepare(&mut body, width, height, stride, format, longest_side);
                drop(body);
                let result = image.and_then(|(width, height, rgb)| {
                    let model = model.as_mut().ok_or(Failure::Request)?;
                    if !(1..=MAX_VISION_ANSWER_TOKENS).contains(&max_tokens) {
                        return Err(Failure::Request);
                    }
                    let stop = || cancelled.load(Ordering::Acquire) == job;
                    if stop() {
                        return Err(Failure::Cancelled);
                    }
                    let (mut sent, mut first, mut wait_ms) = (0, None, 0);
                    // Both phases write replies.
                    let output = RefCell::new(&mut output);
                    let counts = model.answer(
                        &Job {
                            width,
                            height,
                            rgb: rgb.as_slice(),
                            max_tokens,
                        },
                        &stop,
                        &mut |count| {
                            let waiting = Instant::now();
                            let text = rest_of(
                                &requests,
                                job,
                                count,
                                &stop,
                                &mut **output.borrow_mut(),
                                waits.suffix,
                            );
                            wait_ms = millis(waiting);
                            text
                        },
                        &mut |text| {
                            sent += text.len();
                            if sent > MAX_VISION_ANSWER_BYTES {
                                return Err(Failure::ContextLimit);
                            }
                            first.get_or_insert_with(|| millis(started));
                            wire::write(
                                &mut **output.borrow_mut(),
                                &Reply::Text { job },
                                text.as_bytes(),
                            )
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
                        wait_ms,
                        suffix_ms: counts.suffix_ms,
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
            Request::Unload => {
                model = None;
                Reply::Unloaded
            }
            Request::Shutdown => break,
            // The reader recorded the cancellation, and what is left over from
            // a job that is over needs no answer.
            Request::Cancel { .. } | Request::Count { .. } | Request::Ask { .. } => continue,
        };
        wire::write(&mut output, &reply, &[])?;
    }
    Ok(())
}

/// The second phase of `job`, whose picture the model has taken in: say so,
/// count lines for the host, and return the text it then sends.
fn rest_of(
    requests: &mpsc::Receiver<(Request, Zeroizing<Vec<u8>>)>,
    job: u64,
    count: &mut CountLine<'_>,
    stop: &dyn Fn() -> bool,
    output: &mut impl Write,
    wait: Duration,
) -> Result<Zeroizing<String>, Failure> {
    let replied = |written: io::Result<()>| written.map_err(|_| Failure::Inference);
    replied(wire::write(output, &Reply::Prepared { job }, &[]))?;
    let until = Instant::now() + wait;
    loop {
        if stop() {
            return Err(Failure::Cancelled);
        }
        let left = until.saturating_duration_since(Instant::now());
        let (request, body) = requests.recv_timeout(left).map_err(|error| match error {
            mpsc::RecvTimeoutError::Timeout => Failure::Abandoned,
            mpsc::RecvTimeoutError::Disconnected => Failure::Request,
        })?;
        match request {
            Request::Count { job: asked } if asked == job => {
                let counts = count_lines(count, &body, stop)?;
                replied(wire::write(output, &Reply::Counted { job }, &counts))?;
            }
            Request::Ask { job: asked, prompt } if asked == job => {
                let prompt = Zeroizing::new(prompt);
                if stop() {
                    return Err(Failure::Cancelled);
                }
                return prompt_usable(&prompt)
                    .then_some(prompt)
                    .ok_or(Failure::Request);
            }
            Request::Cancel { .. } | Request::Count { .. } | Request::Ask { .. } => {}
            _ => return Err(Failure::Request),
        }
    }
}

/// One little-endian token count for each line of `text`.
fn count_lines(
    count: &mut CountLine<'_>,
    text: &[u8],
    stop: &dyn Fn() -> bool,
) -> Result<Vec<u8>, Failure> {
    let lines = std::str::from_utf8(text)
        .ok()
        .filter(|lines| count_usable(lines))
        .ok_or(Failure::Request)?;
    let mut counts = Vec::new();
    for line in lines.split_inclusive('\n') {
        if stop() {
            return Err(Failure::Cancelled);
        }
        counts.extend_from_slice(&count(line)?.to_le_bytes());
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
        fn answer(
            &mut self,
            job: &Job<'_>,
            _: &dyn Fn() -> bool,
            rest: &mut Rest<'_>,
            emit: &mut dyn FnMut(&str) -> Result<(), Failure>,
        ) -> Result<Counts, Failure> {
            assert_eq!(job.rgb.len() as u32, job.width * job.height * 3);
            // A character stands in for a token.
            let text = rest(&mut |line| Ok(line.chars().count() as u32))?;
            emit(&format!("{}x{} {}", job.width, job.height, *text))?;
            Ok(Counts {
                image_tokens: 2,
                prompt_tokens: 5,
                output_tokens: 1,
                truncated: false,
                template_ms: 1,
                image_ms: 2,
                suffix_ms: 4,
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

    type Served = (UnixStream, thread::JoinHandle<io::Result<()>>);

    fn start(idle: Duration) -> Served {
        start_waiting(idle, Duration::from_secs(5))
    }

    fn start_waiting(idle: Duration, suffix: Duration) -> Served {
        let (host, helper) = UnixStream::pair().unwrap();
        host.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
        let input = helper.try_clone().unwrap();
        let waits = Waits { idle, suffix };
        let worker = thread::spawn(move || serve(Fake, input, helper, waits));
        (host, worker)
    }

    /// A helper that has loaded its model.
    fn loaded() -> Served {
        let (mut host, worker) = start(Duration::from_secs(5));
        send(&mut host, &load("model"), &[]);
        assert_eq!(reply(&mut host).0, Reply::Loaded);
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
            max_tokens: 8,
            longest_side,
        }
    }

    static FRAME: [u8; 512 * 64] = [9; 512 * 64];

    fn failed(failure: Failure) -> (Reply, Vec<u8>) {
        (Reply::Failed { failure }, Vec::new())
    }

    fn prepared(job: u64) -> (Reply, Vec<u8>) {
        (Reply::Prepared { job }, Vec::new())
    }

    fn ask(job: u64, prompt: &str) -> Request {
        Request::Ask {
            job,
            prompt: prompt.into(),
        }
    }

    /// Open a job and wait until its picture is taken in.
    fn open(host: &mut UnixStream, job: u64) {
        send(host, &observe(job, 64), &FRAME);
        assert_eq!(reply(host), prepared(job));
    }

    /// Both phases of a job that succeeds, to its report.
    fn answered(host: &mut UnixStream, job: u64) -> VisionReport {
        open(host, job);
        send(host, &ask(job, "what"), &[]);
        assert_eq!(reply(host), (Reply::Text { job }, b"64x32 what".to_vec()));
        match reply(host).0 {
            Reply::Done { job: done, report } if done == job => report,
            other => panic!("no report: {other:?}"),
        }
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
    fn a_job_needs_a_loaded_model_and_is_answered_in_two_phases() {
        let (mut host, worker) = start(Duration::from_secs(5));
        send(&mut host, &observe(1, 64), &FRAME);
        assert_eq!(reply(&mut host), failed(Failure::Request));
        send(&mut host, &load("broken"), &[]);
        assert_eq!(reply(&mut host), failed(Failure::Load));
        send(&mut host, &load("model"), &[]);
        assert_eq!(reply(&mut host).0, Reply::Loaded);
        open(&mut host, 2);
        thread::sleep(Duration::from_millis(60));
        send(&mut host, &ask(2, "what"), &[]);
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
            (report.template_ms, report.image_ms, report.suffix_ms),
            (1, 2, 4)
        );
        assert_eq!(report.prompt_ms, 3);
        assert!(report.wait_ms >= 60, "{}", report.wait_ms);
        assert!(report.total_ms >= report.wait_ms);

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
    fn lines_are_counted_while_a_job_waits_for_its_text() {
        let (mut host, worker) = loaded();
        let lines = "ab\nété\n".as_bytes();
        open(&mut host, 1);
        let counts = [3u32, 4].map(u32::to_le_bytes).concat();
        for _ in 0..2 {
            send(&mut host, &Request::Count { job: 1 }, lines);
            assert_eq!(
                reply(&mut host),
                (Reply::Counted { job: 1 }, counts.clone())
            );
        }
        send(&mut host, &ask(1, "what"), &[]);
        assert_eq!(reply(&mut host).0, Reply::Text { job: 1 });
        assert!(matches!(reply(&mut host).0, Reply::Done { job: 1, .. }));
        // Unfinished, undecodable and excessive texts end the job.
        let many = "\n".repeat(MAX_VISION_COUNT_LINES + 1);
        for (job, refused) in [&b""[..], b"open", b"\xff\n", many.as_bytes()]
            .into_iter()
            .enumerate()
        {
            let job = job as u64 + 2;
            open(&mut host, job);
            send(&mut host, &Request::Count { job }, refused);
            assert_eq!(reply(&mut host), failed(Failure::Request), "{job}");
        }
        // A count without an open job gets no answer, and the next job does.
        send(&mut host, &Request::Count { job: 99 }, lines);
        answered(&mut host, 100);
        drop(host);
        worker.join().unwrap().unwrap();
    }

    #[test]
    fn text_with_control_characters_never_reaches_the_model() {
        let (mut host, worker) = loaded();
        for (job, text) in ["a\u{0}b", "a\rb", ""].into_iter().enumerate() {
            let job = job as u64 + 1;
            open(&mut host, job);
            send(&mut host, &ask(job, text), &[]);
            assert_eq!(reply(&mut host), failed(Failure::Request), "{text:?}");
        }
        answered(&mut host, 9);
        drop(host);
        worker.join().unwrap().unwrap();
    }

    #[test]
    fn a_job_is_cancelled_before_it_starts_or_while_it_waits_for_text() {
        let (mut host, worker) = start(Duration::from_secs(5));
        // The cancellation overtakes the queued job it names.
        send(&mut host, &Request::Cancel { job: 7 }, &[]);
        send(&mut host, &load("model"), &[]);
        assert_eq!(reply(&mut host).0, Reply::Loaded);
        send(&mut host, &observe(7, 64), &FRAME);
        assert_eq!(reply(&mut host), failed(Failure::Cancelled));
        // While it waits, at once, whatever the wait allows.
        open(&mut host, 8);
        let started = Instant::now();
        send(&mut host, &Request::Cancel { job: 8 }, &[]);
        assert_eq!(reply(&mut host), failed(Failure::Cancelled));
        assert!(started.elapsed() < Duration::from_secs(1));
        // What was still on its way for that job is dropped unanswered.
        send(&mut host, &ask(8, "late"), &[]);
        // A cancellation of another job leaves this one open.
        open(&mut host, 9);
        send(&mut host, &Request::Cancel { job: 8 }, &[]);
        send(&mut host, &ask(9, "what"), &[]);
        assert_eq!(reply(&mut host).0, Reply::Text { job: 9 });
        assert!(matches!(reply(&mut host).0, Reply::Done { job: 9, .. }));
        drop(host);
        worker.join().unwrap().unwrap();
    }

    #[test]
    fn text_that_never_arrives_ends_the_job_and_the_helper_goes_on() {
        // The wait for the text is its own, longer here than the idle limit.
        let (mut host, worker) =
            start_waiting(Duration::from_millis(100), Duration::from_millis(250));
        send(&mut host, &load("model"), &[]);
        assert_eq!(reply(&mut host).0, Reply::Loaded);
        open(&mut host, 1);
        let started = Instant::now();
        assert_eq!(reply(&mut host), failed(Failure::Abandoned));
        assert!(started.elapsed() >= Duration::from_millis(200));
        send(&mut host, &Request::Count { job: 1 }, b"a\n");
        send(&mut host, &ask(1, "late"), &[]);
        answered(&mut host, 2);
        drop(host);
        worker.join().unwrap().unwrap();
    }

    #[test]
    fn another_request_in_place_of_the_text_ends_the_job() {
        let (mut host, worker) = loaded();
        open(&mut host, 1);
        send(&mut host, &observe(2, 64), &FRAME);
        assert_eq!(reply(&mut host), failed(Failure::Request));
        answered(&mut host, 3);
        // The host leaving ends a waiting helper too: there is no one left to
        // tell, so how it ends does not matter.
        open(&mut host, 4);
        drop(host);
        let _ = worker.join().unwrap();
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
