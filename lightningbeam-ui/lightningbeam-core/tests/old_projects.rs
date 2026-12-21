//! Projects saved by released versions must keep opening. `data/v1.0.10-alpha.beam` was saved by that
//! version's own code. Add a file here whenever the format changes.

use daw_backend::audio::node_graph::{nodes::{MultiSamplerNode, VoiceAllocatorNode}, AudioGraph};
use daw_backend::audio::track::TrackNode;
use lightningbeam_core::file_io::{load_beam, save_beam, LoadedProject, SaveSettings};
use lightningbeam_core::layer::{AnyLayer, LayerTrait};
use std::path::{Path, PathBuf};

const OLD: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/data/v1.0.10-alpha.beam");

fn temp(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("lb_old_projects_{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    dir.join(name)
}

fn project_json(path: &Path) -> String {
    lightningbeam_core::beam_archive::BeamArchive::open(path).unwrap().get_project_json().unwrap()
}

/// Every sampler layer's file and number of samples
fn samples(graph: &AudioGraph) -> Vec<(String, usize)> {
    let mut found = Vec::new();
    for node in graph.node_indices().filter_map(|idx| graph.get_node(idx)) {
        if let Some(voices) = node.as_any().downcast_ref::<VoiceAllocatorNode>() {
            found.extend(samples(voices.template_graph()));
        } else if let Some(sampler) = node.as_any().downcast_ref::<MultiSamplerNode>() {
            for (i, info) in sampler.get_layers_info().iter().enumerate() {
                let path = info.file_path.clone().unwrap();
                assert!(Path::new(&path).is_file(), "{path}");
                found.push((Path::new(&path).file_name().unwrap().to_string_lossy().into_owned(), sampler.layer_len(i)));
            }
        }
    }
    found
}

fn check(project: &mut LoadedProject) -> Vec<(String, usize)> {
    let names: Vec<&str> = project.document.root.children.iter().map(|layer| layer.name()).collect();
    assert_eq!(names, ["Trombone", "Vector", "Raster", "Group"]);
    assert!(matches!(&project.document.root.children[3], AnyLayer::Group(group) if group.children.len() == 1));
    let track = project.layer_to_track_map[&project.document.root.children[0].id()];
    let Some(TrackNode::Midi(track)) = project.audio_project.get_track_mut(track) else { panic!("no MIDI track") };
    samples(&track.instrument_graph)
}

#[test]
fn v1_0_10_alpha_opens_and_is_converted() {
    let path = temp("old.beam");
    std::fs::copy(OLD, &path).unwrap();
    // It has the absolute path of a sample on the computer it was saved on, and embeds the small one
    let json = project_json(&path);
    assert!(json.contains(r#""version":"1.0.0""#) && json.contains("data_base64") && !json.contains("factory:"));

    let mut project = load_beam(&path).unwrap();
    let before = check(&mut project);
    assert_eq!(before.iter().map(|(name, _)| name.as_str()).collect::<Vec<_>>(), ["F2.mp3", "A2.mp3", "B4_p.mp3"]);
    assert!(before.iter().all(|(_, len)| *len > 0), "{before:?}");

    // Saving over it converts it
    project.audio_project.prepare_for_save();
    let map = project.layer_to_track_map.clone();
    save_beam(&path, &project.document, &mut project.audio_project, vec![], &map, &Default::default(), &SaveSettings::default()).unwrap();
    let json = project_json(&path);
    assert!(json.contains(r#""version":"1.1.0""#) && !json.contains("data_base64"));
    assert_eq!(json.matches("factory:brass/trombone-section/samples/").count(), 3);
    let archive = lightningbeam_core::beam_archive::BeamArchive::open(&path).unwrap();
    assert_eq!(archive.get_meta("schema_version").unwrap().as_deref(), Some("2"));
    drop(archive);
    assert_eq!(check(&mut load_beam(&path).unwrap()), before);
}

#[test]
fn newer_versions_are_refused_with_a_reason() {
    let path = temp("newer.beam");
    std::fs::copy(OLD, &path).unwrap();
    let archive = lightningbeam_core::beam_archive::BeamArchive::open(&path).unwrap();
    archive.set_meta("schema_version", "999").unwrap();
    drop(archive);
    let error = load_beam(&path).err().unwrap();
    assert!(error.contains("newer version"), "{error}");
}
