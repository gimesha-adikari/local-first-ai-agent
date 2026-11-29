//! Local Whisper in its own address space. GGML is linked here independently
//! of the desktop's llama.cpp build.

#[cfg(target_os = "linux")]
fn main() {
    use std::io::{self, Read, Write};

    use agent_core::audio::{
        MAX_SPEECH_REPLY, MAX_SPEECH_SAMPLES, MAX_TRANSCRIPT_BYTES, RecognizedSegment,
        SPEECH_PREVIEW_FLAG, SPEECH_RATE, WindowSpeech,
    };
    use whisper_rs::{FullParams, SamplingStrategy, WhisperContext, WhisperContextParameters};
    use zeroize::Zeroizing;

    fn params(threads: usize, language: Option<&str>) -> FullParams<'_, 'static> {
        let mut params = FullParams::new(SamplingStrategy::Greedy { best_of: 1 });
        params.set_n_threads(threads as i32);
        params.set_language(language);
        params.set_no_context(true);
        params.set_print_progress(false);
        params.set_print_realtime(false);
        params.set_print_timestamps(false);
        params
    }

    fn run() -> Result<(), Box<dyn std::error::Error>> {
        let mut args = std::env::args().skip(1);
        let language = args.next().ok_or("missing language")?;
        let mode = args.next();
        let progressive = mode.as_deref() == Some("progressive");
        let live = progressive || mode.as_deref() == Some("live");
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
        let threads = std::thread::available_parallelism().map_or(1, |n| n.get().min(3));
        let mut candidate = None;
        let mut stable = None;

        if progressive {
            if language.is_none() {
                // Whisper auto-detection runs before applying the request's
                // context. Prime the resident state with a compact context
                // before processing any real audio.
                let mut warm = params(threads, Some("en"));
                warm.set_audio_ctx(160);
                state.full(warm, &[0.0; SPEECH_RATE / 4])?;
            }
            output.write_all(b"R")?;
            output.flush()?;
        }

        loop {
            let mut header = [0; 4];
            if input.read(&mut header[..1])? == 0 {
                return Ok(());
            }
            input.read_exact(&mut header[1..])?;
            let mut size = u32::from_le_bytes(header);
            let provisional = progressive && size & SPEECH_PREVIEW_FLAG != 0;
            if provisional {
                size &= !SPEECH_PREVIEW_FLAG;
            }
            let size = size as usize;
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

            let identified = if progressive && language.is_none() && stable.is_none() {
                state.pcm_to_mel(&pcm, threads)?;
                let (id, probabilities) = state.lang_detect(0, threads)?;
                whisper_rs::get_lang_str(id).zip(probabilities.get(id as usize).copied())
            } else {
                None
            };
            let selected = language.or(stable).or(identified.map(|(code, _)| code));
            let mut params = params(threads, selected);
            if provisional {
                // Short prefixes often trigger several expensive fallback
                // decodes. Reserve those retries for the final window.
                params.set_temperature_inc(0.0);
            }
            if live {
                // 20 ms encoder frames, with silence padding at the end.
                // Keep context far below the default 30 seconds for short windows.
                let frames = pcm.len().div_ceil(SPEECH_RATE / 50);
                params.set_audio_ctx((frames + 64).clamp(128, 1500) as i32);
            }
            state.full(params, &pcm)?;
            let sample_count = pcm.len();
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
            let detected = selected
                .or_else(|| whisper_rs::get_lang_str(state.full_lang_id_from_state()))
                .unwrap_or("und");
            if let Some((code, confidence)) = identified {
                let evidence = (confidence >= 0.50 && !segments.is_empty()).then_some(code);
                if evidence.is_some()
                    && candidate == evidence
                    && sample_count >= SPEECH_RATE * 17 / 10
                {
                    stable = evidence;
                }
                candidate = evidence;
            }
            let reply = Zeroizing::new(serde_json::to_vec(&WindowSpeech {
                language: detected.to_owned(),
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
