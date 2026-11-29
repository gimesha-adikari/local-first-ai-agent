//! Local Whisper in its own address space. GGML is linked here independently
//! of the desktop's llama.cpp build.

#[cfg(target_os = "linux")]
fn main() {
    use std::io::{self, Read, Write};

    use agent_core::audio::{
        MAX_SPEECH_REPLY, MAX_SPEECH_SAMPLES, MAX_TRANSCRIPT_BYTES, RecognizedSegment, SPEECH_RATE,
        WindowSpeech,
    };
    use whisper_rs::{FullParams, SamplingStrategy, WhisperContext, WhisperContextParameters};
    use zeroize::Zeroizing;

    fn run() -> Result<(), Box<dyn std::error::Error>> {
        let mut args = std::env::args().skip(1);
        let language = args.next().ok_or("missing language")?;
        let live = args.next().as_deref() == Some("live");
        let language = if language == "auto" {
            None
        } else if language.len() <= 3
            && language.bytes().all(|b| b.is_ascii_lowercase())
            && whisper_rs::get_lang_id(&language).is_some()
        {
            Some(language.as_str())
        } else {
            return Err("invalid language".into());
        };
        whisper_rs::install_logging_hooks();
        let mut context = WhisperContextParameters::default();
        context.use_gpu(false);
        // The host opens and validates the file before passing fd 3.
        let model = WhisperContext::new_with_params("/proc/self/fd/3", context)?;
        let mut state = model.create_state()?;
        let mut input = io::stdin().lock();
        let mut output = io::stdout().lock();

        loop {
            let mut header = [0; 4];
            if input.read(&mut header[..1])? == 0 {
                return Ok(());
            }
            input.read_exact(&mut header[1..])?;
            let size = u32::from_le_bytes(header) as usize;
            if !(SPEECH_RATE / 2..=MAX_SPEECH_SAMPLES * 2).contains(&size)
                || !size.is_multiple_of(2)
            {
                return Err("invalid audio length".into());
            }
            let mut bytes = Zeroizing::new(vec![0; size]);
            input.read_exact(&mut bytes)?;
            let pcm = Zeroizing::new(
                bytes
                    .as_chunks::<2>()
                    .0
                    .iter()
                    .map(|sample| f32::from(i16::from_le_bytes(*sample)) / 32768.0)
                    .collect::<Vec<_>>(),
            );
            drop(bytes);

            let mut params = FullParams::new(SamplingStrategy::Greedy { best_of: 1 });
            params.set_n_threads(
                std::thread::available_parallelism().map_or(1, |n| n.get().min(3)) as i32,
            );
            params.set_language(language);
            params.set_no_context(true);
            params.set_print_progress(false);
            params.set_print_realtime(false);
            params.set_print_timestamps(false);
            if live {
                // 20 ms encoder frames, with silence padding at the end.
                // Keep context far below the default 30 seconds for short windows.
                let frames = pcm.len().div_ceil(SPEECH_RATE / 50);
                params.set_audio_ctx((frames + 64).clamp(128, 1500) as i32);
            }
            state.full(params, &pcm)?;
            drop(pcm);

            let mut segments = Vec::new();
            let mut text_bytes = 0;
            for segment in state.as_iter() {
                let value = segment.to_str_lossy()?;
                let value = value.trim();
                let annotation = (value.starts_with('[') && value.ends_with(']'))
                    || (value.starts_with('(') && value.ends_with(')'))
                    || (value.starts_with('*') && value.ends_with('*'));
                if value.is_empty() || annotation || segment.no_speech_probability() > 0.6 {
                    continue;
                }
                text_bytes += value.len() + usize::from(!segments.is_empty());
                if text_bytes > MAX_TRANSCRIPT_BYTES || segments.len() == 64 {
                    return Err("transcript exceeds limit".into());
                }
                segments.push(RecognizedSegment {
                    start_ms: segment.start_timestamp().max(0) as u64 * 10,
                    end_ms: segment.end_timestamp().max(0) as u64 * 10,
                    text: value.to_owned(),
                });
            }
            let detected = language
                .or_else(|| whisper_rs::get_lang_str(state.full_lang_id_from_state()))
                .unwrap_or("und")
                .to_owned();
            let reply = Zeroizing::new(serde_json::to_vec(&WindowSpeech {
                language: detected,
                segments,
            })?);
            if reply.len() > MAX_SPEECH_REPLY {
                return Err("response exceeds limit".into());
            }
            output.write_all(&(reply.len() as u32).to_le_bytes())?;
            output.write_all(&reply)?;
            output.flush()?;
        }
    }

    if run().is_err() {
        std::process::exit(1);
    }
}

#[cfg(not(target_os = "linux"))]
fn main() {
    std::process::exit(1);
}
