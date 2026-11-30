# Stage 06-B2 local voice

In Chat, open **Voice conversation**, select a microphone and a mode, then
press **Start** and confirm. The focused main window shows the microphone
indicator before capture begins. Rust reuses the caption visibility and
heartbeat checks, including X11 occlusion validation, and supervises a
Stage 06-A Audio lease. The session ends on Stop, indicator loss, suspend,
source loss, failure, two minutes of listening without speech, or the
ten-minute lease deadline. Starting again requires a new confirmation.

Fixed-frame RMS voice activity detection runs at 48 kHz mono. The defaults
are 20 ms frames, RMS 350 in signed 16-bit PCM units, a 60 ms onset, 180 ms
minimum voiced audio, 240 ms of pre-roll, 600 ms of ending silence and a 15 s
recording cap. The detector is project code under Apache-2.0. It uses the
existing dependency tree and runs without a VAD model.

Each accepted turn reserves the engine operation gate and the voice-inference
slot through Whisper, local Chat generation, Kokoro synthesis, playback and
the final SQLite write. Both reservations release between turns. A busy gate
ends the session with a visible message. The Chat path uses the loaded local GGUF, the conversation's instructions and context,
and a 256-token response cap. An empty Chat gets a conversation on its first
recognized turn. Kokoro processes complete sentences while text streams and
begins playback with the first synthesized sentence. Audio stays in bounded
native buffers. Chat saves the transcript and reply. The session receipt
stays in memory and contains the mode, user-gesture start reason, typed
terminal reason, counts, elapsed time and on-device processing metadata.

Speakers mode skips microphone PCM reads while a turn is running. Use
**Interrupt** or **Alt+Shift+I** in the focused window. Headphones mode also
accepts a spoken interruption during playback and keeps that speech for the
next turn. Interrupt cancels decoding and synthesis, flushes playback and
saves the text received so far as interrupted. There is no echo cancellation.
Kokoro output uses an English voice.

## Verification

The release-profile fixture ran on the six-core i5-8500 under normal GNOME
Wayland desktop load (one-minute load average 1.95, CPU governor
`powersave`). It fed synthesized speech into a virtual PipeWire
microphone and measured the separate virtual playback monitor.

| Turn | End of speech → transcript | → first LLM token | → first output PCM | Interrupt → monitor silence |
| --- | ---: | ---: | ---: | ---: |
| Short reply, completed | 1.77 s | 2.13 s | 5.89 s | |
| Longer reply, Speakers button | 1.88 s | 2.51 s | 14.14 s | 101 ms |
| Longer reply, Headphones speech | 1.78 s | 2.39 s | 13.93 s | 117 ms |

These are individual turns. End of speech is estimated from the detector's
last voiced frame. The output and silence figures use 20 ms monitor windows.
Both interrupted replies saved their partial text and recorded cancelled
decodes. The headphone utterance started the next turn. The fixture also
checked gate contention, the missing-Kokoro message and terminal revocation.

The fixture used Whisper Base, LFM2.5-1.2B-Instruct Q4_K_M and four existing
Kokoro runtime files whose sizes and SHA-256 hashes match the pinned
manifest. The full Kokoro archive preparation and first-use cost were
outside this run. Physical microphones, acoustic echo and real-room
behavior remain unmeasured.

## Voice inference threads (06-B2d)

Local voice turns evaluate the prompt on four threads and decode tokens on
two. Typed Chat keeps the loaded model's CPU thread setting for both, and
Kokoro stays at four threads. The voice values are fixed, so they apply
whatever that setting is.

The values come from the 06-B2c contention experiment on the i5-8500 with
LFM2.5-1.2B Q4_K_M. In its headless runs (medians, n=3), going from
four/four to four/two prompt/decode threads beside Kokoro changed Kokoro's
real-time factor from 1.47 to 1.18 and decoding during speech from 6.0 to
21.0 tokens/s. The first token of a 1078-token prompt took 6.65 s and
6.67 s. In the real app, speaking whole sentences, median first audio of a
long reply was 14.53 s (n=9) before and 12.62 s (n=4) with the split.
Silences remained. These are small samples from one CPU and one model.

A real-model check of the implemented path without Kokoro (1011-token prompt,
128 output tokens, four alternating runs) read CPU time over wall time. It was
3.8–4.0 during prompt evaluation in both configurations, and during decoding
3.4–3.9 for typed Chat against 1.99 for voice. Median decoding alone was
about 28 tokens/s against 23, so the split decodes more slowly until
synthesis starts. The real-app voice fixture was not rerun on this change.

## Speech fixes

Accented Latin letters are read as their plain letters, so a name such as
"Île" no longer stops the voice. Each segment may take 60 s to synthesize.

In voice conversation, a segment with words the English voice can't read is
skipped. Its text stays visible with the notice "Part of this reply could not
be read aloud.", later segments are spoken, the session continues and the
receipt counts the skipped segment. Other synthesis failures still end the
session.

Read aloud and interpretation playback share the accent folding and the 60 s
limit. Text they can't read behaves as it did before.

## Short voice replies

A voice turn appends this after the conversation's instructions:

> Speak briefly. Give the direct answer in one to three short sentences, with
> no lists, markdown, headings or URLs. If more detail would help, offer it in
> a few words instead of giving it. When the user asks for more, share new
> facts in a few plain sentences.

Its generation cap is 120 tokens, replacing the 256 given above. Typed Chat
and Read aloud are unchanged, and the instruction adds no receipt source.

When a reply reaches the cap, speech stops after the last complete sentence; a
reply without one is spoken whole. Periods in decimals, common titles and
abbreviations, initials and list numbers don't end a sentence. The saved and
on-screen text stay as generated. The cap is known only when generation ends,
so text already queued for speech stays queued: the streaming splitter still
breaks after "Dr. " and inside a sentence longer than 180 characters. A spoken
reply keeps no continuation state, so Continue is not offered for it:
continuing would rebuild the prompt without the voice instruction.

The cap leaves room for an answer several sentences long. In earlier runs
speech averaged 15 characters a second and replies 5 characters a token. Two
replies forced to the cap held 34 and 36 s of speech and took 42 s from first
to last audio; 256-token replies below held about 70 s.

### Wording

The wording was chosen on LFM2.5-1.2B Q4_K_M outside the app, with six
questions at temperature 0 (once) and 0.7 (three seeds). The final text stayed
within three sentences in all 24 samples and never offered more detail. A first
wording that quoted an example offer added an offer to all 20 first-turn
samples, ran to six sentences, and in the app lengthened "What is the capital of
France?" from one spoken sentence to three or four. In the app, the follow-up
"Can you tell me more about that?" drew two or three sentences, shorter than
the first answer (27 and 34 tokens against 49, n=2). Other models were not
tried.

### Measurements

The real-app voice fixture ran `6d249e4` and this change alternately on the
i5-8500, with the opening cut absent from both, 4/2 voice threads, temperature
0, no conversation instructions, Whisper Base, synthetic speech and virtual
PipeWire routes. Medians with ranges, n=3. Silences are monitor gaps over
400 ms between first and last audio.

| Measure | Capital, before | Capital, after | "Tell me about Paris.", before | after |
| --- | ---: | ---: | ---: | ---: |
| End of speech → first token | 1.98 s (1.97–1.98) | 2.38 s (2.38–2.39) | 1.97 s (1.95–1.97) | 2.32 s (2.31–2.34) |
| End of speech → first audio | 5.65 s (5.65–5.65) | 5.73 s (5.69–5.82) | 11.69 s (11.01–13.66) | 9.22 s (9.05–9.33) |
| First → last audio | 1.64 s (1.64–1.64) | 1.64 s (1.56–1.64) | 96.5 s (93.2–99.1) | 15.4 s (13.8–17.9) |
| Silences, count | 0 | 0 | 10 (7–10) | 1 (1–1) |
| Silences, total | 0 s | 0 s | 27.2 s (26.1–28.5) | 2.2 s (2.2–4.1) |
| Reply tokens | 9 | 7 | 256 | 43 (43–50) |
| Speech ended on a complete sentence | 3 of 3 | 3 of 3 | 0 of 3 | 3 of 3 |

The instruction adds about 66 prompt tokens, and the first token arrived about
0.35–0.4 s later. The shorter Paris reply has less silence because there is
less of it; one pause of 2.2–4.1 s remained, and synthesis speed is unchanged.
The third "before" Paris run played its whole reply and then stopped with "The
microphone indicator is no longer visible"; its values are included and the
cause was not examined.

## Opening cut: evaluated and not adopted

The 06-B2b experiment started speech on a shorter piece of a long first
sentence. It was never committed. 06-B2h compared it on and off with short
voice replies (two questions, three completed runs per cell, headless real
app, i5-8500):

- The cut engaged on only one of the two questions. On the other, every first
  sentence was under its length threshold.
- Where it engaged, speech started 2.25 s sooner (median).
- Silences grew: median total 7.40 s against 2.52 s, and median longest 7.40 s
  against 2.11 s.

This is weak evidence: one engaging question, small samples, silence ranges
that overlap in part and replies that differed between runs. The owner dropped
the change. Speech still starts with the first whole sentence. The discarded
diff is in `agent-wip-backup-06b2/06b2b-final/` and the measurements are in
`agent-measure-evidence-06b2h/`, both beside the repository.
