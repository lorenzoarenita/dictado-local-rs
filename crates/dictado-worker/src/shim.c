#include <stdlib.h>
#include <string.h>
#include "sherpa-onnx/c-api/c-api.h"

void *dictado_create_parakeet(
    const char *encoder,
    const char *decoder,
    const char *joiner,
    const char *tokens,
    int32_t threads
) {
    SherpaOnnxOfflineRecognizerConfig cfg;
    memset(&cfg, 0, sizeof(cfg));
    cfg.feat_config.sample_rate = 16000;
    cfg.feat_config.feature_dim = 80;
    cfg.model_config.transducer.encoder = encoder;
    cfg.model_config.transducer.decoder = decoder;
    cfg.model_config.transducer.joiner = joiner;
    cfg.model_config.tokens = tokens;
    cfg.model_config.num_threads = threads > 0 ? threads : 4;
    cfg.model_config.provider = "cpu";
    cfg.model_config.debug = 0;
    cfg.model_config.model_type = "nemo_transducer";
    cfg.decoding_method = "greedy_search";
    cfg.max_active_paths = 4;
    return (void *)SherpaOnnxCreateOfflineRecognizer(&cfg);
}

void *dictado_create_canary(
    const char *encoder,
    const char *decoder,
    const char *tokens,
    const char *lang,
    int32_t threads
) {
    SherpaOnnxOfflineRecognizerConfig cfg;
    memset(&cfg, 0, sizeof(cfg));
    cfg.feat_config.sample_rate = 16000;
    cfg.feat_config.feature_dim = 80;
    cfg.model_config.canary.encoder = encoder;
    cfg.model_config.canary.decoder = decoder;
    cfg.model_config.canary.src_lang = lang && lang[0] ? lang : "es";
    cfg.model_config.canary.tgt_lang = lang && lang[0] ? lang : "es";
    cfg.model_config.canary.use_pnc = 1;
    cfg.model_config.tokens = tokens;
    cfg.model_config.num_threads = threads > 0 ? threads : 4;
    cfg.model_config.provider = "cpu";
    cfg.model_config.debug = 0;
    cfg.decoding_method = "greedy_search";
    return (void *)SherpaOnnxCreateOfflineRecognizer(&cfg);
}

char *dictado_transcribe(
    void *rec_ptr,
    int32_t sample_rate,
    const float *samples,
    int32_t n
) {
    if (!rec_ptr || !samples || n <= 0) {
        return NULL;
    }
    const SherpaOnnxOfflineRecognizer *rec = (const SherpaOnnxOfflineRecognizer *)rec_ptr;
    const SherpaOnnxOfflineStream *stream = SherpaOnnxCreateOfflineStream(rec);
    if (!stream) {
        return NULL;
    }
    SherpaOnnxAcceptWaveformOffline(stream, sample_rate, samples, n);
    SherpaOnnxDecodeOfflineStream(rec, stream);
    const SherpaOnnxOfflineRecognizerResult *res = SherpaOnnxGetOfflineStreamResult(stream);
    char *copy = NULL;
    if (res && res->text) {
        copy = strdup(res->text);
    }
    if (res) {
        SherpaOnnxDestroyOfflineRecognizerResult(res);
    }
    SherpaOnnxDestroyOfflineStream(stream);
    return copy;
}

void dictado_free_str(char *s) {
    if (s) {
        free(s);
    }
}

void dictado_destroy(void *rec_ptr) {
    if (rec_ptr) {
        SherpaOnnxDestroyOfflineRecognizer((const SherpaOnnxOfflineRecognizer *)rec_ptr);
    }
}
