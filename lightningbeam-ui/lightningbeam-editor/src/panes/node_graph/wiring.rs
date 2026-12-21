//! Changing the cables of a node graph as a whole: putting a node into a cable, or closing the gap one
//! leaves. Works on backend ids and knows nothing about the UI or the engine.

use super::graph_data::DataType;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct Wire {
    pub from: u32,
    pub from_port: usize,
    pub to: u32,
    pub to_port: usize,
}

/// The signal type of each of a node's ports. Inputs that are only settings are None.
#[derive(Clone, Debug, Default)]
pub struct Ports {
    pub inputs: Vec<Option<DataType>>,
    pub outputs: Vec<DataType>,
}

/// Take a node out of the paths through it, joining what was on either side. For each type of signal,
/// whatever fed its first input now feeds what its outputs went to. Other cables stay.
pub fn bridge(wires: &[Wire], node: u32, ports: &Ports) -> Vec<Wire> {
    let mut wires = wires.to_vec();
    let mut incoming: Vec<Wire> = wires.iter().copied().filter(|w| w.to == node).collect();
    incoming.sort_by_key(|w| w.to_port);
    let mut done: Vec<DataType> = Vec::new();
    for source in incoming {
        let Some(typ) = ports.inputs.get(source.to_port).copied().flatten() else { continue };
        let carries = |w: &Wire| w.from == node && ports.outputs.get(w.from_port) == Some(&typ);
        if done.contains(&typ) || !wires.iter().any(carries) {
            continue;
        }
        done.push(typ);
        for w in wires.iter_mut().filter(|w| carries(w)) {
            w.from = source.from;
            w.from_port = source.from_port;
        }
        wires.retain(|w| *w != source);
    }
    wires
}

/// Every cable except the node's own
pub fn without(wires: &[Wire], node: u32) -> Vec<Wire> {
    wires.iter().copied().filter(|w| w.from != node && w.to != node).collect()
}

/// Put a node into a cable, through its first free input and first output of that type.
pub fn splice(wires: &[Wire], node: u32, ports: &Ports, wire: Wire, typ: DataType) -> Option<Vec<Wire>> {
    if wire.from == node || wire.to == node || !wires.contains(&wire) {
        return None;
    }
    let input = ports.inputs.iter().enumerate()
        .position(|(i, t)| *t == Some(typ) && !wires.iter().any(|w| (w.to, w.to_port) == (node, i)))?;
    let output = ports.outputs.iter().position(|t| *t == typ)?;
    let mut wires: Vec<Wire> = wires.iter().copied().filter(|w| *w != wire).collect();
    wires.push(Wire { from: wire.from, from_port: wire.from_port, to: node, to_port: input });
    wires.push(Wire { from: node, from_port: output, to: wire.to, to_port: wire.to_port });
    (!has_loop(&wires)).then_some(wires)
}

/// Add a cable, replacing the one on its input
pub fn connect(wires: &[Wire], wire: Wire) -> Option<Vec<Wire>> {
    let mut wires: Vec<Wire> = wires.iter().copied().filter(|w| (w.to, w.to_port) != (wire.to, wire.to_port)).collect();
    wires.push(wire);
    (!has_loop(&wires)).then_some(wires)
}

pub fn has_loop(wires: &[Wire]) -> bool {
    // Keep dropping the cables that come from nodes nothing feeds; a loop never runs out
    let mut left = wires.to_vec();
    loop {
        let fed: Vec<u32> = left.iter().map(|w| w.to).collect();
        let before = left.len();
        left.retain(|w| fed.contains(&w.from));
        if left.is_empty() {
            return false;
        }
        if left.len() == before {
            return true;
        }
    }
}

/// What to remove from `old` and add to it to get `new`
pub fn difference(old: &[Wire], new: &[Wire]) -> (Vec<Wire>, Vec<Wire>) {
    let missing = |from: &[Wire], other: &[Wire]| from.iter().copied().filter(|w| !other.contains(w)).collect();
    (missing(old, new), missing(new, old))
}

#[cfg(test)]
mod tests {
    use super::*;
    use DataType::{Audio, CV};

    fn w(from: u32, from_port: usize, to: u32, to_port: usize) -> Wire {
        Wire { from, from_port, to, to_port }
    }

    fn effect() -> Ports {
        Ports { inputs: vec![Some(Audio), Some(CV), None], outputs: vec![Audio] }
    }

    #[test]
    fn splicing_then_bridging_gives_the_cables_back() {
        let wires = vec![w(1, 0, 2, 0), w(1, 0, 3, 0)];
        let with = splice(&wires, 9, &effect(), wires[0], Audio).unwrap();
        assert_eq!(difference(&wires, &with), (vec![w(1, 0, 2, 0)], vec![w(1, 0, 9, 0), w(9, 0, 2, 0)]));
        let mut back = bridge(&with, 9, &effect());
        back.sort_by_key(|w| w.to);
        assert_eq!(back, wires);
    }

    #[test]
    fn bridging_joins_every_branch_and_keeps_side_cables() {
        // 5 modulates node 9, which feeds both 2 and 3
        let wires = vec![w(1, 0, 9, 0), w(5, 0, 9, 1), w(9, 0, 2, 0), w(9, 0, 3, 0)];
        assert_eq!(bridge(&wires, 9, &effect()), [w(5, 0, 9, 1), w(1, 0, 2, 0), w(1, 0, 3, 0)]);
        // Nothing to join when the path ends here
        assert_eq!(bridge(&wires[..2], 9, &effect()), wires[..2]);
    }

    #[test]
    fn loops_and_wrong_types_are_refused() {
        let wires = vec![w(1, 0, 2, 0), w(2, 0, 3, 0)];
        assert!(!has_loop(&wires));
        assert!(connect(&wires, w(3, 0, 1, 0)).is_none());
        assert!(connect(&wires, w(1, 0, 3, 0)).unwrap().len() == 2, "an input takes one cable");
        assert!(splice(&wires, 9, &effect(), wires[0], CV).is_none(), "no CV output");
        // Its audio input is taken
        let busy = vec![w(1, 0, 2, 0), w(4, 0, 9, 0)];
        assert!(splice(&busy, 9, &effect(), busy[0], Audio).is_none());
    }
}
