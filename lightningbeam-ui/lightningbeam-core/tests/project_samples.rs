//! Saving a project keeps the samples of its instruments

use daw_backend::audio::node_graph::{nodes::{LoopMode, MultiSamplerNode}, preset::NamEmbed, AudioGraph, GraphPreset};

fn layers(graph: &AudioGraph) -> Vec<(Option<String>, usize)> {
    let node = graph.get_node(graph.node_indices().next().unwrap()).unwrap();
    let sampler = node.as_any().downcast_ref::<MultiSamplerNode>().unwrap();
    sampler.get_layers_info().iter().enumerate().map(|(i, info)| (info.file_path.clone(), sampler.layer_len(i))).collect()
}

fn save_and_open(graph: &AudioGraph) -> AudioGraph {
    let json = graph.to_preset_embedding("", NamEmbed::All).to_json().unwrap();
    AudioGraph::from_preset(&GraphPreset::from_json(&json).unwrap(), 48_000, 512, None, None).unwrap()
}

#[test]
fn large_samples_without_a_file_and_missing_ones_are_kept() {
    let mut sampler = MultiSamplerNode::new("Sampler");
    sampler.add_layer(None, vec![0.5; 200_000], 44100.0, 0, 60, 48, 0, 127, None, None, LoopMode::OneShot);
    sampler.add_layer(Some("/missing.wav".into()), Vec::new(), 44100.0, 61, 127, 72, 0, 127, None, None, LoopMode::OneShot);
    let mut graph = AudioGraph::new(48_000, 512);
    graph.add_node(Box::new(sampler));
    let expected = [(None, 200_000), (Some("/missing.wav".to_string()), 0)];
    let opened = save_and_open(&graph);
    assert_eq!(layers(&opened), expected);
    assert_eq!(layers(&save_and_open(&opened)), expected);
}
