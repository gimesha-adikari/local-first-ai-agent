// SPDX-License-Identifier: Apache-2.0
// A bounded, private socket protocol for the pinned sherpa-onnx C API.
#define _DEFAULT_SOURCE
#include "sherpa-onnx/c-api/c-api.h"
#include <math.h>
#include <stdint.h>
#include <stdio.h>
#include <string.h>
#include <sys/prctl.h>

#define SAMPLE_RATE 24000
#define MAX_SAMPLES (30 * SAMPLE_RATE)
#define MAX_TEXT_BYTES (180 * 4)
#define CPU_THREADS 4

// This runtime is built for Linux x86-64 (little endian).
typedef struct {
  uint32_t bytes;
  int32_t speaker;
  float speed;
} Request;

static int transfer_samples(const SherpaOnnxGeneratedAudio *audio) {
  if (audio == NULL || audio->sample_rate != SAMPLE_RATE ||
      audio->n <= 0 || audio->n > MAX_SAMPLES || audio->samples == NULL) {
    return 0;
  }
  uint32_t count = (uint32_t)audio->n;
  if (fwrite(&count, sizeof(count), 1, stdout) != 1) {
    return 0;
  }

  int16_t pcm[1024];
  for (uint32_t offset = 0; offset < count;) {
    uint32_t length = count - offset;
    if (length > 1024) {
      length = 1024;
    }
    for (uint32_t i = 0; i < length; ++i) {
      float value = audio->samples[offset + i];
      if (!isfinite(value)) {
        explicit_bzero(pcm, sizeof(pcm));
        return 0;
      }
      pcm[i] = (int16_t)(fmaxf(-1.0f, fminf(1.0f, value)) * 32767.0f);
    }
    size_t written = fwrite(pcm, sizeof(*pcm), length, stdout);
    explicit_bzero(pcm, sizeof(pcm));
    if (written != length) {
      return 0;
    }
    offset += length;
  }
  return fflush(stdout) == 0;
}

int main(int argc, char **argv) {
  const char *version = SherpaOnnxGetVersionStr();
  if (argc == 2 && strcmp(argv[1], "--version") == 0) {
    return puts(version) == EOF;
  }
  if (argc != 5 || strcmp(version, "2.0.3") != 0 ||
      prctl(PR_SET_DUMPABLE, 0, 0, 0, 0) != 0) {
    return 1;
  }

  SherpaOnnxOfflineTtsConfig config = {0};
  config.model.kokoro.model = argv[1];
  config.model.kokoro.voices = argv[2];
  config.model.kokoro.tokens = argv[3];
  config.model.kokoro.lexicon = argv[4];
  config.model.provider = "cpu";
  config.model.num_threads = CPU_THREADS;
  config.max_num_sentences = 1;
  const SherpaOnnxOfflineTts *tts = SherpaOnnxCreateOfflineTts(&config);
  if (tts == NULL || SherpaOnnxOfflineTtsSampleRate(tts) != SAMPLE_RATE ||
      SherpaOnnxOfflineTtsNumSpeakers(tts) != 103) {
    return 1;
  }
  if (fwrite("KOK1", 1, 4, stdout) != 4 || fflush(stdout) != 0) {
    return 1;
  }

  int status = 0;
  Request request;
  while (fread(&request, sizeof(request), 1, stdin) == 1) {
    char text[MAX_TEXT_BYTES + 1];
    if (!request.bytes || request.bytes > MAX_TEXT_BYTES ||
        (request.speaker != 0 && request.speaker != 1) ||
        !isfinite(request.speed) || request.speed < 0.75f || request.speed > 1.5f ||
        fread(text, 1, request.bytes, stdin) != request.bytes) {
      explicit_bzero(text, sizeof(text));
      status = 1;
      break;
    }
    text[request.bytes] = 0;
    SherpaOnnxGenerationConfig generation = {0};
    generation.sid = request.speaker;
    generation.speed = request.speed;
    generation.silence_scale = 0.15f;
    const SherpaOnnxGeneratedAudio *audio =
        SherpaOnnxOfflineTtsGenerateWithConfig(tts, text, &generation, NULL, NULL);
    explicit_bzero(text, sizeof(text));
    int transferred = transfer_samples(audio);
    if (audio != NULL) {
      SherpaOnnxDestroyOfflineTtsGeneratedAudio(audio);
    }
    if (!transferred) {
      status = 1;
      break;
    }
  }
  SherpaOnnxDestroyOfflineTts(tts);
  return status;
}
