//! Arranges a node graph as tiles from top to bottom in signal order, for narrow touch screens.
//!
//! Nodes on one path are stacked, and paths that split and rejoin are side by side, stretched to the
//! height of the longest. Tiles that are connected touch, so most cables are just a dot where two tiles
//! meet. A cable that skips over nodes gets a narrow lane of its own beside them.

use eframe::egui::{pos2, vec2, Pos2, Rect, Vec2};
use std::collections::{HashMap, HashSet};

/// Space between tiles. Dots sit in it.
pub const GAP: f32 = 8.0;
const LANE_STEP: f32 = 18.0;
/// Space above the nodes that aren't connected to the output, for a heading
pub const LOOSE_HEADING: f32 = 34.0;

#[derive(Clone, Copy, Debug)]
pub struct Tile {
    pub min_width: f32,
    pub height: f32,
    /// Whether to make this one taller to fill its column, in preference to others
    pub stretches: bool,
    /// Whether the graph's sound ends up here
    pub is_output: bool,
}

/// A cable between tiles, given by their index
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Link {
    pub from: usize,
    pub from_port: usize,
    pub to: usize,
    pub to_port: usize,
}

/// Where a cable meets a tile's edge. Between touching tiles, one dot is both ends.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Dot {
    pub link: usize,
    pub pos: Pos2,
    pub leaves: Option<usize>,
    pub enters: Option<usize>,
}

/// A visible stretch of cable
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Line {
    pub link: usize,
    pub from: Pos2,
    pub to: Pos2,
    /// Whether it crosses over tiles, rather than running beside them
    pub over_tiles: bool,
}

#[derive(Clone, Debug, Default)]
pub struct Layout {
    pub tiles: Vec<Rect>,
    pub dots: Vec<Dot>,
    pub lines: Vec<Line>,
    /// Top of the heading over the nodes that aren't connected to the output
    pub loose_heading: Option<f32>,
    pub size: Vec2,
}

#[derive(Debug)]
enum Block {
    Item(usize),
    Series(Vec<Block>),
    Parallel(Vec<Block>),
}

/// Items are the tiles, then the lanes
struct Graph<'a> {
    tiles: &'a [Tile],
    links: &'a [Link],
    /// (from, to, links that run there)
    lanes: Vec<(usize, usize, Vec<usize>)>,
    next: Vec<Vec<usize>>,
    /// reach[a][b]: whether there's a path from a to b
    reach: Vec<Vec<bool>>,
    /// Lanes there was no good place for
    dropped: HashSet<usize>,
    /// Whether nodes that nothing feeds go just above where they're needed, rather than at the top
    late_sources: bool,
    /// Whether anything comes into each tile
    fed: Vec<bool>,
}

/// Lay out tiles in at least `width`, or more if they don't fit.
pub fn layout(tiles: &[Tile], links: &[Link], width: f32) -> Layout {
    // Where paths cross, neither way of placing sources is always the tidiest
    let late = layout_with(tiles, links, width, true);
    let crossings = |l: &Layout| l.lines.iter().filter(|line| line.over_tiles).count();
    if crossings(&late) == 0 {
        return late;
    }
    let early = layout_with(tiles, links, width, false);
    if crossings(&early) < crossings(&late) { early } else { late }
}

fn layout_with(tiles: &[Tile], links: &[Link], width: f32, late_sources: bool) -> Layout {
    let mut graph = Graph::new(tiles, links, late_sources);
    let all: Vec<usize> = (0..graph.next.len()).collect();
    let mut parts = graph.components(&all);
    // The part that makes sound comes first, or the biggest if none does
    let score = |part: &Vec<usize>| (part.iter().any(|&i| i < tiles.len() && tiles[i].is_output), part.len());
    parts.sort_by_key(|part| std::cmp::Reverse(score(part)));

    let mut out = Layout { tiles: vec![Rect::NOTHING; tiles.len()], ..Default::default() };
    let blocks: Vec<Block> = parts.iter().map(|part| graph.arrange(part)).collect();
    let width = blocks.iter().map(|b| graph.min_width(b)).fold(width, f32::max);
    let mut rects = vec![Rect::NOTHING; graph.next.len()];
    let mut y = 0.0;
    for (i, block) in blocks.iter().enumerate() {
        if i == 1 {
            out.loose_heading = Some(y - GAP);
            y += LOOSE_HEADING - GAP;
        }
        let height = graph.height(block);
        graph.place(block, Rect::from_min_size(pos2(0.0, y), vec2(width, height)), &mut rects);
        y += height + GAP;
    }
    out.size = vec2(width, (y - GAP).max(0.0));
    graph.draw_links(&rects, &mut out);
    rects.truncate(tiles.len());
    out.tiles = rects;
    out
}

impl<'a> Graph<'a> {
    fn new(tiles: &'a [Tile], links: &'a [Link], late_sources: bool) -> Self {
        let n = tiles.len();
        let mut next = vec![Vec::new(); n];
        for l in links {
            if !next[l.from].contains(&l.to) {
                next[l.from].push(l.to);
            }
        }
        // Links that some longer path runs alongside
        let reach = reachable(&next);
        let mut lanes: Vec<(usize, usize, Vec<usize>)> = Vec::new();
        for (i, l) in links.iter().enumerate() {
            if next[l.from].iter().any(|&mid| mid != l.to && reach[mid][l.to]) {
                match lanes.iter_mut().find(|(from, to, _)| (*from, *to) == (l.from, l.to)) {
                    Some((_, _, together)) => together.push(i),
                    None => lanes.push((l.from, l.to, vec![i])),
                }
            }
        }
        for (i, (from, to, _)) in lanes.iter().enumerate() {
            next[*from].retain(|x| x != to);
            next[*from].push(n + i);
            next.push(vec![*to]);
        }
        let reach = reachable(&next);
        let fed = (0..n).map(|i| links.iter().any(|l| l.to == i)).collect();
        Self { tiles, links, lanes, next, reach, fed, dropped: HashSet::new(), late_sources }
    }

    fn is_lane(&self, item: usize) -> bool {
        item >= self.tiles.len()
    }

    /// Tiles with nothing coming in, such as a volume setting, have nothing to show beside a longer branch,
    /// so they keep their height and sit at the bottom, by what they feed
    fn keeps_height(&self, item: usize) -> bool {
        !self.is_lane(item) && !self.fed[item]
    }

    /// Split into parts that aren't connected to each other, in left to right order
    fn components(&self, set: &[usize]) -> Vec<Vec<usize>> {
        let mut left: Vec<usize> = set.to_vec();
        let mut parts = Vec::new();
        while let Some(first) = left.first().copied() {
            let mut part = vec![first];
            left.remove(0);
            let mut at = 0;
            while at < part.len() {
                let a = part[at];
                at += 1;
                left.retain(|&b| {
                    let joined = self.next[a].contains(&b) || self.next[b].contains(&a);
                    if joined {
                        part.push(b);
                    }
                    !joined
                });
            }
            part.sort_unstable();
            parts.push(part);
        }
        // Follow the order of the ports they come from, then of those they go to
        let order = |part: &Vec<usize>| {
            let mean = |ports: Vec<usize>| {
                if ports.is_empty() { f32::MAX } else { ports.iter().sum::<usize>() as f32 / ports.len() as f32 }
            };
            let links = |item: &usize| match item.checked_sub(self.tiles.len()) {
                Some(lane) => self.lanes[lane].2.clone(),
                None => (0..self.links.len())
                    .filter(|&i| self.links[i].from == *item || self.links[i].to == *item)
                    .collect(),
            };
            let outside = |tile: usize| !part.contains(&tile);
            let all: Vec<Link> = part.iter().flat_map(links).map(|i| self.links[i]).collect();
            (
                mean(all.iter().filter(|l| outside(l.from)).map(|l| l.from_port).collect()),
                mean(all.iter().filter(|l| outside(l.to)).map(|l| l.to_port).collect()),
            )
        };
        parts.sort_by(|a, b| order(a).partial_cmp(&order(b)).unwrap_or(std::cmp::Ordering::Equal));
        parts
    }

    fn arrange(&mut self, set: &[usize]) -> Block {
        if let [one] = set {
            return Block::Item(*one);
        }
        let mut parts = self.components(set);
        if parts.len() > 1 {
            return Block::Parallel(parts.iter().map(|part| self.arrange(part)).collect());
        }
        let set = parts.pop().unwrap_or_default();

        // Nodes that every path goes through take the full width, with the rest in between
        let mut cuts: Vec<usize> = set.iter().copied()
            .filter(|&c| set.iter().all(|&x| x == c || self.reach[c][x] || self.reach[x][c]))
            .collect();
        if !cuts.is_empty() {
            cuts.sort_by_key(|&c| set.iter().filter(|&&x| self.reach[x][c]).count());
            let mut series = Vec::new();
            for i in 0..=cuts.len() {
                let between: Vec<usize> = set.iter().copied()
                    .filter(|x| !cuts.contains(x) && cuts.iter().filter(|&&c| self.reach[c][*x]).count() == i)
                    .collect();
                if !between.is_empty() {
                    series.push(self.arrange(&between));
                }
                if let Some(&cut) = cuts.get(i) {
                    series.push(Block::Item(cut));
                }
            }
            return Block::Series(series);
        }

        // The paths cross. Lanes aren't worth complicating things further
        let (lanes, tiles): (Vec<usize>, Vec<usize>) = set.iter().partition(|&&x| self.is_lane(x));
        if !lanes.is_empty() && !tiles.is_empty() {
            self.dropped.extend(lanes);
            return self.arrange(&tiles);
        }
        // Put the nodes that come first in a row above the rest
        let feeds = |y: usize, x: usize| y != x && self.next[y].contains(&x);
        let is_source = |x: usize| !set.iter().any(|&y| feeds(y, x));
        let (mut first, mut rest): (Vec<usize>, Vec<usize>) = set.iter().partition(|&&x| {
            is_source(x) && (!self.late_sources || self.next[x].iter().any(|&n| set.contains(&n) && set.iter().all(|&y| !feeds(y, n) || is_source(y))))
        });
        if first.is_empty() || rest.is_empty() {
            (first, rest) = (set[..1].to_vec(), set[1..].to_vec());
        }
        Block::Series(vec![self.arrange(&first), self.arrange(&rest)])
    }

    fn min_width(&self, block: &Block) -> f32 {
        match block {
            Block::Item(i) if self.is_lane(*i) => self.lane_width(*i),
            Block::Item(i) => self.tiles[*i].min_width,
            Block::Series(blocks) => blocks.iter().map(|b| self.min_width(b)).fold(0.0, f32::max),
            Block::Parallel(blocks) => {
                blocks.iter().map(|b| self.min_width(b)).sum::<f32>() + GAP * (blocks.len() - 1) as f32
            }
        }
    }

    fn lane_width(&self, item: usize) -> f32 {
        self.lanes[item - self.tiles.len()].2.len() as f32 * LANE_STEP
    }

    fn height(&self, block: &Block) -> f32 {
        match block {
            Block::Item(i) if self.is_lane(*i) => 0.0,
            Block::Item(i) => self.tiles[*i].height,
            Block::Series(blocks) => {
                blocks.iter().map(|b| self.height(b)).sum::<f32>() + GAP * (blocks.len() - 1) as f32
            }
            Block::Parallel(blocks) => blocks.iter().map(|b| self.height(b)).fold(0.0, f32::max),
        }
    }

    /// How much of its column's spare height a block takes: one part for each tile on its longest path
    fn stretch(&self, block: &Block, any: bool) -> f32 {
        match block {
            Block::Item(i) if self.keeps_height(*i) => 0.0,
            Block::Item(i) => (self.is_lane(*i) || any || self.tiles[*i].stretches) as u8 as f32,
            Block::Series(blocks) => blocks.iter().map(|b| self.stretch(b, any)).sum(),
            Block::Parallel(blocks) => blocks.iter().map(|b| self.stretch(b, any)).fold(0.0, f32::max),
        }
    }

    fn place(&self, block: &Block, rect: Rect, rects: &mut [Rect]) {
        match block {
            Block::Item(i) if self.keeps_height(*i) => {
                rects[*i] = Rect::from_min_max(pos2(rect.left(), rect.bottom() - self.tiles[*i].height), rect.max);
            }
            Block::Item(i) => rects[*i] = rect,
            Block::Series(blocks) => {
                let spare = (rect.height() - self.height(block)).max(0.0);
                let any = self.stretch(block, false) == 0.0;
                let total = self.stretch(block, any);
                // At the bottom if nothing stretches
                let mut y = rect.top() + if total == 0.0 { spare } else { 0.0 };
                let total = total.max(1.0);
                for b in blocks {
                    let height = self.height(b) + spare * self.stretch(b, any) / total;
                    self.place(b, Rect::from_min_size(pos2(rect.left(), y), vec2(rect.width(), height)), rects);
                    y += height + GAP;
                }
            }
            Block::Parallel(blocks) => {
                let is_lane = |b: &Block| matches!(b, Block::Item(i) if self.is_lane(*i));
                let columns = blocks.iter().filter(|b| !is_lane(b)).count().max(1) as f32;
                let spare = (rect.width() - self.min_width(block)).max(0.0) / columns;
                let mut x = rect.left();
                for b in blocks {
                    let width = self.min_width(b) + if is_lane(b) { 0.0 } else { spare };
                    self.place(b, Rect::from_min_size(pos2(x, rect.top()), vec2(width, rect.height())), rects);
                    x += width + GAP;
                }
            }
        }
    }

    fn draw_links(&self, rects: &[Rect], out: &mut Layout) {
        let tile = |i: usize| (!self.is_lane(i)).then_some(i);
        // The cables between each pair of items, in port order
        let mut runs: Vec<(usize, usize, Vec<usize>)> = Vec::new();
        for (i, l) in self.links.iter().enumerate() {
            let lane = self.lanes.iter().position(|(_, _, links)| links.contains(&i))
                .map(|lane| lane + self.tiles.len())
                .filter(|lane| !self.dropped.contains(lane));
            let steps = match lane {
                Some(lane) => vec![(l.from, lane), (lane, l.to)],
                None => vec![(l.from, l.to)],
            };
            for (a, b) in steps {
                match runs.iter_mut().find(|(x, y, _)| (*x, *y) == (a, b)) {
                    Some((_, _, links)) => links.push(i),
                    None => runs.push((a, b, vec![i])),
                }
            }
        }

        // Which positions along each tile's edges have a dot, so that others keep clear
        let mut taken: HashMap<(usize, bool), Vec<f32>> = HashMap::new();
        let lane_x = |item: usize, j: usize| rects[item].left() + (j as f32 + 0.5) * LANE_STEP;
        let mut apart = Vec::new();
        for (a, b, links) in &mut runs {
            links.sort_by_key(|&i| (self.links[i].from_port, self.links[i].to_port));
            let (ra, rb) = (rects[*a], rects[*b]);
            let shared = ra.x_range().intersection(rb.x_range());
            if (rb.top() - ra.bottom() - GAP).abs() > 1.0 || shared.span() < LANE_STEP - 1.0 {
                apart.push((*a, *b, links.clone()));
                continue;
            }
            for (j, &link) in links.iter().enumerate() {
                let x = if self.is_lane(*a) {
                    lane_x(*a, j)
                } else if self.is_lane(*b) {
                    lane_x(*b, j)
                } else {
                    shared.min + shared.span() * (j as f32 + 1.0) / (links.len() as f32 + 1.0)
                };
                taken.entry((*a, true)).or_default().push(x);
                taken.entry((*b, false)).or_default().push(x);
                let pos = pos2(x, (ra.bottom() + rb.top()) / 2.0);
                out.dots.push(Dot { link, pos, leaves: tile(*a), enters: tile(*b) });
            }
        }
        for (a, b, links) in apart {
            for (j, link) in links.into_iter().enumerate() {
                let mut end = |item: usize, bottom: bool, toward: f32| {
                    let r = rects[item];
                    let y = if bottom { r.bottom() + GAP / 2.0 } else { r.top() - GAP / 2.0 };
                    if self.is_lane(item) {
                        return pos2(lane_x(item, j), y);
                    }
                    let (min, max) = (r.left() + 12.0, (r.right() - 12.0).max(r.left() + 12.0));
                    let used = taken.entry((item, bottom)).or_default();
                    let want = toward.clamp(min, max);
                    let x = (0..40)
                        .map(|k| want + LANE_STEP * ((k + 1) / 2) as f32 * if k % 2 == 0 { 1.0 } else { -1.0 })
                        .find(|x| (min..=max).contains(x) && used.iter().all(|u| (u - x).abs() >= LANE_STEP - 1.0))
                        .unwrap_or(want);
                    used.push(x);
                    pos2(x, y)
                };
                let from = end(a, true, rects[b].center().x);
                let to = end(b, false, from.x);
                out.lines.push(Line { link, from, to, over_tiles: true });
                if tile(a).is_some() {
                    out.dots.push(Dot { link, pos: from, leaves: tile(a), enters: None });
                }
                if tile(b).is_some() {
                    out.dots.push(Dot { link, pos: to, leaves: None, enters: tile(b) });
                }
            }
        }
        for (i, (_, _, links)) in self.lanes.iter().enumerate() {
            let item = i + self.tiles.len();
            if self.dropped.contains(&item) {
                continue;
            }
            let mut links = links.clone();
            links.sort_by_key(|&i| (self.links[i].from_port, self.links[i].to_port));
            for (j, link) in links.into_iter().enumerate() {
                let x = lane_x(item, j);
                let (top, bottom) = (rects[item].top() - GAP / 2.0, rects[item].bottom() + GAP / 2.0);
                out.lines.push(Line { link, from: pos2(x, top), to: pos2(x, bottom), over_tiles: false });
            }
        }
    }
}

fn reachable(next: &[Vec<usize>]) -> Vec<Vec<bool>> {
    (0..next.len()).map(|start| {
        let mut seen = vec![false; next.len()];
        let mut todo = next[start].clone();
        while let Some(i) = todo.pop() {
            if !std::mem::replace(&mut seen[i], true) {
                todo.extend(&next[i]);
            }
        }
        seen
    }).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    const SMALL: Tile = Tile { min_width: 80.0, height: 44.0, stretches: true, is_output: false };

    fn run(n: usize, links: &[(usize, usize, usize, usize)]) -> Layout {
        let mut tiles = vec![SMALL; n];
        tiles[n - 1].is_output = true;
        let links: Vec<Link> = links.iter()
            .map(|&(from, from_port, to, to_port)| Link { from, from_port, to, to_port })
            .collect();
        let out = layout(&tiles, &links, 360.0);
        check(&out, &links);
        out
    }

    /// Whatever the graph, tiles don't overlap and every cable can be seen from end to end
    fn check(out: &Layout, links: &[Link]) {
        for (i, a) in out.tiles.iter().enumerate() {
            assert!(a.is_positive() && a.min.x >= 0.0 && a.max.x <= out.size.x + 0.1 && a.max.y <= out.size.y + 0.1);
            for b in &out.tiles[..i] {
                assert!(!a.shrink(0.5).intersects(b.shrink(0.5)), "{a:?} covers {b:?}");
            }
        }
        for (i, l) in links.iter().enumerate() {
            let dots: Vec<&Dot> = out.dots.iter().filter(|d| d.link == i).collect();
            assert!(dots.iter().any(|d| d.leaves == Some(l.from)) && dots.iter().any(|d| d.enters == Some(l.to)));
        }
    }

    #[test]
    fn a_chain_fills_the_width() {
        let out = run(3, &[(0, 0, 1, 0), (1, 0, 2, 0)]);
        assert!(out.tiles.iter().all(|r| r.width() == 360.0 && r.height() == 44.0));
        assert_eq!((out.dots.len(), out.lines.len(), out.loose_heading), (2, 0, None));
    }

    /// The case in the design sketch: two nodes beside three
    #[test]
    fn the_longest_branch_sets_the_height() {
        let out = run(7, &[(0, 0, 1, 0), (1, 0, 2, 0), (0, 1, 3, 0), (3, 0, 4, 0), (4, 0, 5, 0), (2, 0, 6, 0), (5, 0, 6, 1)]);
        let r = &out.tiles;
        assert_eq!([r[3], r[4], r[5]].map(|r| r.height()), [44.0; 3]);
        assert_eq!([r[1], r[2]].map(|r| r.height()), [70.0; 2]);
        assert!(r[1].right() < r[3].left(), "branches follow port order");
        assert_eq!((r[2].bottom(), r[6].width()), (r[5].bottom(), 360.0));
        assert!(out.lines.is_empty(), "every connected pair touches");
    }

    /// Like a volume setting beside an instrument's sound
    #[test]
    fn settings_beside_a_branch_stay_small() {
        let out = run(5, &[(0, 0, 1, 0), (1, 0, 2, 0), (2, 0, 3, 0), (4, 0, 3, 1)]);
        let r = &out.tiles;
        assert_eq!(r[4].height(), 44.0);
        assert_eq!(r[4].bottom(), r[2].bottom());
        assert!(r[4].left() > r[2].right() || r[4].right() < r[2].left());
    }

    #[test]
    fn a_cable_past_a_node_gets_a_lane() {
        let out = run(3, &[(0, 0, 1, 0), (1, 0, 2, 0), (0, 1, 2, 1)]);
        assert_eq!(out.tiles[1].width(), 360.0 - LANE_STEP - GAP);
        assert_eq!((out.lines.len(), out.lines[0].over_tiles), (1, false));
    }

    #[test]
    fn loose_nodes_go_below_without_narrowing_the_rest() {
        let out = run(3, &[(0, 0, 2, 0)]);
        assert_eq!(out.tiles[2].width(), 360.0);
        assert!(out.tiles[1].top() > out.loose_heading.unwrap() && out.loose_heading.unwrap() >= out.tiles[2].bottom());
    }

    #[test]
    fn crossing_paths_and_odd_graphs_still_work() {
        run(1, &[]);
        run(4, &[(0, 0, 2, 0), (0, 1, 3, 0), (1, 0, 3, 1)]);
        run(6, &[(0, 0, 2, 0), (0, 0, 3, 0), (1, 0, 3, 1), (1, 0, 4, 0), (2, 0, 5, 0), (3, 0, 5, 1), (4, 0, 5, 2), (0, 0, 5, 3)]);
        // Several cables between the same two nodes
        assert_eq!(run(2, &[(0, 0, 1, 0), (0, 1, 1, 1), (0, 2, 1, 2)]).dots.len(), 3);
        assert_eq!(layout(&[], &[], 300.0).tiles.len(), 0);
    }

    /// The instruments that come with the app, and the insides of their voices
    #[test]
    fn shipped_instruments_are_tidy() {
        let root = concat!(env!("CARGO_MANIFEST_DIR"), "/../../src/assets/instruments");
        let mut todo = vec![std::path::PathBuf::from(root)];
        let mut graphs = Vec::new();
        while let Some(path) = todo.pop() {
            if path.is_dir() {
                todo.extend(std::fs::read_dir(path).unwrap().map(|e| e.unwrap().path()));
            } else if let Some(g) = std::fs::read(&path).ok()
                .and_then(|b| serde_json::from_slice::<daw_backend::GraphPreset>(&b).ok())
            {
                let name = path.file_stem().unwrap().to_string_lossy().into_owned();
                for n in &g.nodes {
                    if let Some(t) = &n.template_graph {
                        graphs.push((format!("{name} voice"), (**t).clone()));
                    }
                }
                graphs.push((name, g));
            }
        }
        assert!(graphs.len() > 25);
        // Only a few cables, in the voices that branch most, may have to cross over a tile
        for (name, g) in graphs {
            let at = |id: u32| g.nodes.iter().position(|n| n.id == id).unwrap();
            let tiles: Vec<Tile> = g.nodes.iter()
                .map(|n| Tile { is_output: n.node_type.ends_with("Output"), ..SMALL })
                .collect();
            let links: Vec<Link> = g.connections.iter()
                .map(|c| Link { from: at(c.from_node), from_port: c.from_port, to: at(c.to_node), to_port: c.to_port })
                .collect();
            let out = layout(&tiles, &links, 360.0);
            check(&out, &links);
            let over = out.lines.iter().filter(|l| l.over_tiles).count();
            assert!(over <= tiles.len() / 5 && (over == 0 || name.ends_with("voice")), "{name} is tangled");
            println!("{name}: {} nodes, {:?}, {over} cables over tiles", tiles.len(), out.size);
            let mut rows: Vec<(usize, Rect)> = out.tiles.iter().copied().enumerate().collect();
            rows.sort_by(|a, b| (a.1.top(), a.1.left()).partial_cmp(&(b.1.top(), b.1.left())).unwrap());
            if name.ends_with("voice") {
                for (i, r) in rows {
                    println!("   {:<18} x {:>3.0}..{:<3.0} y {:>3.0}..{:.0}", g.nodes[i].node_type, r.left(), r.right(), r.top(), r.bottom());
                }
            }
        }
    }
}
