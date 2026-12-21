//! Group layers action
//!
//! Creates a new GroupLayer containing the selected sibling layers.

use crate::action::Action;
use crate::document::Document;
use crate::layer::{AnyLayer, GroupLayer};
use uuid::Uuid;

/// Action that groups sibling layers into a new GroupLayer.
///
/// All layers must share the same parent (root or a specific GroupLayer).
pub struct GroupLayersAction {
    /// IDs of layers to group
    layer_ids: Vec<Uuid>,
    /// Parent group ID (None = document root)
    parent_group_id: Option<Uuid>,
    /// Pre-generated UUID for the new GroupLayer
    group_id: Uuid,
    name: String,
    expanded: bool,
    /// Rollback: index where the group was inserted
    insert_index: Option<usize>,
    /// Rollback: (original_index, layer) pairs, sorted by index ascending
    removed_layers: Vec<(usize, AnyLayer)>,
}

impl GroupLayersAction {
    pub fn new(layer_ids: Vec<Uuid>, parent_group_id: Option<Uuid>, group_id: Uuid) -> Self {
        Self {
            layer_ids,
            parent_group_id,
            group_id,
            name: "Group".to_string(),
            expanded: false,
            insert_index: None,
            removed_layers: Vec::new(),
        }
    }

    /// Give the group a name, and show its layers
    pub fn named_and_expanded(mut self, name: impl Into<String>) -> Self {
        self.name = name.into();
        self.expanded = true;
        self
    }
}

/// Get a mutable reference to the children vec of the given parent.
fn get_parent_children<'a>(
    document: &'a mut Document,
    parent_group_id: Option<Uuid>,
) -> Result<&'a mut Vec<AnyLayer>, String> {
    match parent_group_id {
        None => Ok(&mut document.root.children),
        Some(id) => {
            let layer = document.root.get_child_mut(&id)
                .ok_or_else(|| format!("Parent group {} not found", id))?;
            layer
                .children_mut()
                .ok_or_else(|| format!("Layer {} is not a group", id))
        }
    }
}

impl Action for GroupLayersAction {
    fn execute(&mut self, document: &mut Document) -> Result<(), String> {
        let children = get_parent_children(document, self.parent_group_id)?;

        // Find indices of all selected layers within the parent's children
        let mut indices: Vec<usize> = Vec::new();
        for layer_id in &self.layer_ids {
            if let Some(idx) = children.iter().position(|l| l.id() == *layer_id) {
                indices.push(idx);
            } else {
                return Err(format!("Layer {} not found in parent", layer_id));
            }
        }
        indices.sort();

        // The timeline displays layers in reverse order (highest index = visually on top).
        // Insert the group at the highest selected index so it appears where the
        // topmost visual layer was. After removing N layers before that position,
        // the actual insert index shifts down by the count of removed layers below it.
        let highest_index = *indices.last().unwrap();
        let removals_before_highest = indices.iter().filter(|&&i| i < highest_index).count();
        let insert_index = highest_index - removals_before_highest;
        self.insert_index = Some(insert_index);

        // Remove layers back-to-front to preserve indices
        self.removed_layers.clear();
        for &idx in indices.iter().rev() {
            let layer = children.remove(idx);
            self.removed_layers.push((idx, layer));
        }
        // Reverse so removed_layers is sorted by index ascending
        self.removed_layers.reverse();

        // Build the new GroupLayer with children in their original order
        let mut group = GroupLayer::new(self.name.clone());
        group.layer.id = self.group_id;
        group.expanded = self.expanded;
        for (_, layer) in &self.removed_layers {
            group.add_child(layer.clone());
        }

        // Insert the group at the computed position
        let children = get_parent_children(document, self.parent_group_id)?;
        children.insert(insert_index, AnyLayer::Group(group));

        Ok(())
    }

    fn rollback(&mut self, document: &mut Document) -> Result<(), String> {
        let Some(insert_index) = self.insert_index else {
            return Err("Cannot rollback: action was not executed".to_string());
        };

        // Remove the GroupLayer
        let children = get_parent_children(document, self.parent_group_id)?;
        children.remove(insert_index);

        // Re-insert original layers at their original indices (ascending order)
        for (idx, layer) in &self.removed_layers {
            let children = get_parent_children(document, self.parent_group_id)?;
            children.insert(*idx, layer.clone());
        }

        self.insert_index = None;

        Ok(())
    }

    fn description(&self) -> String {
        match self.layer_ids.len() {
            1 => "Group layer".to_string(),
            n => format!("Group {} layers", n),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::raster_layer::RasterLayer;

    fn doc_with_layers(n: usize) -> (Document, Vec<Uuid>) {
        let mut doc = Document::new("t");
        let ids = (0..n)
            .map(|i| doc.root.add_child(AnyLayer::Raster(RasterLayer::new(format!("layer {i}")))))
            .collect();
        (doc, ids)
    }

    /// A single layer can be grouped (e.g. to give it an armature) and undone.
    #[test]
    fn groups_a_single_layer_and_rolls_back() {
        let (mut doc, ids) = doc_with_layers(1);
        let group_id = Uuid::new_v4();
        let mut action = GroupLayersAction::new(ids.clone(), None, group_id);
        action.execute(&mut doc).unwrap();

        assert_eq!(doc.root.children.len(), 1, "the layer moved into the group, not alongside it");
        let AnyLayer::Group(group) = &doc.root.children[0] else { panic!("expected a group") };
        assert_eq!(group.layer.id, group_id);
        assert_eq!(group.children.len(), 1);
        assert_eq!(group.children[0].id(), ids[0]);

        action.rollback(&mut doc).unwrap();
        assert_eq!(doc.root.children.len(), 1);
        assert_eq!(doc.root.children[0].id(), ids[0], "the original layer is back at the root");
    }

    #[test]
    fn grouping_several_layers_keeps_their_order_and_position() {
        let (mut doc, ids) = doc_with_layers(3);
        // Group the first and last of three; the middle layer stays at the root.
        let mut action = GroupLayersAction::new(vec![ids[0], ids[2]], None, Uuid::new_v4());
        action.execute(&mut doc).unwrap();
        assert_eq!(doc.root.children.len(), 2);
        let group = doc.root.children.iter().find_map(|l| match l { AnyLayer::Group(g) => Some(g), _ => None }).unwrap();
        assert_eq!(group.children.iter().map(|c| c.id()).collect::<Vec<_>>(), vec![ids[0], ids[2]]);

        action.rollback(&mut doc).unwrap();
        assert_eq!(doc.root.children.iter().map(|l| l.id()).collect::<Vec<_>>(), ids);
    }

    #[test]
    fn description_reads_naturally_for_one_layer() {
        let one = GroupLayersAction::new(vec![Uuid::new_v4()], None, Uuid::new_v4());
        let two = GroupLayersAction::new(vec![Uuid::new_v4(), Uuid::new_v4()], None, Uuid::new_v4());
        assert_eq!(one.description(), "Group layer");
        assert_eq!(two.description(), "Group 2 layers");
    }
}
