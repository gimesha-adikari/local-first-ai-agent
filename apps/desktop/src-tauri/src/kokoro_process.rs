//! A CPU-only, cancellable Kokoro session on a private local socket.

use std::{
    collections::HashSet,
    fs::File,
    io::{self, BufRead, BufReader, Read, Seek, SeekFrom, Write},
    os::{
        fd::{AsRawFd, FromRawFd, OwnedFd, RawFd},
        unix::{net::UnixStream, process::CommandExt},
    },
    path::PathBuf,
    process::Stdio,
    time::{Duration, Instant},
};

use agent_core::{
    capability::Invocation,
    inference::{Cancellation, ErrorCode, InferenceError, Result},
    synthesis::{
        ENGLISH_DIGITS, KOKORO_PCM, MAX_SEGMENT_CHARS, MAX_SEGMENT_SECONDS, Pcm, SynthesisOffer,
        Synthesize, Synthesizer,
    },
};
use engine::{
    synthesis::{KOKORO_VOICES, kokoro_offer},
    synthesis_assets::{self, KOKORO_FILES},
};
use zeroize::Zeroizing;

use crate::speech_process::Worker;

pub(crate) struct KokoroProcess<'a> {
    socket: UnixStream,
    _child: Worker,
    offer: SynthesisOffer,
    tick: &'a mut dyn FnMut() -> Result<()>,
    lexicon: &'a HashSet<String>,
}

pub(crate) fn executable() -> Result<PathBuf> {
    let mut path = std::env::current_exe().map_err(|_| missing())?;
    path.pop();
    #[cfg(test)]
    while path
        .file_name()
        .is_some_and(|name| name != "release" && name != "debug")
    {
        if !path.pop() {
            break;
        }
    }
    path.push("agent-kokoro-runtime/agent-kokoro-worker");
    path.is_file().then_some(path).ok_or_else(missing)
}

fn missing() -> InferenceError {
    InferenceError::new(
        ErrorCode::UnsupportedCapability,
        "The Kokoro speech runtime is missing from this build.",
    )
}

fn failed() -> InferenceError {
    InferenceError::new(
        ErrorCode::GenerationFailed,
        "Kokoro could not produce audio for this text.",
    )
}

pub(crate) fn cancelled() -> InferenceError {
    InferenceError::new(ErrorCode::Cancelled, "Read aloud was stopped.")
}

fn memory_file() -> io::Result<File> {
    // SAFETY: constant NUL-terminated name and standard memfd flags.
    let fd = unsafe {
        libc::memfd_create(
            c"agent-kokoro-asset".as_ptr(),
            libc::MFD_CLOEXEC | libc::MFD_ALLOW_SEALING,
        )
    };
    if fd < 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: memfd_create returned a new, exclusively owned descriptor.
    Ok(unsafe { File::from_raw_fd(fd) })
}

fn seal(fd: RawFd) -> io::Result<()> {
    // SAFETY: caller holds the file open; the flags permanently prevent writes.
    let result = unsafe {
        libc::fcntl(
            fd,
            libc::F_ADD_SEALS,
            libc::F_SEAL_SHRINK | libc::F_SEAL_GROW | libc::F_SEAL_WRITE | libc::F_SEAL_SEAL,
        )
    };
    if result == 0 {
        Ok(())
    } else {
        Err(io::Error::last_os_error())
    }
}

pub(crate) struct KokoroAssets {
    files: Vec<File>,
    lexicon: HashSet<String>,
}

impl KokoroAssets {
    pub(crate) fn prepare(archive: File, cancel: &Cancellation) -> Result<Self> {
        let mut ordered: [Option<File>; KOKORO_FILES.len()] = Default::default();
        synthesis_assets::verify(archive, cancel, |index| {
            let file = memory_file()?;
            ordered[index] = Some(file.try_clone()?);
            Ok(file)
        })?;
        let files = ordered
            .into_iter()
            .collect::<Option<Vec<_>>>()
            .ok_or_else(failed)?;
        Self::prepare_files(files, cancel)
    }

    #[cfg(test)]
    pub(crate) fn fixture_files(directory: &std::path::Path) -> Self {
        use sha2::{Digest, Sha256};

        let files = KOKORO_FILES
            .iter()
            .map(|(name, size, hash)| {
                let bytes = std::fs::read(directory.join(name)).unwrap();
                assert_eq!(bytes.len() as u64, *size);
                assert_eq!(format!("{:x}", Sha256::digest(&bytes)), *hash);
                let mut file = memory_file().unwrap();
                file.write_all(&bytes).unwrap();
                file
            })
            .collect();
        Self::prepare_files(files, &Cancellation::default()).unwrap()
    }

    fn prepare_files(mut files: Vec<File>, cancel: &Cancellation) -> Result<Self> {
        let fds: Vec<_> = files.iter().map(AsRawFd::as_raw_fd).collect();
        for fd in &fds {
            seal(*fd).map_err(|_| failed())?;
        }

        let index = KOKORO_FILES
            .iter()
            .position(|(path, ..)| *path == "lexicon-us-en.txt")
            .ok_or_else(failed)?;
        let mut file = &mut files[index];
        file.seek(SeekFrom::Start(0)).map_err(|_| failed())?;
        let mut lexicon = HashSet::new();
        for line in BufReader::new(&mut file).lines() {
            if cancel.is_cancelled() {
                return Err(cancelled());
            }
            let line = line.map_err(|_| failed())?;
            if let Some(word) = line.split_whitespace().next() {
                lexicon.insert(word.into());
            }
        }
        Ok(Self { files, lexicon })
    }
}

/// A synthesis worker that has been started and has said it is ready. It holds
/// no text; dropping it ends the process. Starting one early lets the model
/// load while other work runs.
pub(crate) struct Spawned {
    socket: UnixStream,
    child: Worker,
}

impl<'a> KokoroProcess<'a> {
    pub(crate) fn start(
        assets: &'a KokoroAssets,
        cancel: &Cancellation,
        tick: &'a mut dyn FnMut() -> Result<()>,
    ) -> Result<Self> {
        let spawned = Self::spawn(assets, cancel, &mut *tick)?;
        Ok(Self::attach(spawned, assets, tick))
    }

    /// Wrap a worker started by [`Self::spawn`] for use with `assets`, which
    /// must be the assets it was started with.
    pub(crate) fn attach(
        spawned: Spawned,
        assets: &'a KokoroAssets,
        tick: &'a mut dyn FnMut() -> Result<()>,
    ) -> Self {
        Self {
            socket: spawned.socket,
            _child: spawned.child,
            offer: kokoro_offer(),
            tick,
            lexicon: &assets.lexicon,
        }
    }

    /// Start the worker and wait for its ready signal.
    pub(crate) fn spawn(
        assets: &KokoroAssets,
        cancel: &Cancellation,
        tick: &mut dyn FnMut() -> Result<()>,
    ) -> Result<Spawned> {
        let path = executable()?;
        let fds: Vec<_> = assets.files.iter().map(AsRawFd::as_raw_fd).collect();
        let (socket, remote) = UnixStream::pair().map_err(|_| failed())?;
        socket.set_nonblocking(true).map_err(|_| failed())?;
        let stdin: OwnedFd = remote.try_clone().map_err(|_| failed())?.into();
        let stdout: OwnedFd = remote.into();
        // The runtime's own libraries sit beside its worker; that directory is
        // the one read-only bind besides the system libraries.
        let runtime = path.parent().ok_or_else(missing)?.to_owned();
        let arguments: Vec<std::ffi::OsString> = fds
            .iter()
            .map(|fd| format!("/proc/self/fd/{fd}").into())
            .collect();
        let mut command = agent_core::helper_sandbox::command(&path, &[&runtime], &arguments)
            .map_err(crate::speech_process::refused)?;
        command
            .stdin(Stdio::from(stdin))
            .stdout(Stdio::from(stdout))
            .stderr(Stdio::null());
        let parent = std::process::id();
        // SAFETY: only async-signal-safe syscalls run before exec. The file
        // descriptors are pinned until spawn and the child needs no data paths.
        unsafe {
            command.pre_exec(move || {
                if libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGKILL, 0, 0, 0) == -1
                    || libc::getppid() as u32 != parent
                {
                    return Err(io::Error::other("speech worker parent exited"));
                }
                let limit = libc::rlimit {
                    rlim_cur: 0,
                    rlim_max: 0,
                };
                if libc::setrlimit(libc::RLIMIT_CORE, &limit) == -1 {
                    return Err(io::Error::last_os_error());
                }
                for &fd in &fds {
                    if libc::fcntl(fd, libc::F_SETFD, 0) == -1 {
                        return Err(io::Error::last_os_error());
                    }
                }
                Ok(())
            });
        }
        let child = Worker(command.spawn().map_err(|_| missing())?);
        drop(command);
        let mut socket = socket;
        let mut handshake = [0; 4];
        read_all(
            &mut socket,
            &mut handshake,
            cancel,
            Instant::now() + Duration::from_secs(20),
            tick,
        )?;
        if &handshake != b"KOK1" {
            return Err(failed());
        }
        Ok(Spawned { socket, child })
    }

    fn tick(&mut self, cancel: &Cancellation, deadline: Instant) -> Result<()> {
        check(cancel, deadline, &mut *self.tick)
    }

    fn read_exact(
        &mut self,
        output: &mut [u8],
        cancel: &Cancellation,
        deadline: Instant,
    ) -> Result<()> {
        read_all(&mut self.socket, output, cancel, deadline, &mut *self.tick)
    }

    fn write_all(
        &mut self,
        mut input: &[u8],
        cancel: &Cancellation,
        deadline: Instant,
    ) -> Result<()> {
        while !input.is_empty() {
            self.tick(cancel, deadline)?;
            match self.socket.write(input) {
                Ok(0) => return Err(failed()),
                Ok(count) => input = &input[count..],
                Err(error)
                    if matches!(
                        error.kind(),
                        io::ErrorKind::WouldBlock | io::ErrorKind::Interrupted
                    ) =>
                {
                    std::thread::sleep(Duration::from_millis(5));
                }
                Err(_) => return Err(failed()),
            }
        }
        Ok(())
    }
}

fn check(
    cancel: &Cancellation,
    deadline: Instant,
    tick: &mut dyn FnMut() -> Result<()>,
) -> Result<()> {
    if cancel.is_cancelled() {
        return Err(cancelled());
    }
    if Instant::now() >= deadline {
        return Err(InferenceError::new(
            ErrorCode::TimedOut,
            "Local speech synthesis took too long.",
        ));
    }
    tick()
}

fn read_all(
    socket: &mut UnixStream,
    mut output: &mut [u8],
    cancel: &Cancellation,
    deadline: Instant,
    tick: &mut dyn FnMut() -> Result<()>,
) -> Result<()> {
    while !output.is_empty() {
        check(cancel, deadline, &mut *tick)?;
        match socket.read(output) {
            Ok(0) => return Err(failed()),
            Ok(count) => output = &mut output[count..],
            Err(error)
                if matches!(
                    error.kind(),
                    io::ErrorKind::WouldBlock | io::ErrorKind::Interrupted
                ) =>
            {
                std::thread::sleep(Duration::from_millis(5));
            }
            Err(_) => return Err(failed()),
        }
    }
    Ok(())
}

impl Synthesizer for KokoroProcess<'_> {
    fn offer(&self) -> &SynthesisOffer {
        &self.offer
    }

    fn can_pronounce(&self, text: &str) -> bool {
        pronounceable(text, self.lexicon)
    }

    fn synthesize(&mut self, request: Invocation<Synthesize>) -> Result<Pcm> {
        let input = request.input;
        self.offer.validate(&input)?;
        let speaker = KOKORO_VOICES
            .iter()
            .find(|(voice, _)| voice.id == input.voice)
            .map(|(_, sid)| *sid)
            .ok_or_else(failed)?;
        let spoken = spell_unlisted_words(input.text.value(), self.lexicon)?;
        let text = spoken.as_bytes();
        let mut packet = Zeroizing::new(Vec::with_capacity(12 + text.len()));
        packet.extend_from_slice(&(text.len() as u32).to_le_bytes());
        packet.extend_from_slice(&speaker.to_le_bytes());
        packet.extend_from_slice(&input.rate.to_le_bytes());
        packet.extend_from_slice(text);
        // Synthesis can take over twice the audio's length beside a busy decoder.
        let deadline = Instant::now() + Duration::from_secs(60);
        let cancel = &request.cancellation;
        self.write_all(&packet, cancel, deadline)?;
        drop(packet);
        let mut count = [0; 4];
        self.read_exact(&mut count, cancel, deadline)?;
        let count = u32::from_le_bytes(count) as usize;
        if !(1..=MAX_SEGMENT_SECONDS * KOKORO_PCM.sample_rate as usize).contains(&count) {
            return Err(failed());
        }
        let mut samples = Zeroizing::new(Vec::with_capacity(count));
        let mut bytes = Zeroizing::new([0; 8192]);
        while samples.len() < count {
            let length = bytes.len().min((count - samples.len()) * 2);
            self.read_exact(&mut bytes[..length], cancel, deadline)?;
            samples.extend(
                bytes[..length]
                    .as_chunks::<2>()
                    .0
                    .iter()
                    .copied()
                    .map(i16::from_le_bytes),
            );
        }
        Ok(Pcm {
            samples,
            format: KOKORO_PCM,
        })
    }
}

/// Whether the English voice has a pronunciation for every word. Other speech
/// limits are left for synthesis to report.
pub(crate) fn pronounceable(text: &str, lexicon: &HashSet<String>) -> bool {
    !matches!(
        spell_unlisted_words(text, lexicon),
        Err(error) if error.code == ErrorCode::UnsupportedCapability
    )
}

/// The upstream lexicon frontend skips unknown words. Spell unfamiliar
/// English words and identifiers instead. Never substitute a guessed word.
fn spell_unlisted_words(text: &str, lexicon: &HashSet<String>) -> Result<Zeroizing<String>> {
    let mut output = Zeroizing::new(String::with_capacity(text.len()));
    let mut rest = text;
    while !rest.is_empty() {
        let word_len = rest
            .find(|ch: char| {
                !(ch.is_alphanumeric() || is_combining_accent(ch) || matches!(ch, '-' | '\'' | '’'))
            })
            .unwrap_or(rest.len());
        let word = &rest[..word_len];
        if !word.is_empty() {
            let normalized = fold_latin_accents(&word.replace('’', "'").to_lowercase());
            let lookup = normalized.trim_matches(['\'', '-']);
            if lookup.is_empty()
                || lexicon.contains(lookup)
                || (lookup.contains('-') && lookup.split('-').all(|part| lexicon.contains(part)))
            {
                output.push_str(lookup);
            } else if lookup.is_ascii() {
                for byte in normalized.bytes() {
                    match byte {
                        b'a'..=b'z' => output.push(char::from(byte)),
                        b'0'..=b'9' => output.push_str(ENGLISH_DIGITS[(byte - b'0') as usize]),
                        b'-' => output.push_str("dash"),
                        b'\'' => output.push_str("apostrophe"),
                        _ => continue,
                    }
                    output.push(' ');
                }
                output.pop();
            } else {
                return Err(InferenceError::new(
                    ErrorCode::UnsupportedCapability,
                    "The English speech voice cannot read some words in this response.",
                ));
            }
        }
        rest = &rest[word_len..];
        if let Some(delimiter) = rest.chars().next() {
            match delimiter {
                ',' | '.' | ';' | ':' | '!' | '?' => output.push(delimiter),
                '/' => output.push_str(" slash "),
                '\\' => output.push_str(" backslash "),
                '_' => output.push_str(" underscore "),
                '+' => output.push_str(" plus "),
                '−' => output.push_str(" minus "),
                '%' => output.push_str(" percent "),
                '$' => output.push_str(" dollar "),
                '=' => output.push_str(" equals "),
                '@' => output.push_str(" at "),
                '&' => output.push_str(" and "),
                _ => output.push(' '),
            }
            rest = &rest[delimiter.len_utf8()..];
        }
    }
    if output.len() > MAX_SEGMENT_CHARS * 4 {
        return Err(InferenceError::new(
            ErrorCode::ContextLimit,
            "This passage contains too many words that need to be spelled aloud.",
        ));
    }
    Ok(output)
}

/// The English lexicon is ASCII only. Read an accented Latin letter as its plain
/// letter, so a name such as "Île" doesn't stop the voice. Takes lowercase text.
/// Other scripts pass through and are still refused.
fn fold_latin_accents(word: &str) -> Zeroizing<String> {
    let mut output = Zeroizing::new(String::with_capacity(word.len()));
    for ch in word.chars() {
        let plain = match ch {
            'à' | 'á' | 'â' | 'ã' | 'ä' | 'å' | 'ā' | 'ă' | 'ą' | 'ǎ' => "a",
            'ç' | 'ć' | 'ĉ' | 'ċ' | 'č' => "c",
            'ď' | 'đ' | 'ð' => "d",
            'è' | 'é' | 'ê' | 'ë' | 'ē' | 'ĕ' | 'ė' | 'ę' | 'ě' => "e",
            'ĝ' | 'ğ' | 'ġ' | 'ģ' => "g",
            'ĥ' | 'ħ' => "h",
            'ì' | 'í' | 'î' | 'ï' | 'ĩ' | 'ī' | 'ĭ' | 'į' | 'ı' => "i",
            'ĵ' => "j",
            'ķ' => "k",
            'ĺ' | 'ļ' | 'ľ' | 'ŀ' | 'ł' => "l",
            'ñ' | 'ń' | 'ņ' | 'ň' => "n",
            'ò' | 'ó' | 'ô' | 'õ' | 'ö' | 'ø' | 'ō' | 'ŏ' | 'ő' | 'ơ' => "o",
            'ŕ' | 'ŗ' | 'ř' => "r",
            'ś' | 'ŝ' | 'ş' | 'š' | 'ș' => "s",
            'ţ' | 'ť' | 'ŧ' | 'ț' => "t",
            'ù' | 'ú' | 'û' | 'ü' | 'ũ' | 'ū' | 'ŭ' | 'ů' | 'ű' | 'ų' | 'ư' => "u",
            'ŵ' => "w",
            'ý' | 'ÿ' | 'ŷ' => "y",
            'ź' | 'ż' | 'ž' => "z",
            // Vietnamese letters, grouped by base letter in Unicode.
            '\u{1ea1}'..='\u{1eb7}' => "a",
            '\u{1eb9}'..='\u{1ec7}' => "e",
            '\u{1ec9}'..='\u{1ecb}' => "i",
            '\u{1ecd}'..='\u{1ee3}' => "o",
            '\u{1ee5}'..='\u{1ef1}' => "u",
            '\u{1ef3}'..='\u{1ef9}' => "y",
            'ß' => "ss",
            'æ' => "ae",
            'œ' => "oe",
            'ĳ' => "ij",
            'þ' => "th",
            // Decomposed accents, including the one lowercasing 'İ' produces.
            ch if is_combining_accent(ch) => "",
            _ => {
                output.push(ch);
                continue;
            }
        };
        output.push_str(plain);
    }
    output
}

fn is_combining_accent(ch: char) -> bool {
    matches!(ch, '\u{300}'..='\u{36f}')
}

#[cfg(test)]
mod tests {
    use super::*;
    use agent_core::classification::{Classified, SYSTEM_TEXT};
    use agent_core::synthesis::SynthesisInput;

    #[test]
    fn unfamiliar_words_are_spelled_instead_of_dropped_or_replaced() {
        let lexicon = ["a", "bird", "near", "the", "pier"]
            .into_iter()
            .map(String::from)
            .collect();
        let input = "A bird waited near the pier, Q42.";
        let spoken = spell_unlisted_words(input, &lexicon).unwrap();
        assert_eq!(
            spoken.as_str(),
            "a bird w a i t e d near the pier, q four two."
        );
        assert_eq!(
            spell_unlisted_words("(Bird)/(Pier)", &lexicon)
                .unwrap()
                .trim(),
            "bird  slash  pier"
        );
        assert!(spell_unlisted_words("你好", &lexicon).is_err());
    }

    #[test]
    fn only_words_outside_the_english_voice_make_text_unpronounceable() {
        let lexicon = ["say", "the", "visit"]
            .into_iter()
            .map(String::from)
            .collect();
        assert!(pronounceable("Visit the Île.", &lexicon));
        for text in ["Say 你好.", "Visit Αθήνα.", "Москва"] {
            assert!(!pronounceable(text, &lexicon), "{text}");
        }
        // Too much spelling is a different failure, left for synthesis to report.
        let long = "xqzv ".repeat(200);
        assert_eq!(
            spell_unlisted_words(&long, &lexicon).unwrap_err().code,
            ErrorCode::ContextLimit
        );
        assert!(pronounceable(&long, &lexicon));
    }

    #[test]
    fn accented_latin_words_are_read_with_their_base_letters() {
        let lexicon = ["cafe", "the"].into_iter().map(String::from).collect();
        assert_eq!(
            spell_unlisted_words("The Café, Île.", &lexicon)
                .unwrap()
                .as_str(),
            "the cafe, i l e."
        );
    }

    #[test]
    fn accent_folding_covers_latin_names_in_either_unicode_form() {
        for (word, plain) in [
            ("île-de-france", "ile-de-france"),
            ("champs-élysées", "champs-elysees"),
            ("musée", "musee"),
            ("škoda", "skoda"),
            ("łódź", "lodz"),
            ("ærø", "aero"),
            ("straße", "strasse"),
            ("bucurești", "bucuresti"),
            ("constanța", "constanta"),
            ("ŵŷĝĥĵķļŗŝŧũĕĭŏŭċġǎ", "wyghjklrstueioucga"),
            ("đà nẵng phở nguyễn", "da nang pho nguyen"),
            ("ạẹịọụỵỹự", "aeiouyyu"),
            // Decomposed text, and what lowercasing a capital dotted I gives.
            ("cafe\u{301}", "cafe"),
            ("i\u{307}stanbul", "istanbul"),
            // Other scripts are left for the voice to refuse.
            ("αθήνα", "αθήνα"),
            ("москва", "москва"),
        ] {
            assert_eq!(fold_latin_accents(word).as_str(), plain, "{word}");
        }
    }

    #[test]
    fn decomposed_accents_do_not_split_a_word() {
        let lexicon = ["cafe", "ile"].into_iter().map(String::from).collect();
        assert_eq!(
            spell_unlisted_words("Cafe\u{301} I\u{302}le.", &lexicon)
                .unwrap()
                .as_str(),
            "cafe ile."
        );
    }

    #[test]
    #[ignore = "requires the explicitly supplied verified Kokoro archive"]
    fn real_kokoro_worker_measures_cold_warm_and_voices() {
        let archive = std::env::var_os("AGENT_KOKORO_FIXTURE_ARCHIVE").expect("fixture archive");
        let archive = File::open(archive).unwrap();
        let cancel = Cancellation::default();
        let start = Instant::now();
        let mut tick = || Ok(());
        let assets = KokoroAssets::prepare(archive, &cancel).unwrap();
        let preparation = start.elapsed();
        let mut worker = KokoroProcess::start(&assets, &cancel, &mut tick).unwrap();
        let ready = start.elapsed();
        eprintln!(
            "asset_prepare_ms={} isolated_worker_ready_ms={}",
            preparation.as_millis(),
            (ready - preparation).as_millis()
        );
        let english = "A small green bird sat beside the quiet garden wall.";
        let mut previous = Zeroizing::new(Vec::new());
        for (voice, lang, text, rate) in [
            ("af_maple", "en", english, 1.0),
            ("af_sol", "en", english, 1.0),
            ("af_sol", "en", english, 1.5),
        ] {
            let began = Instant::now();
            let output = worker
                .synthesize(Invocation::new(
                    SynthesisInput {
                        text: Classified::from_source(Zeroizing::new(text.into()), SYSTEM_TEXT),
                        language: lang.into(),
                        voice: voice.into(),
                        rate,
                    },
                    cancel.clone(),
                ))
                .unwrap();
            let synthesis = began.elapsed();
            let seconds = output.samples.len() as f64 / f64::from(output.format.sample_rate);
            let loud = output
                .samples
                .iter()
                .filter(|value| value.unsigned_abs() > 128)
                .count();
            assert!(seconds > 0.5 && loud > 2_000);
            assert_ne!(&*output.samples, &*previous);
            if rate > 1.0 {
                assert!(output.samples.len() < previous.len());
            }
            previous = output.samples;
            let pid = worker._child.0.id();
            let rss = std::fs::read_to_string(format!("/proc/{pid}/status")).unwrap();
            let peak = rss
                .lines()
                .find(|line| line.starts_with("VmHWM:"))
                .unwrap_or("VmHWM unavailable");
            eprintln!(
                "voice={voice} rate={rate} synthesis_ms={} audio_s={seconds:.3} rtf={:.3} {peak}",
                synthesis.as_millis(),
                synthesis.as_secs_f64() / seconds
            );
        }
        eprintln!("archive_prepare_and_worker_ready_ms={}", ready.as_millis());

        let interrupted = Cancellation::default();
        let signal = interrupted.clone();
        let stop = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(25));
            signal.cancel();
        });
        let began = Instant::now();
        let result = worker.synthesize(Invocation::new(SynthesisInput {
            text: Classified::from_source(Zeroizing::new("This longer sentence tests a cancellation signal while the native speech inference is busy with a request containing several different English words.".into()), SYSTEM_TEXT),
            language: "en".into(),
            voice: "af_maple".into(),
            rate: 0.75,
        }, interrupted));
        drop(worker);
        assert!(matches!(result, Err(error) if error.code == ErrorCode::Cancelled));
        eprintln!("cancel_request_and_reap_ms={}", began.elapsed().as_millis());
        stop.join().unwrap();
    }
}
