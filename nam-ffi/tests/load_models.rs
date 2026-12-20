use nam_ffi::NamModel;
use std::path::PathBuf;

fn repo(p: &str) -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("..").join(p)
}

fn run(path: PathBuf) -> NamModel {
    let mut m = NamModel::from_file(&path).unwrap_or_else(|e| panic!("{}: {}", path.display(), e));
    m.set_max_buffer_size(512);
    let input: Vec<f32> = (0..512).map(|i| (i as f32 * 0.05).sin() * 0.3).collect();
    let mut out = vec![0.0f32; 512];
    // Run a few blocks so the receptive field fills.
    for _ in 0..4 {
        m.process(&input, &mut out);
    }
    assert!(out.iter().all(|s| s.is_finite()), "{}: non-finite output", path.display());
    assert!(out.iter().any(|s| s.abs() > 1e-6), "{}: silent output", path.display());
    m
}

#[test]
fn a1_bundled_models_load() {
    for f in ["BossSD1-WaveNet", "DeluxeReverb", "DingwallBass", "Rhythm"] {
        run(repo(&format!("src/assets/nam_models/{f}.nam")));
    }
}

#[test]
fn a2_models_load_and_scale() {
    let m = run(repo("vendor/NeuralAudio/deps/NeuralAmpModelerCore/example_models/A2.nam"));
    eprintln!("A2.nam slimmable={}", m.has_quality_scaling());
    let mut m = run(repo("vendor/NeuralAudio/Utils/Models/BossWN-a2.nam"));
    eprintln!("BossWN-a2 slimmable={}", m.has_quality_scaling());
    if m.has_quality_scaling() {
        for q in [0.0, 0.5, 1.0] {
            m.set_quality_scale(q);
            let input = vec![0.1f32; 256];
            let mut out = vec![0.0f32; 256];
            m.process(&input, &mut out);
            assert!(out.iter().all(|s| s.is_finite()));
        }
    }
}

/// Optional: `NAM_TEST_FILE=/path/to/model.nam cargo test -p nam-ffi external -- --nocapture`
/// checks an arbitrary model (e.g. one downloaded from TONE3000) loads and produces audio.
#[test]
fn external_model_from_env() {
    let Ok(p) = std::env::var("NAM_TEST_FILE") else { return };
    let m = run(PathBuf::from(p));
    eprintln!("slimmable={} sample_rate={}", m.has_quality_scaling(), m.sample_rate());
}
