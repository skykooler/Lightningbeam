#pragma once

#include <stddef.h>

#ifdef __cplusplus
extern "C" {
#endif

#ifdef _MSC_VER
#define NA_EXTERN extern __declspec(dllexport)
#else
#define NA_EXTERN extern
#endif

// Lightningbeam override of upstream NeuralAudioCApi.h.
// Differences from upstream:
//  - No explicit loader object: a single process-wide loader is used internally.
//  - CreateModelFromFile takes `const char*` on non-Windows (wchar_t* on Windows).
//  - Returns NULL on load failure instead of a wrapper around a null model.
//  - Exposes A2 quality scaling.

struct NeuralModel;

#ifdef _WIN32
NA_EXTERN NeuralModel* CreateModelFromFile(const wchar_t* modelPath);
#else
NA_EXTERN NeuralModel* CreateModelFromFile(const char* modelPath);
#endif

NA_EXTERN void DeleteModel(NeuralModel* model);

NA_EXTERN void SetLSTMLoadMode(int loadMode);

NA_EXTERN void SetWaveNetLoadMode(int loadMode);

NA_EXTERN void SetAudioInputLevelDBu(float audioDBu);

NA_EXTERN void SetDefaultMaxAudioBufferSize(int maxSize);

NA_EXTERN int GetLoadMode(NeuralModel* model);

NA_EXTERN bool IsStatic(NeuralModel* model);

NA_EXTERN void SetMaxAudioBufferSize(NeuralModel* model, int maxSize);

NA_EXTERN float GetRecommendedInputDBAdjustment(NeuralModel* model);

NA_EXTERN float GetRecommendedOutputDBAdjustment(NeuralModel* model);

NA_EXTERN float GetSampleRate(NeuralModel* model);

// Slimmable (NAM A2) models only. 0.0 = fastest, 1.0 = highest quality.
NA_EXTERN bool HasQualityScaling(NeuralModel* model);

NA_EXTERN float GetQualityScaleFactor(NeuralModel* model);

NA_EXTERN void SetQualityScaleFactor(NeuralModel* model, float scaleFactor);

NA_EXTERN void Process(NeuralModel* model, float* input, float* output, size_t numSamples);

#ifdef __cplusplus
}
#endif
