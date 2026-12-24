// A single-image, non-causal EmbeddingGemma 2 sequence. The caller keeps the
// text model alive and serializes use of this context. Errors are static strings.
#include "llama.h"
#include "../src/llama-ext.h"
#include "mtmd.h"

#include <cmath>
#include <cstring>
#include <memory>
#include <mutex>

// Keep in sync with NativeResult in vision.rs. Only backend failures can
// replace the shared GPU model with a CPU model.
struct zg_vision_result {
    const char * error;
    enum Kind : uint32_t { Internal = 0, Input = 1, Backend = 2 } kind;
};

struct zg_vision {
    std::unique_ptr<mtmd_context, decltype(&mtmd_free)> encoder{nullptr, mtmd_free};
    std::unique_ptr<llama_context, decltype(&llama_free)> context{nullptr, llama_free};
    size_t input_dim;
    size_t output_dim;
};

extern "C" zg_vision_result zg_vision_create(llama_model * model, const char * mmproj,
                                        int32_t threads, bool gpu, zg_vision ** out) noexcept try {
    if (!out) return {"Missing vision context destination", zg_vision_result::Internal};
    *out = nullptr;
    if (!model || !mmproj || threads < 1) return {"Invalid vision context parameters", zg_vision_result::Internal};
    char arch[64] = {};
    if (llama_model_meta_val_str(model, "general.architecture", arch, sizeof(arch)) < 0 ||
        std::strcmp(arch, "gemma-embedding2") != 0) {
        return {"Expected an EmbeddingGemma 2 model", zg_vision_result::Internal};
    }
    // The projector logs directly to stderr by default. Install its private
    // callback once before any encoder starts; leave llama's logger alone.
    static std::once_flag log_once;
    std::call_once(log_once, [] {
        mtmd_log_set([](ggml_log_level, const char *, void *) {}, nullptr);
    });
    auto state = std::make_unique<zg_vision>();
    auto params = mtmd_context_params_default();
    params.use_gpu = gpu;
    if (gpu) {
        // load_gpu_model pins a single device. A null mtmd device would
        // independently choose the first GPU in the registry.
        params.device = llama_model_get_device(model, 0);
        if (!params.device) return {"Missing vision GPU device", zg_vision_result::Backend};
    }
    params.n_threads = threads;
    params.warmup = false;
    // Limit the visual part of the sequence, leaving room for text markers.
    params.image_max_tokens = 280;
    state->encoder.reset(mtmd_init_from_file(mmproj, model, params));
    // mtmd cannot distinguish a bad projector from GPU initialization
    // failure. Retry only the projector, keeping the loaded text model.
    if (!state->encoder && gpu) {
        params.use_gpu = false;
        params.device = nullptr;
        state->encoder.reset(mtmd_init_from_file(mmproj, model, params));
    }
    if (!state->encoder || !mtmd_support_vision(state->encoder.get()) ||
        mtmd_decode_use_mrope(state->encoder.get())) {
        return {"Invalid EmbeddingGemma 2 vision projector", zg_vision_result::Internal};
    }
    // The complete image and its special tokens must fit one physical batch.
    auto cfg = llama_context_default_params();
    cfg.n_ctx = cfg.n_batch = cfg.n_ubatch = 512;
    cfg.n_seq_max = 1;
    cfg.n_threads = cfg.n_threads_batch = threads;
    cfg.kv_unified = true;
    cfg.embeddings = true;
    cfg.pooling_type = LLAMA_POOLING_TYPE_MEAN;
    state->context.reset(llama_init_from_model(model, cfg));
    if (!state->context) return {"Cannot create the vision embedding context", zg_vision_result::Backend};
    state->input_dim = llama_model_n_embd_inp(model);
    state->output_dim = llama_model_n_embd_out(model);
    *out = state.release();
    return {};
} catch (...) {
    return {"Cannot load the vision encoder", zg_vision_result::Internal};
}

extern "C" void zg_vision_free(zg_vision * state) noexcept {
    delete state;
}

extern "C" zg_vision_result zg_vision_embed(zg_vision * state, const uint8_t * rgb, size_t rgb_len,
                                       uint32_t width, uint32_t height,
                                       float * output, size_t output_len) noexcept try {
    if (!state || !rgb || !width || !height || width > 16384 || height > 16384 ||
        rgb_len != size_t(width) * height * 3 || !output || output_len != state->output_dim) {
        return {"Invalid RGB image or output dimensions", zg_vision_result::Input};
    }
    auto * encoder = state->encoder.get();
    auto * ctx = state->context.get();
    std::unique_ptr<mtmd_bitmap, decltype(&mtmd_bitmap_free)> bitmap(
        mtmd_bitmap_init(width, height, rgb), mtmd_bitmap_free);
    std::unique_ptr<mtmd_input_chunks, decltype(&mtmd_input_chunks_free)> chunks(
        mtmd_input_chunks_init(), mtmd_input_chunks_free);
    if (!bitmap || !chunks) return {"Cannot allocate image inputs", zg_vision_result::Internal};
    const mtmd_input_part part{nullptr, bitmap.get()};
    const mtmd_input_part * parts[] = {&part};
    if (mtmd_tokenize_from_parts(encoder, chunks.get(), parts, 1, true) != 0) {
        return {"Image preprocessing failed", zg_vision_result::Input};
    }
    bitmap.reset();
    if (auto * memory = llama_get_memory(ctx)) llama_memory_clear(memory, true);
    std::unique_ptr<llama_batch_ext, decltype(&llama_batch_ext_free)> batch(
        llama_batch_ext_init(ctx), llama_batch_ext_free);
    if (!batch) return {"Cannot allocate an embedding batch", zg_vision_result::Internal};
    size_t position = 0;
    bool has_image = false;
    const size_t limit = llama_n_ubatch(ctx);
    for (size_t i = 0; i < mtmd_input_chunks_size(chunks.get()); ++i) {
        const auto * chunk = mtmd_input_chunks_get(chunks.get(), i);
        if (!chunk) return {"Missing image input chunk", zg_vision_result::Internal};
        size_t count = mtmd_input_chunk_get_n_tokens(chunk);
        if (count > limit - position) return {"Image exceeds the embedding context", zg_vision_result::Input};
        const llama_token * tokens = nullptr;
        const float * rows = nullptr;
        if (mtmd_input_chunk_get_type(chunk) == MTMD_INPUT_CHUNK_TYPE_TEXT) {
            tokens = mtmd_input_chunk_get_tokens_text(chunk, &count);
            if (!tokens && count) return {"Missing image boundary tokens", zg_vision_result::Internal};
        } else if (mtmd_input_chunk_get_type(chunk) == MTMD_INPUT_CHUNK_TYPE_IMAGE && !has_image) {
            if (!count) return {"No vision tokens in image", zg_vision_result::Input};
            if (mtmd_encode_chunk(encoder, chunk) != 0) return {"Image encoding failed", zg_vision_result::Backend};
            rows = mtmd_get_output_embd(encoder);
            if (!rows) return {"Image encoder returned no rows", zg_vision_result::Backend};
            // Rows are borrowed from the encoder until its next call.
            has_image = true;
        } else {
            return {"Expected a single image", zg_vision_result::Input};
        }
        for (size_t j = 0; j < count; ++j, ++position) {
            int32_t index = tokens
                ? llama_batch_ext_add_token(batch.get(), 0, tokens[j])
                : llama_batch_ext_add_embd(batch.get(), 0,
                    {rows + j * state->input_dim, 1, state->input_dim});
            const llama_pos pos = static_cast<llama_pos>(position);
            if (index < 0 || !llama_batch_ext_set_pos(batch.get(), index, &pos) ||
                !llama_batch_ext_set_output_embd(batch.get(), index, true)) {
                return {"Unable to add input to the image embedding batch", zg_vision_result::Internal};
            }
        }
    }
    if (!has_image) return {"No vision tokens in the embedding batch", zg_vision_result::Input};
    if (llama_process(ctx, LLAMA_PROCESS_TYPE_ENCODE, batch.get()) != 0) {
        return {"Image embedding inference failed", zg_vision_result::Backend};
    }
    const float * pooled = llama_get_embeddings_seq(ctx, 0);
    if (!pooled) return {"Image embedding missing", zg_vision_result::Backend};
    double norm2 = 0;
    for (size_t i = 0; i < output_len; ++i) norm2 += double(pooled[i]) * pooled[i];
    if (!(norm2 > 0) || !std::isfinite(norm2)) return {"Invalid image embedding", zg_vision_result::Backend};
    const double norm = std::sqrt(norm2);
    for (size_t i = 0; i < output_len; ++i) output[i] = static_cast<float>(pooled[i] / norm);
    return {};
} catch (...) {
    return {"Native image embedding failed", zg_vision_result::Internal};
}
