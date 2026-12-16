#include "NeuralAudioCApi.h"
#include "NeuralModel.h"

#include <exception>

struct NeuralModel
{
    NeuralAudio::NeuralModel* model;
};

// Upstream's C API exposes the loader as an object; we only need one, so keep
// it process-wide and hide it from the Rust side.
static NeuralAudio::NeuralModelLoader& Loader()
{
    static NeuralAudio::NeuralModelLoader loader;
    return loader;
}

#ifdef _WIN32
NeuralModel* CreateModelFromFile(const wchar_t* modelPath)
#else
NeuralModel* CreateModelFromFile(const char* modelPath)
#endif
{
    try
    {
        NeuralAudio::NeuralModel* inner = Loader().CreateFromFile(modelPath);

        if (inner == nullptr)
            return nullptr;

        NeuralModel* model = new NeuralModel();
        model->model = inner;

        return model;
    }
    catch (const std::exception&)
    {
        return nullptr;
    }
}

void DeleteModel(NeuralModel* model)
{
    if (model == nullptr)
        return;

    delete model->model;
    delete model;
}

void SetLSTMLoadMode(int loadMode)
{
    Loader().SetLSTMLoadMode((NeuralAudio::EModelLoadMode)loadMode);
}

void SetWaveNetLoadMode(int loadMode)
{
    Loader().SetWaveNetLoadMode((NeuralAudio::EModelLoadMode)loadMode);
}

void SetAudioInputLevelDBu(float audioDBu)
{
    Loader().SetAudioInputLevelDBu(audioDBu);
}

void SetDefaultMaxAudioBufferSize(int maxSize)
{
    Loader().SetDefaultMaxAudioBufferSize(maxSize);
}

int GetLoadMode(NeuralModel* model)
{
    return model->model->GetLoadMode();
}

bool IsStatic(NeuralModel* model)
{
    return model->model->IsStatic();
}

void SetMaxAudioBufferSize(NeuralModel* model, int maxSize)
{
    model->model->SetMaxAudioBufferSize(maxSize);
}

float GetRecommendedInputDBAdjustment(NeuralModel* model)
{
    return model->model->GetRecommendedInputDBAdjustment();
}

float GetRecommendedOutputDBAdjustment(NeuralModel* model)
{
    return model->model->GetRecommendedOutputDBAdjustment();
}

float GetSampleRate(NeuralModel* model)
{
    return model->model->GetSampleRate();
}

bool HasQualityScaling(NeuralModel* model)
{
    return model->model->HasQualityScaling();
}

float GetQualityScaleFactor(NeuralModel* model)
{
    return model->model->GetQualityScaleFactor();
}

void SetQualityScaleFactor(NeuralModel* model, float scaleFactor)
{
    model->model->SetQualityScaleFactor(scaleFactor);
}

void Process(NeuralModel* model, float* input, float* output, size_t numSamples)
{
    model->model->Process(input, output, numSamples);
}
