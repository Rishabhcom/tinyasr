#include <stdio.h>
#include <stdlib.h>
#include "tinyasr.h"

int main(int argc, char **argv) {
    if (argc < 5) {
        fprintf(stderr, "Usage: %s <model.tzf> <silero_vad.onnx> <lang> <audio_16k_f32le.raw> [threads]\n", argv[0]);
        return 1;
    }

    const char *asr_path = argv[1];
    const char *vad_path = argv[2];
    const char *lang     = argv[3];
    const char *raw_path = argv[4];
    int threads          = (argc >= 6) ? atoi(argv[5]) : 4;

    char err[512] = {0};
    tinyasr_models *models = tinyasr_load_file(asr_path, vad_path, err, sizeof(err));
    if (!models) {
        fprintf(stderr, "Model load error: %s\n", err);
        return 1;
    }

    if (threads > 1) {
        tinyasr_set_threads(models, (size_t)threads);
    }

    // beam = 0 uses default beam width 4
    tinyasr_file *f = tinyasr_file_new(models, lang, 0, err, sizeof(err));
    if (!f) {
        fprintf(stderr, "Session error: %s\n", err);
        tinyasr_free(models);
        return 1;
    }

    FILE *fp = fopen(raw_path, "rb");
    if (!fp) {
        perror("Failed to open audio file");
        tinyasr_file_free(f);
        tinyasr_free(models);
        return 1;
    }

    float buf[16000]; // 1 second of 16 kHz mono float32 audio
    size_t n;
    while ((n = fread(buf, sizeof(float), 16000, fp)) > 0) {
        if (tinyasr_file_push(f, buf, n) != 0) break;
        const char *json;
        while ((json = tinyasr_file_next(f)) != NULL) {
            printf("%s\n", json);
        }
    }
    fclose(fp);

    tinyasr_file_finish(f);
    const char *json;
    while ((json = tinyasr_file_next(f)) != NULL) {
        printf("%s\n", json);
    }

    tinyasr_file_free(f);
    tinyasr_free(models);
    return 0;
}
