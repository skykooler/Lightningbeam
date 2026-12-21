//! Clips for videos that haven't arrived yet, such as while Photos downloads one from iCloud. They can be
//! moved, trimmed and split like any other, and the video takes their place when it comes. If it doesn't,
//! they stay, so that no edits are lost, and offer to load it again or choose another file.

use crate::file_dialog::{self, Expected, FileDialog, PendingFile};
use crate::{panes, EditorApp, ImportedAssetInfo};
use daw_backend::Seconds;
use lightningbeam_core::clip::{ClipDuration, ClipInstance, VideoClip};
use lightningbeam_core::layer::AnyLayer;
use lightningbeam_core::video::{probe_video, VideoSource, PLACEHOLDER_TIME};
use std::path::Path;
use std::sync::Arc;
use uuid::Uuid;

/// A media file that the user is choosing, or that's on its way
pub struct Import {
    file: PendingFile,
    /// Put it on the timeline, rather than only in the library
    place: bool,
    transfer: Option<u64>,
    placeholder: Option<Uuid>,
}

/// Thumbnails are all this wide
const THUMBNAIL_WIDTH: u32 = 128;

impl EditorApp {
    pub fn import_when_chosen(&mut self, file: PendingFile, place: bool) {
        self.imports.push(Import { file, place, transfer: None, placeholder: None });
        self.run_imports();
    }

    /// Import what has arrived, and show placeholders for what's taking a while
    pub fn run_imports(&mut self) {
        if self.imports.is_empty() {
            return;
        }
        let transfers = file_dialog::transfers();
        for mut import in std::mem::take(&mut self.imports) {
            // Its project may have been closed
            if import.placeholder.is_some_and(|id| !self.action_executor.document().video_clips.contains_key(&id)) {
                import.transfer.into_iter().for_each(file_dialog::cancel_transfer);
                continue;
            }
            if let Some(expected) = import.file.expected() {
                import.transfer = Some(expected.transfer);
                import.placeholder = Some(self.add_placeholder(expected, import.place));
            }
            match (import.file.poll(), import.placeholder) {
                (None, placeholder) => {
                    if let Some(id) = placeholder {
                        let progress = transfers.iter().find(|(transfer, _)| Some(*transfer) == import.transfer);
                        let progress = progress.map_or(0.0, |(_, progress)| *progress);
                        self.video_manager.lock().unwrap().set_placeholder(id, Some(progress));
                    }
                    self.imports.push(import);
                }
                (Some(None), None) => {}
                (Some(None), Some(id)) => self.video_manager.lock().unwrap().set_placeholder(id, None),
                (Some(Some(path)), None) => self.import_file(path, import.place),
                (Some(Some(path)), Some(id)) => self.fill_placeholder(id, &path),
            }
        }
    }

    /// Transfers whose progress shows on the stage, so that it needn't show elsewhere
    pub fn transfers_on_stage(&self) -> Vec<u64> {
        let document = self.action_executor.document();
        let showing = |id: &Uuid| {
            let Some(clip) = document.video_clips.get(id) else { return false };
            let length = ClipDuration::Seconds(Seconds(clip.duration));
            video_instances(document, id)
                .iter()
                .any(|(_, i)| i.remap_time(Seconds(self.playback_time), length, document.tempo_map()).is_some())
        };
        self.imports.iter().filter(|i| i.placeholder.as_ref().is_some_and(showing)).filter_map(|i| i.transfer).collect()
    }

    fn add_placeholder(&mut self, expected: Expected, place: bool) -> Uuid {
        self.autosave.pending_event = true;
        self.media_modified = true;
        let Expected { source, name, duration, width, height, thumbnail, .. } = expected;
        // The frame rate is a guess until the video comes
        let mut clip = VideoClip::new(&name, "", width, height, duration, 30.0);
        clip.waiting_for = Some(source);
        let clip_id = self.action_executor.document_mut().add_video_clip(clip);
        {
            let mut videos = self.video_manager.lock().unwrap();
            videos.set_placeholder(clip_id, Some(0.0));
            if let Some(thumbnail) = thumbnail {
                let thumbnail_height = (THUMBNAIL_WIDTH as f64 * height / width).round().clamp(1.0, 1024.0) as u32;
                let filter = image::imageops::FilterType::Triangle;
                let thumbnail = image::imageops::resize(&thumbnail, THUMBNAIL_WIDTH, thumbnail_height, filter);
                videos.insert_thumbnail(&clip_id, PLACEHOLDER_TIME, Arc::new(thumbnail.into_raw()));
            }
        }
        if place {
            self.auto_place_asset(ImportedAssetInfo {
                clip_id,
                clip_type: panes::DragClipType::Video,
                name,
                dimensions: Some((width, height)),
                duration,
                linked_audio_clip_id: None,
            });
        }
        clip_id
    }

    fn fill_placeholder(&mut self, clip_id: Uuid, path: &Path) {
        let path_str = path.to_string_lossy().to_string();
        let metadata = match probe_video(&VideoSource::Path(path_str.clone())) {
            Ok(metadata) => metadata,
            Err(e) => {
                crate::notifications::show("Couldn't read the video", &e);
                self.video_manager.lock().unwrap().set_placeholder(clip_id, None);
                return;
            }
        };
        self.autosave.pending_event = true;
        self.media_modified = true;
        self.note_possible_large_media(path);

        let document = self.action_executor.document_mut();
        let Some(clip) = document.video_clips.get_mut(&clip_id) else { return };
        let (width, height) = (metadata.width as f64, metadata.height as f64);
        let (scale_x, scale_y) = clip.arrived(path_str.clone(), width, height, metadata.duration, metadata.fps);
        let name = clip.name.clone();
        if (scale_x, scale_y) != (1.0, 1.0) {
            for layer in document.all_layers_mut() {
                let AnyLayer::Video(video) = layer else { continue };
                for instance in video.clip_instances.iter_mut().filter(|i| i.clip_id == clip_id) {
                    instance.transform.scale_x *= scale_x;
                    instance.transform.scale_y *= scale_y;
                }
            }
        }
        self.arrived_late.push(clip_id);
        self.video_manager.lock().unwrap().unload_video(&clip_id);
        self.load_imported_video(clip_id, path_str, &metadata, name);
    }

    /// Carry on waiting for a video after opening a project
    pub fn resume_placeholder(&mut self, clip_id: Uuid) {
        self.video_manager.lock().unwrap().set_placeholder(clip_id, None);
        if let Err(e) = self.download_placeholder(clip_id) {
            eprintln!("Not loading the video for {clip_id}: {e}");
        }
    }

    fn download_placeholder(&mut self, clip_id: Uuid) -> Result<(), String> {
        let clip = self.action_executor.document().video_clips.get(&clip_id);
        let source = clip.and_then(|clip| clip.waiting_for.clone()).ok_or("It has already arrived.")?;
        let (transfer, file) = file_dialog::download(&source)?;
        self.wait_for(clip_id, file, Some(transfer));
        Ok(())
    }

    fn wait_for(&mut self, clip_id: Uuid, file: PendingFile, transfer: Option<u64>) {
        self.imports.push(Import { file, place: false, transfer, placeholder: Some(clip_id) });
    }

    /// The placeholders among the selected clips
    fn selected_placeholders(&self) -> Vec<Uuid> {
        let document = self.action_executor.document();
        let videos = self.video_manager.lock().unwrap();
        let mut clips: Vec<Uuid> = (document.all_layers().into_iter())
            .filter_map(|layer| if let AnyLayer::Video(video) = layer { Some(&video.clip_instances) } else { None })
            .flatten()
            .filter(|i| self.selection.contains_clip_instance(&i.id) && videos.placeholder(&i.clip_id).is_some())
            .map(|i| i.clip_id)
            .collect();
        clips.sort();
        clips.dedup();
        clips
    }

    pub fn cancel_selected_loads(&mut self) {
        let clips = self.selected_placeholders();
        for import in self.imports.iter().filter(|i| i.placeholder.is_some_and(|id| clips.contains(&id))) {
            import.transfer.into_iter().for_each(file_dialog::cancel_transfer);
        }
        self.imports.retain(|i| !i.placeholder.is_some_and(|id| clips.contains(&id)));
        let mut videos = self.video_manager.lock().unwrap();
        clips.into_iter().for_each(|id| videos.set_placeholder(id, None));
    }

    pub fn load_selected_again(&mut self) {
        for id in self.selected_placeholders() {
            if self.imports.iter().any(|i| i.placeholder == Some(id)) {
                continue;
            }
            if let Err(e) = self.download_placeholder(id) {
                crate::notifications::show("Couldn't load the video", &e);
            }
        }
    }

    /// Use a file the user chooses for the selected placeholder
    pub fn choose_file_for_selected(&mut self) {
        let Some(&id) = self.selected_placeholders().first() else { return };
        let extensions = lightningbeam_core::file_types::VIDEO_EXTENSIONS;
        let file = FileDialog::new().set_title("Choose Video").add_filter("Video", extensions).pick_file();
        self.when_chosen(file, move |app, path| app.fill_placeholder(id, &path));
    }

    /// Exporting now would leave out videos that haven't arrived, so say which
    pub fn export_must_wait(&self) -> bool {
        let document = self.action_executor.document();
        let missing: Vec<&VideoClip> = (document.video_clips.values())
            .filter(|clip| clip.waiting_for.is_some() && !video_instances(document, &clip.id).is_empty())
            .collect();
        let Some(first) = missing.first() else { return false };
        let loading = missing.iter().all(|clip| self.imports.iter().any(|i| i.placeholder == Some(clip.id)));
        let what = match missing.len() {
            1 => format!("\"{}\"", first.name),
            n => format!("\"{}\" and {} more", first.name, n - 1),
        };
        crate::notifications::show(
            "Can't export yet",
            &if loading {
                format!("{what} is still loading. Export again once it has arrived.")
            } else {
                format!("{what} hasn't been loaded. Load it or delete its clip, then export again.")
            },
        );
        true
    }
}

/// Every use of a video, with the layer it's on
pub fn video_instances(document: &lightningbeam_core::document::Document, clip_id: &Uuid) -> Vec<(Uuid, ClipInstance)> {
    let mut found = Vec::new();
    for layer in document.all_layers() {
        if let AnyLayer::Video(video) = layer {
            found.extend(video.clip_instances.iter().filter(|i| i.clip_id == *clip_id).map(|i| (video.layer.id, i.clone())));
        }
    }
    found
}
