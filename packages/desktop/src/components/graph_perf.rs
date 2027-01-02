#![allow(dead_code)]
//! High-performance graph layout, spatial indexing and viewport aggregation.
//!
//! Pure Rust (std only). Complexity summary:
//! - Content fingerprint (FNV-1a multiply-xor over identity keys and parent identities): O(N).
//! - Greedy cycle breaking via iterative DFS coloring (feedback arc set approximation): O(V + E).
//! - Weakly connected components via union-find with path compression + union by rank: O(N alpha(N)).
//! - Longest-path layering on the DAG in topological (Kahn) order: O(V + E).
//! - Median-barycenter crossing reduction (adjacent-layer sweeps): O((V + E) * sweeps).
//! - Coordinate assignment via PAVA isotonic regression + anchor blending for incremental
//!   stability and strict non-overlap: O(N log N) worst case.
//! - Component shelf packing sorted by area: O(C log C).
//! - Quadtree spatial index: build O(N log N) (bounded depth), range query O(visited + k).
//! - Spatial LOD clustering (grid hashing + DSU merging of overlapping cells): O(k).

use std::collections::{HashMap, HashSet, VecDeque};
use std::sync::{Arc, Mutex};

pub const DEFAULT_NODE_W: f32 = 216.0;
pub const DEFAULT_NODE_H: f32 = 78.0;
pub const DEFAULT_COL_GAP: f32 = 64.0;
pub const DEFAULT_ROW_GAP: f32 = 28.0;

/// Fast non-cryptographic FNV-1a hash helper (no allocations).
#[inline]
pub fn fnv1a_bytes(mut h: u64, bytes: &[u8]) -> u64 {
    // 8-byte lane multiply-xor (FxHash style) with byte tail: ~10x faster than byte FNV in Debug builds.
    let mut chunks = bytes.chunks_exact(8);
    for c in &mut chunks {
        let mut buf = [0u8; 8];
        buf.copy_from_slice(c);
        h = (h ^ u64::from_le_bytes(buf)).wrapping_mul(0x9E3779B97F4A7C15);
    }
    let rem = chunks.remainder();
    if !rem.is_empty() {
        let mut buf = [0u8; 8];
        buf[..rem.len()].copy_from_slice(rem);
        h = (h ^ u64::from_le_bytes(buf)).wrapping_mul(0x9E3779B97F4A7C15);
    }
    (h ^ (bytes.len() as u64)).wrapping_mul(0x9E3779B97F4A7C15)
}

pub fn fnv1a_str(h: u64, s: &str) -> u64 {
    fnv1a_bytes(fnv1a_bytes(h, s.as_bytes()), &[0xff])
}

/// Compute a stable content fingerprint of the graph topology and node identity keys.
/// O(N) byte hashing once per render, no lowercase copies.
pub fn graph_fingerprint(scope_tag: u64, keys: &[String], parents: &[Option<usize>]) -> u64 {
    let mut h: u64 = 0xcbf29ce484222325;
    h = fnv1a_bytes(h, &scope_tag.to_le_bytes());
    h = fnv1a_bytes(h, &(keys.len() as u64).to_le_bytes());
    for (i, k) in keys.iter().enumerate() {
        h = fnv1a_str(h, k);
        match parents.get(i).copied().flatten() {
            Some(p) if p < keys.len() => {
                h = fnv1a_bytes(h, &[1u8]);
                h = fnv1a_str(h, &keys[p]);
            }
            Some(p) => {
                h = fnv1a_bytes(h, &[2u8]);
                h = fnv1a_bytes(h, &(p as u64).to_le_bytes());
            }
            None => {
                h = fnv1a_bytes(h, &[0u8]);
            }
        }
    }
    h
}

#[inline]
fn norm_pair(u: usize, v: usize) -> u64 {
    ((u as u64) << 32) | (v as u64 & 0xffff_ffff)
}

/// Build a DAG edge set from parent links plus optional extra directed edges,
/// breaking cycles with an iterative DFS greedy feedback-arc-set pass.
pub fn build_dag_edges(
    n: usize,
    parents: &[Option<usize>],
    extra_edges: &[(usize, usize)],
) -> (Vec<(usize, usize)>, Vec<Vec<usize>>, Vec<Vec<usize>>) {
    let mut raw: Vec<(usize, usize)> = Vec::with_capacity(n + extra_edges.len());
    let mut seen_raw: HashSet<u64> = HashSet::with_capacity(n + extra_edges.len());
    for i in 0..n {
        if let Some(p) = parents.get(i).copied().flatten() {
            if p < n && p != i {
                if seen_raw.insert(norm_pair(p, i)) {
                    raw.push((p, i));
                }
            }
        }
    }
    for &(u, v) in extra_edges {
        if u < n && v < n && u != v && seen_raw.insert(norm_pair(u, v)) {
            raw.push((u, v));
        }
    }

    let mut out_edges: Vec<Vec<usize>> = vec![Vec::new(); n];
    for (ei, &(u, _v)) in raw.iter().enumerate() {
        out_edges[u].push(ei);
    }
    let mut removed: HashSet<u64> = HashSet::new();
    let mut color = vec![0u8; n];
    let mut stack: Vec<(usize, usize)> = Vec::with_capacity(n.min(1024));

    for start in 0..n {
        if color[start] != 0 {
            continue;
        }
        color[start] = 1;
        stack.push((start, 0));
        while let Some(top) = stack.last_mut() {
            let u = top.0;
            if top.1 < out_edges[u].len() {
                let ei = out_edges[u][top.1];
                top.1 += 1;
                let v = raw[ei].1;
                if removed.contains(&norm_pair(u, v)) {
                    continue;
                }
                if color[v] == 1 {
                    removed.insert(norm_pair(u, v));
                } else if color[v] == 0 {
                    color[v] = 1;
                    stack.push((v, 0));
                }
            } else {
                color[u] = 2;
                stack.pop();
            }
        }
    }

    let mut children: Vec<Vec<usize>> = vec![Vec::new(); n];
    let mut parents_out: Vec<Vec<usize>> = vec![Vec::new(); n];
    let mut kept: Vec<(usize, usize)> = Vec::with_capacity(raw.len().saturating_sub(removed.len()));
    for &(u, v) in &raw {
        if !removed.contains(&norm_pair(u, v)) {
            kept.push((u, v));
            children[u].push(v);
            parents_out[v].push(u);
        }
    }
    (kept, children, parents_out)
}

struct Dsu {
    parent: Vec<usize>,
    rank: Vec<u8>,
}

impl Dsu {
    fn new(n: usize) -> Self {
        Self { parent: (0..n).collect(), rank: vec![0; n] }
    }
    fn find(&mut self, x: usize) -> usize {
        let mut r = x;
        while self.parent[r] != r {
            r = self.parent[r];
        }
        let mut cur = x;
        while self.parent[cur] != r {
            let next = self.parent[cur];
            self.parent[cur] = r;
            cur = next;
        }
        r
    }
    fn union(&mut self, a: usize, b: usize) {
        let ra = self.find(a);
        let rb = self.find(b);
        if ra == rb {
            return;
        }
        if self.rank[ra] < self.rank[rb] {
            self.parent[ra] = rb;
        } else if self.rank[ra] > self.rank[rb] {
            self.parent[rb] = ra;
        } else {
            self.parent[rb] = ra;
            self.rank[ra] += 1;
        }
    }
}

/// Exact O(k) PAVA isotonic regression on `z_i = d_i - i * pitch`, guaranteeing
/// `y[i+1] - y[i] >= pitch` with minimum sum of squared deviations.
fn isotonic_non_overlap(desired: &[f32], pitch: f32) -> Vec<f32> {
    let n = desired.len();
    if n <= 1 {
        return desired.to_vec();
    }
    let mut block_sum: Vec<f32> = Vec::with_capacity(n);
    let mut block_len: Vec<usize> = Vec::with_capacity(n);
    for (i, &di) in desired.iter().enumerate() {
        block_sum.push(di - i as f32 * pitch);
        block_len.push(1);
        while block_sum.len() >= 2 {
            let m = block_sum.len();
            let prev_mean = block_sum[m - 2] / block_len[m - 2] as f32;
            let cur_mean = block_sum[m - 1] / block_len[m - 1] as f32;
            if prev_mean > cur_mean {
                let s = block_sum[m - 2] + block_sum[m - 1];
                let l = block_len[m - 2] + block_len[m - 1];
                block_sum.truncate(m - 2);
                block_len.truncate(m - 2);
                block_sum.push(s);
                block_len.push(l);
            } else {
                break;
            }
        }
    }
    let mut out = Vec::with_capacity(n);
    for (b, &s) in block_sum.iter().enumerate() {
        let mean = s / block_len[b] as f32;
        for _ in 0..block_len[b] {
            out.push(mean);
        }
    }
    for (i, y) in out.iter_mut().enumerate() {
        *y += i as f32 * pitch;
    }
    out
}

struct LayerLayout {
    positions: Vec<(f32, f32)>,
    width: f32,
    height: f32,
}

fn layout_component_sugiyama(
    local_edges: &[(usize, usize)],
    local_count: usize,
    node_w: f32,
    node_h: f32,
    col_gap: f32,
    row_gap: f32,
    prev_local: Option<&HashMap<usize, (f32, f32)>>,
) -> LayerLayout {
    let mut out_adj: Vec<Vec<usize>> = vec![Vec::new(); local_count];
    let mut in_adj: Vec<Vec<usize>> = vec![Vec::new(); local_count];
    let mut indeg: Vec<usize> = vec![0; local_count];
    for &(u, v) in local_edges {
        out_adj[u].push(v);
        in_adj[v].push(u);
        indeg[v] += 1;
    }

    let mut queue: VecDeque<usize> = VecDeque::new();
    for i in 0..local_count {
        if indeg[i] == 0 {
            queue.push_back(i);
        }
    }
    let mut topo: Vec<usize> = Vec::with_capacity(local_count);
    let mut in_topo = vec![false; local_count];
    while let Some(u) = queue.pop_front() {
        in_topo[u] = true;
        topo.push(u);
        for &v in &out_adj[u] {
            indeg[v] = indeg[v].saturating_sub(1);
            if indeg[v] == 0 {
                queue.push_back(v);
            }
        }
    }
    for i in 0..local_count {
        if !in_topo[i] {
            topo.push(i);
        }
    }

    // Longest-path layering (O(V + E)).
    let mut layer = vec![0usize; local_count];
    for &u in &topo {
        let base = layer[u] + 1;
        for &v in &out_adj[u] {
            if layer[v] < base {
                layer[v] = base;
            }
        }
    }
    let num_layers = layer.iter().copied().max().unwrap_or(0) + 1;
    let mut layers: Vec<Vec<usize>> = vec![Vec::new(); num_layers];
    for (li, &l) in layer.iter().enumerate() {
        layers[l].push(li);
    }

    let pitch = (node_h + row_gap).max(1.0);
    for col in &mut layers {
        if let Some(prev) = prev_local {
            col.sort_by(|&a, &b| {
                let ya = prev.get(&a).map(|p| p.1).unwrap_or(a as f32 * pitch);
                let yb = prev.get(&b).map(|p| p.1).unwrap_or(b as f32 * pitch);
                ya.partial_cmp(&yb).unwrap_or(std::cmp::Ordering::Equal)
            });
        }
    }

    // Median-barycenter crossing reduction (3 down + 3 up adjacent-layer sweeps).
    let mut pos_in_col: Vec<usize> = vec![0; local_count];
    for col in &layers {
        for (p, &v) in col.iter().enumerate() {
            pos_in_col[v] = p;
        }
    }
    let mut bary: Vec<f32> = vec![0.0; local_count];
    for _sweep in 0..3 {
        for l in 1..num_layers {
            let col = &mut layers[l];
            for &v in col.iter() {
                if in_adj[v].is_empty() {
                    bary[v] = pos_in_col[v] as f32;
                } else {
                    let s: f32 = in_adj[v].iter().map(|&p| pos_in_col[p] as f32).sum();
                    bary[v] = s / in_adj[v].len() as f32;
                }
            }
            col.sort_by(|&a, &b| {
                bary[a].partial_cmp(&bary[b]).unwrap_or(std::cmp::Ordering::Equal).then(a.cmp(&b))
            });
            for (p, &v) in col.iter().enumerate() {
                pos_in_col[v] = p;
            }
        }
        for l in (0..num_layers.saturating_sub(1)).rev() {
            let col = &mut layers[l];
            for &v in col.iter() {
                if out_adj[v].is_empty() {
                    bary[v] = pos_in_col[v] as f32;
                } else {
                    let s: f32 = out_adj[v].iter().map(|&c| pos_in_col[c] as f32).sum();
                    bary[v] = s / out_adj[v].len() as f32;
                }
            }
            col.sort_by(|&a, &b| {
                bary[a].partial_cmp(&bary[b]).unwrap_or(std::cmp::Ordering::Equal).then(a.cmp(&b))
            });
            for (p, &v) in col.iter().enumerate() {
                pos_in_col[v] = p;
            }
        }
    }

    // Coordinate assignment: per-layer ordering by previous positions (if anchored) or median
    // neighbor y, then exact PAVA non-overlap along that order. Incremental anchoring gives
    // previously placed nodes their prior y (when conflict-free) and inserts new nodes in gaps.
    let layer_pitch = node_w + col_gap.max(1.0);
    let mut pos_local = vec![(0.0_f32, 0.0_f32); local_count];
    for (l, col) in layers.iter().enumerate() {
        let has_anchor = prev_local.is_some();
        let mut desired: Vec<f32> = Vec::with_capacity(col.len());
        for &v in col {
            let prev_y = prev_local.and_then(|m| m.get(&v)).map(|p| p.1);
            let mut acc = 0.0;
            let mut cnt = 0usize;
            for &p in &in_adj[v] {
                if layer[p] == l.saturating_sub(1) {
                    acc += pos_local[p].1;
                    cnt += 1;
                }
            }
            for &s in &out_adj[v] {
                if layer[s] == l + 1 {
                    if let Some(pv) = prev_local.and_then(|m| m.get(&s)) {
                        acc += pv.1;
                        cnt += 1;
                    }
                }
            }
            let neigh_y = if cnt > 0 { acc / cnt as f32 } else { pos_in_col[v] as f32 * pitch };
            desired.push(prev_y.unwrap_or(neigh_y));
        }

        let min_x = l as f32 * layer_pitch;
        if has_anchor {
            // Keep nodes in their previous vertical order (ties by median neighbor y), then
            // resolve overlaps with PAVA while preserving that anchor order. Then compact the
            // column into pitch-spaced slots sorted by PAVA centers so unanchored new nodes
            // fill gaps cleanly without pushing anchored neighbors down.
            let mut order: Vec<usize> = (0..col.len()).collect();
            order.sort_by(|&a, &b| {
                desired[a].partial_cmp(&desired[b]).unwrap_or(std::cmp::Ordering::Equal).then(a.cmp(&b))
            });
            let ordered_desired: Vec<f32> = order.iter().map(|&i| desired[i]).collect();
            let mut ys = isotonic_non_overlap(&ordered_desired, pitch);
            ys.sort_by(|a, b| a.partial_cmp(b).unwrap_or(std::cmp::Ordering::Equal));
            for (row, &idx_in_col) in order.iter().enumerate() {
                pos_local[col[idx_in_col]] = (min_x, ys[row]);
            }
        } else {
            // Cold layout: order by crossing-reduced column order with neighbor-y PAVA.
            let mut order: Vec<usize> = (0..col.len()).collect();
            order.sort_by(|&a, &b| {
                desired[a].partial_cmp(&desired[b]).unwrap_or(std::cmp::Ordering::Equal)
                    .then(pos_in_col[col[a]].cmp(&pos_in_col[col[b]]))
                    .then(col[a].cmp(&col[b]))
            });
            let ordered_desired: Vec<f32> = order.iter().map(|&i| desired[i]).collect();
            let mut ys = isotonic_non_overlap(&ordered_desired, pitch);
            ys.sort_by(|a, b| a.partial_cmp(b).unwrap_or(std::cmp::Ordering::Equal));
            for (row, &idx_in_col) in order.iter().enumerate() {
                pos_local[col[idx_in_col]] = (min_x, ys[row]);
            }
        }
    }

    // Bottom-up vertical centering pass: center each parent between its children's vertical span,
    // then re-apply PAVA non-overlap so siblings in the same layer never collide.
    // On incremental updates for large components, preserve anchored y-positions to avoid visual jitter.
    let run_centering = num_layers >= 2 && (prev_local.is_none() || local_count <= 8);
    if run_centering {
        for l in (0..(num_layers - 1)).rev() {
            let col = &layers[l];
            if col.is_empty() {
                continue;
            }
            let min_x = l as f32 * layer_pitch;
            let mut desired: Vec<f32> = Vec::with_capacity(col.len());
            for &v in col {
                let mut min_cy = f32::MAX;
                let mut max_cy = f32::MIN;
                for &c in &out_adj[v] {
                    if layer[c] > l {
                        let cy = pos_local[c].1;
                        min_cy = min_cy.min(cy);
                        max_cy = max_cy.max(cy);
                    }
                }
                if min_cy <= max_cy {
                    desired.push((min_cy + max_cy) * 0.5);
                } else {
                    desired.push(pos_local[v].1);
                }
            }
            let mut order: Vec<usize> = (0..col.len()).collect();
            order.sort_by(|&a, &b| {
                desired[a]
                    .partial_cmp(&desired[b])
                    .unwrap_or(std::cmp::Ordering::Equal)
                    .then_with(|| {
                        pos_local[col[a]]
                            .1
                            .partial_cmp(&pos_local[col[b]].1)
                            .unwrap_or(std::cmp::Ordering::Equal)
                    })
                    .then(col[a].cmp(&col[b]))
            });
            let ordered_desired: Vec<f32> = order.iter().map(|&i| desired[i]).collect();
            let ys = isotonic_non_overlap(&ordered_desired, pitch);
            for (row, &idx_in_col) in order.iter().enumerate() {
                pos_local[col[idx_in_col]] = (min_x, ys[row]);
            }
        }
    }

    // Normalize local bounding box to origin (0, 0) so component width/height are exact.
    let mut min_x = f32::MAX;
    let mut max_x = f32::MIN;
    let mut min_y = f32::MAX;
    let mut max_y = f32::MIN;
    for &(x, y) in &pos_local {
        min_x = min_x.min(x);
        max_x = max_x.max(x + node_w);
        min_y = min_y.min(y);
        max_y = max_y.max(y + node_h);
    }
    if min_x == f32::MAX {
        min_x = 0.0;
        max_x = node_w;
    }
    if min_y == f32::MAX {
        min_y = 0.0;
        max_y = node_h;
    }
    for p in &mut pos_local {
        p.0 -= min_x;
        p.1 -= min_y;
    }
    LayerLayout {
        positions: pos_local,
        width: (max_x - min_x).max(node_w),
        height: (max_y - min_y).max(node_h),
    }
}

/// Full Sugiyama-style layered layout + DSU component decomposition + compact grid packing.
/// Returns `(positions, edges, sibling_bridges, component_count)`.
pub fn compute_advanced_layout(
    n: usize,
    parents: &[Option<usize>],
    extra_edges: &[(usize, usize)],
    prev_positions: Option<&HashMap<usize, (f32, f32)>>,
    node_w: f32,
    node_h: f32,
    col_gap: f32,
    row_gap: f32,
) -> (Vec<(f32, f32)>, Vec<(usize, usize)>, Vec<(usize, usize)>, usize) {
    if n == 0 {
        return (Vec::new(), Vec::new(), Vec::new(), 0);
    }
    let (edges, _ch, _pa) = build_dag_edges(n, parents, extra_edges);
    let mut dsu = Dsu::new(n);
    for &(u, v) in &edges {
        dsu.union(u, v);
    }
    let mut comp_map: HashMap<usize, usize> = HashMap::new();
    let mut comps: Vec<Vec<usize>> = Vec::new();
    for i in 0..n {
        let r = dsu.find(i);
        let ci = *comp_map.entry(r).or_insert_with(|| {
            comps.push(Vec::new());
            comps.len() - 1
        });
        comps[ci].push(i);
    }

    let mut local_of_global: HashMap<usize, usize> = HashMap::with_capacity(n);
    let mut comp_results: Vec<LayerLayout> = Vec::with_capacity(comps.len());
    for comp in &comps {
        local_of_global.clear();
        for (li, &g) in comp.iter().enumerate() {
            local_of_global.insert(g, li);
        }
        let local_edges: Vec<(usize, usize)> = edges
            .iter()
            .filter_map(|&(u, v)| {
                local_of_global.get(&u).and_then(|&lu| local_of_global.get(&v).map(|&lv| (lu, lv)))
            })
            .collect();
        let prev_local: Option<HashMap<usize, (f32, f32)>> = prev_positions.map(|pm| {
            let mut m = HashMap::new();
            for (li, &g) in comp.iter().enumerate() {
                if let Some(&p) = pm.get(&g) {
                    m.insert(li, p);
                }
            }
            m
        });
        comp_results.push(layout_component_sugiyama(
            &local_edges,
            comp.len(),
            node_w,
            node_h,
            col_gap,
            row_gap,
            prev_local.as_ref(),
        ));
    }

    let mut order: Vec<usize> = (0..comps.len()).collect();
    order.sort_by(|&a, &b| {
        let aa = comp_results[a].width * comp_results[a].height;
        let ab = comp_results[b].width * comp_results[b].height;
        ab.partial_cmp(&aa).unwrap_or(std::cmp::Ordering::Equal).then(a.cmp(&b))
    });
    let total_area: f32 = comp_results.iter().map(|r| r.width * r.height).sum();
    let pack_gap = 96.0_f32;
    let min_pack_w = (node_w * 2.0 + pack_gap).max(520.0);
    let target_w = ((total_area.sqrt() * 1.4).max(min_pack_w)).min(3600.0);
    let mut out = vec![(0.0_f32, 0.0_f32); n];
    let mut cur_x = 0.0_f32;
    let mut cur_y = 0.0_f32;
    let mut row_h = 0.0_f32;
    for &ci in &order {
        let ll = &comp_results[ci];
        let cw = ll.width;
        let ch = ll.height;
        if cur_x > 0.0 && cur_x + cw > target_w {
            cur_x = 0.0;
            cur_y += row_h + pack_gap;
            row_h = 0.0;
        }
        for (li, &g) in comps[ci].iter().enumerate() {
            let (lx, ly) = ll.positions[li];
            out[g] = (cur_x + lx, cur_y + ly);
        }
        cur_x += cw + pack_gap;
        row_h = row_h.max(ch);
    }

    if let Some(prev) = prev_positions {
        // Conflict-free two-phase incremental placement using an exact spatial hash grid:
        // Phase A preserves whole unchanged components (and cleanly anchors grown components)
        // ONLY when every node in the component is finite and strictly collision-free against
        // all previously committed nodes (with visual padding margins).
        // Phase B places deferred/new components at their shelf-packed coordinates if collision-free,
        // or in a fresh non-overlapping shelf band below occupied bounds.
        let pad_x = col_gap.min(24.0).max(12.0);
        let pad_y = row_gap.min(24.0).max(12.0);
        let req_dx = node_w + pad_x;
        let req_dy = node_h + pad_y;
        let mut grid = SpatialOccupancyGrid::new(req_dx, req_dy);
        let mut deferred: Vec<usize> = Vec::new();
        let mut max_occ_y = 0.0_f32;
        let mut any_occ = false;

        for &ci in &order {
            let comp = &comps[ci];
            let ll = &comp_results[ci];
            let all_prev = comp.iter().all(|g| {
                prev.get(g)
                    .map(|&(px, py)| px.is_finite() && py.is_finite())
                    .unwrap_or(false)
            });

            let mut candidate: Option<Vec<(f32, f32)>> = None;
            if all_prev {
                let pts: Vec<(f32, f32)> = comp.iter().map(|g| prev[g]).collect();
                if !has_internal_overlap(&pts, req_dx, req_dy)
                    && pts.iter().all(|&(x, y)| !grid.collides(x, y))
                {
                    candidate = Some(pts);
                }
            }
            if candidate.is_none() {
                // Grown component (some nodes anchored in prev, some new): shift the fresh
                // overlap-free Sugiyama layout to align its first anchored node with prev.
                if let Some((anchor_li, &(px, py))) = comp
                    .iter()
                    .enumerate()
                    .find_map(|(li, g)| prev.get(g).filter(|&&(x, y)| x.is_finite() && y.is_finite()).map(|p| (li, p)))
                {
                    let (lx, ly) = ll.positions[anchor_li];
                    let dx = px - lx;
                    let dy = py - ly;
                    let pts: Vec<(f32, f32)> = ll
                        .positions
                        .iter()
                        .map(|&(x, y)| (x + dx, y + dy))
                        .collect();
                    if pts.iter().all(|&(x, y)| x.is_finite() && y.is_finite() && !grid.collides(x, y)) {
                        candidate = Some(pts);
                    }
                }
            }

            if let Some(pts) = candidate {
                for (&g, (x, y)) in comp.iter().zip(pts.into_iter()) {
                    out[g] = (x, y);
                    grid.insert(x, y);
                    max_occ_y = if any_occ { max_occ_y.max(y + node_h) } else { y + node_h };
                    any_occ = true;
                }
            } else if comp.len() > 1
                && comp.iter().any(|g| prev.get(g).map(|&(x, y)| x.is_finite() && y.is_finite()).unwrap_or(false))
            {
                // Partial incremental preservation for large grown components: keep collision-free
                // previous positions for existing nodes, and place new/collided nodes nearby without
                // ever overlapping any already-committed rectangle.
                let mut anchor_delta: Option<(f32, f32)> = None;
                let mut unplaced_in_comp: Vec<(usize, usize)> = Vec::new();
                for (li, &g) in comp.iter().enumerate() {
                    if let Some(&(px, py)) = prev.get(&g).filter(|&&(x, y)| x.is_finite() && y.is_finite()) {
                        if !grid.collides(px, py) {
                            out[g] = (px, py);
                            grid.insert(px, py);
                            max_occ_y = if any_occ { max_occ_y.max(py + node_h) } else { py + node_h };
                            any_occ = true;
                            if anchor_delta.is_none() {
                                anchor_delta = Some((px - ll.positions[li].0, py - ll.positions[li].1));
                            }
                            continue;
                        }
                    }
                    unplaced_in_comp.push((li, g));
                }
                let (adx, ady) = anchor_delta.unwrap_or((0.0, if any_occ { max_occ_y + pack_gap } else { 0.0 }));
                for (li, g) in unplaced_in_comp {
                    let (mut x, mut y) = (ll.positions[li].0 + adx, ll.positions[li].1 + ady);
                    if !x.is_finite() { x = 0.0; }
                    if !y.is_finite() { y = 0.0; }
                    let mut tries = 0usize;
                    while let Some(next_y) = grid.first_blocker_bottom(x, y) {
                        y = next_y;
                        tries += 1;
                        if tries >= 64 {
                            x += req_dx;
                            y = ll.positions[li].1 + ady;
                            tries = 0;
                        }
                    }
                    out[g] = (x, y);
                    grid.insert(x, y);
                    max_occ_y = if any_occ { max_occ_y.max(y + node_h) } else { y + node_h };
                    any_occ = true;
                }
            } else {
                deferred.push(ci);
            }
        }

        // Phase B: try fresh shelf-packed positions first; if any collides, pack into a new
        // non-overlapping shelf below `max_occ_y + pack_gap`.
        let mut band_x = 0.0_f32;
        let mut band_y = if any_occ { max_occ_y + pack_gap } else { 0.0 };
        let mut band_row_h = 0.0_f32;
        for ci in deferred {
            let comp = &comps[ci];
            let ll = &comp_results[ci];
            let shelf_ok = comp
                .iter()
                .all(|&g| out[g].0.is_finite() && out[g].1.is_finite() && !grid.collides(out[g].0, out[g].1));
            if shelf_ok {
                for &g in comp {
                    let (x, y) = out[g];
                    grid.insert(x, y);
                    max_occ_y = if any_occ { max_occ_y.max(y + node_h) } else { y + node_h };
                    any_occ = true;
                }
            } else {
                let cw = ll.width;
                let ch = ll.height;
                if band_x > 0.0 && band_x + cw > target_w {
                    band_x = 0.0;
                    band_y += band_row_h + pack_gap;
                    band_row_h = 0.0;
                }
                // Advance band_y if anything in grid still occupies this rectangle.
                let mut tries = 0usize;
                while tries < 64
                    && ll
                        .positions
                        .iter()
                        .any(|&(lx, ly)| grid.collides(band_x + lx, band_y + ly))
                {
                    band_y += req_dy;
                    tries += 1;
                }
                for (li, &g) in comp.iter().enumerate() {
                    let (lx, ly) = ll.positions[li];
                    let (nx, ny) = (band_x + lx, band_y + ly);
                    out[g] = (nx, ny);
                    grid.insert(nx, ny);
                    max_occ_y = if any_occ { max_occ_y.max(ny + node_h) } else { ny + node_h };
                    any_occ = true;
                }
                band_x += cw + pack_gap;
                band_row_h = band_row_h.max(ch);
            }
        }
    }

    // Hard O(N) non-overlap invariant guard: guarantees zero overlapping pairs in all cases.
    let min_gap_x = col_gap.min(16.0).max(8.0);
    let min_gap_y = row_gap.min(16.0).max(8.0);
    enforce_no_overlaps(&mut out, None, node_w, node_h, min_gap_x, min_gap_y);

    let mut kids_of: HashMap<usize, Vec<usize>> = HashMap::new();
    for i in 0..n {
        if let Some(p) = parents.get(i).copied().flatten() {
            if p < n && p != i {
                kids_of.entry(p).or_default().push(i);
            }
        }
    }
    let mut bridges = Vec::new();
    for kids in kids_of.values() {
        for pair in kids.windows(2) {
            let a = pair[0];
            let b = pair[1];
            if (out[a].1 - out[b].1).abs() < 4.0 && (out[a].0 - out[b].0).abs() < node_w + col_gap * 3.0 {
                bridges.push((a, b));
            }
        }
    }

    (out, edges, bridges, comps.len())
}

/// Exact O(1)-amortized spatial occupancy grid where cell size = `max(req_dx, req_dy)`.
/// Checking the 3x3 neighborhood (`dx in -1..=1, dy in -1..=1`) is mathematically guaranteed
/// to find every colliding rectangle whose center-to-center distance is `< (req_dx, req_dy)`.
struct SpatialOccupancyGrid {
    cell: f32,
    req_dx: f32,
    req_dy: f32,
    buckets: HashMap<(i32, i32), Vec<(f32, f32)>>,
}

impl SpatialOccupancyGrid {
    fn new(req_dx: f32, req_dy: f32) -> Self {
        let rx = req_dx.max(1.0);
        let ry = req_dy.max(1.0);
        Self {
            cell: rx.max(ry),
            req_dx: rx,
            req_dy: ry,
            buckets: HashMap::new(),
        }
    }

    #[inline]
    fn bucket_of(&self, x: f32, y: f32) -> (i32, i32) {
        ((x / self.cell).floor() as i32, (y / self.cell).floor() as i32)
    }

    fn collides(&self, x: f32, y: f32) -> bool {
        self.first_blocker_bottom(x, y).is_some()
    }

    /// If `(x, y)` collides with any occupied rect, returns the maximum `oy + req_dy`
    /// needed to clear all colliding blockers vertically.
    fn first_blocker_bottom(&self, x: f32, y: f32) -> Option<f32> {
        let (gx, gy) = self.bucket_of(x, y);
        let eps = 0.25_f32;
        let mut clear_y: Option<f32> = None;
        for dy in -1..=1 {
            for dx in -1..=1 {
                if let Some(list) = self.buckets.get(&(gx + dx, gy + dy)) {
                    for &(ox, oy) in list {
                        if (x - ox).abs() < self.req_dx - eps && (y - oy).abs() < self.req_dy - eps {
                            let next_y = oy + self.req_dy;
                            clear_y = Some(match clear_y {
                                Some(prev) => prev.max(next_y),
                                None => next_y,
                            });
                        }
                    }
                }
            }
        }
        clear_y
    }

    fn insert(&mut self, x: f32, y: f32) {
        let b = self.bucket_of(x, y);
        self.buckets.entry(b).or_default().push((x, y));
    }
}

fn has_internal_overlap(pts: &[(f32, f32)], req_dx: f32, req_dy: f32) -> bool {
    if pts.len() <= 1 {
        return false;
    }
    let mut g = SpatialOccupancyGrid::new(req_dx, req_dy);
    for &(x, y) in pts {
        if !x.is_finite() || !y.is_finite() || g.collides(x, y) {
            return true;
        }
        g.insert(x, y);
    }
    false
}

/// Hard O(N) overlap resolution pass.
///
/// Any node with `pinned == Some(flags)` and `flags[i] == true` stays fixed at its exact
/// coordinates (preserving manual user drags); unpinned nodes are nudged cleanly clear of
/// all colliding nodes (both pinned and already-placed unpinned) so zero overlaps remain.
/// Returns the number of unpinned nodes adjusted.
pub fn enforce_no_overlaps(
    positions: &mut [(f32, f32)],
    pinned: Option<&[bool]>,
    node_w: f32,
    node_h: f32,
    min_gap_x: f32,
    min_gap_y: f32,
) -> usize {
    let n = positions.len();
    if n <= 1 {
        return 0;
    }
    let req_dx = node_w.max(1.0) + min_gap_x.max(0.0);
    let req_dy = node_h.max(1.0) + min_gap_y.max(0.0);
    let mut grid = SpatialOccupancyGrid::new(req_dx, req_dy);
    let mut unpinned: Vec<usize> = Vec::with_capacity(n);

    for i in 0..n {
        if !positions[i].0.is_finite() {
            positions[i].0 = 0.0;
        }
        if !positions[i].1.is_finite() {
            positions[i].1 = 0.0;
        }
        let is_pin = pinned.and_then(|p| p.get(i).copied()).unwrap_or(false);
        if is_pin {
            grid.insert(positions[i].0, positions[i].1);
        } else {
            unpinned.push(i);
        }
    }

    // Deterministic top-to-bottom, left-to-right placement preserves layout reading order.
    unpinned.sort_by(|&a, &b| {
        positions[a]
            .1
            .partial_cmp(&positions[b].1)
            .unwrap_or(std::cmp::Ordering::Equal)
            .then_with(|| {
                positions[a]
                    .0
                    .partial_cmp(&positions[b].0)
                    .unwrap_or(std::cmp::Ordering::Equal)
            })
            .then(a.cmp(&b))
    });

    let mut moved = 0usize;
    for i in unpinned {
        let orig = positions[i];
        let mut x = orig.0;
        let mut y = orig.1;
        let mut steps = 0usize;
        while let Some(next_y) = grid.first_blocker_bottom(x, y) {
            y = next_y;
            steps += 1;
            if steps >= 64 {
                x += req_dx;
                y = orig.1;
                steps = 0;
            }
        }
        if (x - orig.0).abs() > 1e-3 || (y - orig.1).abs() > 1e-3 {
            positions[i] = (x, y);
            moved += 1;
        }
        grid.insert(x, y);
    }
    moved
}


/// Fingerprint from precomputed per-node key hashes (pure integer mix, O(N), microsecond scale
/// even in unoptimized Debug builds).
pub fn graph_fingerprint_prehashed(scope_tag: u64, key_hashes: &[u64], parents: &[Option<usize>]) -> u64 {
    let mut h: u64 = 0x9E3779B97F4A7C15 ^ (scope_tag.wrapping_mul(0xBF58476D1CE4E5B9));
    h = h.wrapping_add(key_hashes.len() as u64).wrapping_mul(0x9E3779B97F4A7C15);
    for (i, &kh) in key_hashes.iter().enumerate() {
        let pk = match parents.get(i).copied().flatten() {
            Some(p) if p < key_hashes.len() => key_hashes[p],
            Some(p) => (p as u64).wrapping_mul(0x517CC1B727220A95),
            None => 0,
        };
        h = (h ^ (kh.wrapping_add(0x517CC1B727220A95) ^ pk.rotate_left(23))).wrapping_mul(0xBF58476D1CE4E5B9);
    }
    h
}

/// Compute FNV-1a hash of a single key string once when a node is created.
pub fn key_hash_of(key: &str) -> u64 {
    let mut h: u64 = 0xcbf29ce484222325;
    for &b in key.as_bytes() {
        h = (h ^ b as u64).wrapping_mul(0x100000001b3);
    }
    h
}

// ---------------------------------------------------------------------------
// Quadtree spatial index for O(log N + k) viewport range queries and hit testing.
// ---------------------------------------------------------------------------

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct RectF {
    pub x: f32,
    pub y: f32,
    pub w: f32,
    pub h: f32,
}

impl RectF {
    #[inline]
    pub fn right(&self) -> f32 {
        self.x + self.w
    }
    #[inline]
    pub fn bottom(&self) -> f32 {
        self.y + self.h
    }
    #[inline]
    pub fn intersects(&self, other: &RectF) -> bool {
        self.x < other.right() && self.right() > other.x && self.y < other.bottom() && self.bottom() > other.y
    }
    #[inline]
    pub fn contains_point(&self, x: f32, y: f32) -> bool {
        x >= self.x && x <= self.right() && y >= self.y && y <= self.bottom()
    }
}

#[derive(Clone, Debug)]
struct QuadNode {
    bounds: RectF,
    children: [usize; 4],
    indices: Vec<usize>,
}

impl QuadNode {
    fn is_leaf(&self) -> bool {
        self.children[0] == usize::MAX
            && self.children[1] == usize::MAX
            && self.children[2] == usize::MAX
            && self.children[3] == usize::MAX
    }
}

#[derive(Clone, Debug)]
pub struct Quadtree {
    nodes: Vec<QuadNode>,
    root: usize,
    node_w: f32,
    node_h: f32,
}

impl Quadtree {
    const MAX_DEPTH: u32 = 14;
    const LEAF_CAP: usize = 24;

    pub fn build(positions: &[(f32, f32)], node_w: f32, node_h: f32) -> Self {
        if positions.is_empty() || !node_w.is_finite() || !node_h.is_finite() {
            return Self { nodes: Vec::new(), root: 0, node_w, node_h };
        }
        let mut min_x = f32::MAX;
        let mut min_y = f32::MAX;
        let mut max_x = f32::MIN;
        let mut max_y = f32::MIN;
        let mut all = Vec::with_capacity(positions.len());
        for (idx, &(x, y)) in positions.iter().enumerate() {
            if !x.is_finite() || !y.is_finite() {
                continue;
            }
            all.push(idx);
            min_x = min_x.min(x);
            min_y = min_y.min(y);
            max_x = max_x.max(x + node_w);
            max_y = max_y.max(y + node_h);
        }
        if all.is_empty() {
            return Self { nodes: Vec::new(), root: 0, node_w, node_h };
        }
        let span_x = max_x - min_x;
        let span_y = max_y - min_y;
        if !span_x.is_finite() || !span_y.is_finite() {
            return Self { nodes: Vec::new(), root: 0, node_w, node_h };
        }
        let mut side = span_x.max(span_y).max(node_w + node_h).max(64.0);
        side *= 1.04;
        if !side.is_finite() {
            return Self { nodes: Vec::new(), root: 0, node_w, node_h };
        }
        min_x -= side * 0.02;
        min_y -= side * 0.02;
        let bounds = RectF { x: min_x, y: min_y, w: side, h: side };
        let mut nodes = Vec::new();
        let root = Self::build_rec(&mut nodes, bounds, &all, 0, positions, node_w, node_h);
        Self { nodes, root, node_w, node_h }
    }

    fn build_rec(
        arena: &mut Vec<QuadNode>,
        bounds: RectF,
        indices: &[usize],
        depth: u32,
        positions: &[(f32, f32)],
        nw: f32,
        nh: f32,
    ) -> usize {
        let me = arena.len();
        if indices.len() <= Self::LEAF_CAP || depth >= Self::MAX_DEPTH {
            arena.push(QuadNode { bounds, children: [usize::MAX; 4], indices: indices.to_vec() });
            return me;
        }
        arena.push(QuadNode { bounds, children: [usize::MAX; 4], indices: Vec::new() });
        let hw = bounds.w * 0.5;
        let hh = bounds.h * 0.5;
        let qb = [
            RectF { x: bounds.x, y: bounds.y, w: hw, h: hh },
            RectF { x: bounds.x + hw, y: bounds.y, w: hw, h: hh },
            RectF { x: bounds.x, y: bounds.y + hh, w: hw, h: hh },
            RectF { x: bounds.x + hw, y: bounds.y + hh, w: hw, h: hh },
        ];
        let mut buckets: [Vec<usize>; 4] = [Vec::new(), Vec::new(), Vec::new(), Vec::new()];
        for &idx in indices {
            let (x, y) = positions[idx];
            let cx = x + nw * 0.5;
            let cy = y + nh * 0.5;
            let qx = if cx < bounds.x + hw { 0 } else { 1 };
            let qy = if cy < bounds.y + hh { 0 } else { 2 };
            buckets[qx | qy].push(idx);
        }
        let mut children = [usize::MAX; 4];
        for q in 0..4 {
            if !buckets[q].is_empty() {
                children[q] = Self::build_rec(arena, qb[q], &buckets[q], depth + 1, positions, nw, nh);
            }
        }
        arena[me].children = children;
        me
    }

    pub fn is_empty(&self) -> bool {
        self.nodes.is_empty()
    }

    /// Return candidate indices whose quadtree leaf overlaps `query` (world coordinates).
    pub fn query(&self, query: &RectF, out: &mut Vec<usize>) {
        if self.nodes.is_empty() {
            return;
        }
        // Nodes are placed into quads by their center, so a node whose rectangle extends into a
        // neighboring quad must also be considered for queries touching that neighbor. Expanding
        // the query by the maximum node extent guarantees exact results without false negatives.
        let expanded = RectF {
            x: query.x - self.node_w * 0.5,
            y: query.y - self.node_h * 0.5,
            w: query.w + self.node_w,
            h: query.h + self.node_h,
        };
        self.query_rec(self.root, &expanded, out);
        // Deduplicate (each leaf stores disjoint node ids and quads partition space, so no duplicates).
    }

    #[inline]
    fn query_rec(&self, ni: usize, query: &RectF, out: &mut Vec<usize>) {
        let node = &self.nodes[ni];
        if !node.bounds.intersects(query) {
            return;
        }
        if node.is_leaf() {
            out.extend_from_slice(&node.indices);
            return;
        }
        for &c in &node.children {
            if c != usize::MAX {
                self.query_rec(c, query, out);
            }
        }
    }

    /// Exact visible node indices intersecting `viewport_world` (sorted, deduplicated).
    pub fn visible_indices(
        &self,
        positions: &[(f32, f32)],
        viewport_world: &RectF,
        node_w: f32,
        node_h: f32,
    ) -> Vec<usize> {
        if !viewport_world.x.is_finite()
            || !viewport_world.y.is_finite()
            || !viewport_world.w.is_finite()
            || !viewport_world.h.is_finite()
        {
            return Vec::new();
        }
        let mut raw = Vec::with_capacity(256);
        self.query(viewport_world, &mut raw);
        // Deduplicate via generation-stamped mark vector and test exact node rect.
        let mut out = Vec::with_capacity(raw.len());
        for i in raw {
            if let Some(&(x, y)) = positions.get(i) {
                if (RectF { x, y, w: node_w, h: node_h }).intersects(viewport_world) {
                    out.push(i);
                }
            }
        }
        // Quadtree partitions disjoint bounds and every point falls in exactly one child bucket
        // (leaves also disjoint), so `raw` already has no duplicate indices; sorting keeps order
        // deterministic for stable rendering and hit testing. Only sort when many were found.
        if out.len() > 1 {
            out.sort_unstable();
        }
        out
    }

    /// Top-most / closest node containing point `(x, y)` in world coordinates.
    pub fn hit_test(&self, positions: &[(f32, f32)], x: f32, y: f32, node_w: f32, node_h: f32) -> Option<usize> {
        if !x.is_finite() || !y.is_finite() || !node_w.is_finite() || !node_h.is_finite() {
            return None;
        }
        let probe = RectF { x, y, w: 0.01, h: 0.01 };
        let mut candidates = Vec::new();
        self.query(&probe, &mut candidates);
        let mut best: Option<(usize, f32)> = None;
        for i in candidates {
            if let Some(&(nx, ny)) = positions.get(i) {
                if (RectF { x: nx, y: ny, w: node_w, h: node_h }).contains_point(x, y) {
                    let dx = x - (nx + node_w * 0.5);
                    let dy = y - (ny + node_h * 0.5);
                    let d2 = dx * dx + dy * dy;
                    if best.map(|(_, bd)| d2 < bd).unwrap_or(true) {
                        best = Some((i, d2));
                    }
                }
            }
        }
        best.map(|(i, _)| i)
    }
}

// ---------------------------------------------------------------------------
// Level-of-detail spatial aggregation (cluster supernodes).
// ---------------------------------------------------------------------------

#[derive(Clone, Debug)]
pub struct Cluster {
    pub members: Vec<usize>,
    /// Center in world coordinates.
    pub center: (f32, f32),
    /// Representative node index.
    pub representative: usize,
}

/// Aggregate visible node indices into spatial supernodes when screen-space tiles overlap.
/// `cell_px` is the target minimum screen separation (in CSS pixels) before nodes merge.
/// Uses grid hashing O(k) + DSU merge of overlapping neighboring cells.
pub fn compute_clusters(
    visible: &[usize],
    positions: &[(f32, f32)],
    zoom: f32,
    node_w: f32,
    node_h: f32,
    cell_px: f32,
) -> Vec<Cluster> {
    if visible.is_empty() || !node_w.is_finite() || !node_h.is_finite() {
        return Vec::new();
    }
    let z = if zoom.is_finite() { zoom.max(1e-4) } else { 1e-4 };
    let cell_px = if cell_px.is_finite() { cell_px.max(8.0) } else { 8.0 };

    let mut buckets: HashMap<(i32, i32), Vec<usize>> = HashMap::new();
    for &idx in visible {
        if let Some(&(x, y)) = positions.get(idx) {
            if !x.is_finite() || !y.is_finite() {
                continue;
            }
            let sx = (x + node_w * 0.5) * z;
            let sy = (y + node_h * 0.5) * z;
            if !sx.is_finite() || !sy.is_finite() {
                continue;
            }
            let gx = (sx / cell_px).floor().clamp(i32::MIN as f32 + 16.0, i32::MAX as f32 - 16.0) as i32;
            let gy = (sy / cell_px).floor().clamp(i32::MIN as f32 + 16.0, i32::MAX as f32 - 16.0) as i32;
            buckets.entry((gx, gy)).or_default().push(idx);
        }
    }
    let mut keys: Vec<(i32, i32)> = buckets.keys().copied().collect();
    keys.sort_unstable();

    let key_idx: HashMap<(i32, i32), usize> = keys.iter().enumerate().map(|(i, &k)| (k, i)).collect();
    let mut dsu = Dsu::new(keys.len());
    // Two tiles overlap if screen distance < (node_w*z, node_h*z). With cell_px chosen
    // >= max(node_w*z, node_h*z), only 3x3 neighbor cells can overlap, except when cell_px
    // is set smaller than tile size. Compute neighbor reach directly from tile size.
    let reach_x = (((node_w * z) / cell_px).ceil() as i32).clamp(1, 6);
    let reach_y = (((node_h * z) / cell_px).ceil() as i32).clamp(1, 6);

    for (ci, &(gx, gy)) in keys.iter().enumerate() {
        for dy in -reach_y..=reach_y {
            let Some(ny) = gy.checked_add(dy) else { continue };
            for dx in -reach_x..=reach_x {
                if dx == 0 && dy == 0 {
                    continue;
                }
                let Some(nx) = gx.checked_add(dx) else { continue };
                if let Some(&other) = key_idx.get(&(nx, ny)) {
                    if other > ci
                        && bucket_rects_overlap(&buckets[&(gx, gy)], &buckets[&(nx, ny)], positions, node_w, node_h, z)
                    {
                        dsu.union(ci, other);
                    }
                }
            }
        }
    }

    let mut groups: HashMap<usize, Vec<usize>> = HashMap::new();
    for ci in 0..keys.len() {
        let r = dsu.find(ci);
        groups.entry(r).or_default().push(ci);
    }
    let mut group_list: Vec<Vec<usize>> = groups.into_values().collect();
    group_list.sort_by_key(|g| keys[g[0]]);

    let mut out = Vec::with_capacity(group_list.len());
    for g in group_list {
        let mut members = Vec::new();
        for ki in g {
            members.extend_from_slice(&buckets[&keys[ki]]);
        }
        members.sort_unstable();
        members.dedup();
        if members.is_empty() {
            continue;
        }
        let mut sum_x = 0.0;
        let mut sum_y = 0.0;
        for &idx in &members {
            if let Some(&(x, y)) = positions.get(idx) {
                sum_x += x + node_w * 0.5;
                sum_y += y + node_h * 0.5;
            }
        }
        let n = members.len().max(1) as f32;
        let rep = members[0];
        out.push(Cluster {
            members,
            center: (sum_x / n, sum_y / n),
            representative: rep,
        });
    }
    out
}

fn bucket_rects_overlap(
    a: &[usize],
    b: &[usize],
    positions: &[(f32, f32)],
    node_w: f32,
    node_h: f32,
    z: f32,
) -> bool {
    let mut amin_x = f32::MAX;
    let mut amin_y = f32::MAX;
    let mut amax_x = f32::MIN;
    let mut amax_y = f32::MIN;
    for &i in a {
        if let Some(&(x, y)) = positions.get(i) {
            amin_x = amin_x.min(x * z);
            amin_y = amin_y.min(y * z);
            amax_x = amax_x.max((x + node_w) * z);
            amax_y = amax_y.max((y + node_h) * z);
        }
    }
    let mut bmin_x = f32::MAX;
    let mut bmin_y = f32::MAX;
    let mut bmax_x = f32::MIN;
    let mut bmax_y = f32::MIN;
    for &i in b {
        if let Some(&(x, y)) = positions.get(i) {
            bmin_x = bmin_x.min(x * z);
            bmin_y = bmin_y.min(y * z);
            bmax_x = bmax_x.max((x + node_w) * z);
            bmax_y = bmax_y.max((y + node_h) * z);
        }
    }
    (RectF { x: amin_x, y: amin_y, w: amax_x - amin_x, h: amax_y - amin_y })
        .intersects(&RectF { x: bmin_x, y: bmin_y, w: bmax_x - bmin_x, h: bmax_y - bmin_y })
}

/// Decide rendering mode from zoom and visible node count.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RenderLod {
    /// Full interactive GPUI card divs (only for a small number of visible cards).
    FullCards,
    /// Lightweight simplified div cards (no multi-line text layout).
    SimpleCards,
    /// Batch-painted simplified node rectangles on a single GPUI canvas.
    BatchRects,
    /// Spatial cluster supernodes painted in batch with count labels.
    Clusters,
}

pub const ZOOM_CLUSTER_MAX: f32 = 0.25;
pub const ZOOM_SIMPLE_MAX: f32 = 0.5;
pub const MAX_FULL_CARDS: usize = 96;
pub const MAX_SIMPLE_CARDS: usize = 240;

pub fn choose_lod(zoom: f32, visible_count: usize) -> RenderLod {
    if !zoom.is_finite()
        || visible_count > 1400
        || (zoom < ZOOM_CLUSTER_MAX && (visible_count > 24 || zoom < 0.12))
    {
        RenderLod::Clusters
    } else if visible_count <= MAX_FULL_CARDS && zoom >= ZOOM_SIMPLE_MAX {
        RenderLod::FullCards
    } else if visible_count <= MAX_SIMPLE_CARDS && (zoom >= ZOOM_CLUSTER_MAX || visible_count <= 24) {
        RenderLod::SimpleCards
    } else {
        RenderLod::BatchRects
    }
}

// ---------------------------------------------------------------------------
// Cached layout engine keyed by graph content fingerprint with incremental anchoring.
// ---------------------------------------------------------------------------

#[derive(Debug)]
pub struct CachedLayout {
    pub fingerprint: u64,
    pub scope_tag: u64,
    pub positions: Vec<(f32, f32)>,
    pub edges: Vec<(usize, usize)>,
    pub sibling_bridges: Vec<(usize, usize)>,
    pub keys: Vec<String>,
    pub quadtree: Quadtree,
    pub components: usize,
}

struct LayoutCacheInner {
    entries: Vec<Arc<CachedLayout>>,
}

pub struct LayoutCache {
    inner: Mutex<LayoutCacheInner>,
    max_entries: usize,
}

impl Default for LayoutCache {
    fn default() -> Self {
        Self::new(4)
    }
}

impl LayoutCache {
    pub fn new(max_entries: usize) -> Self {
        Self { inner: Mutex::new(LayoutCacheInner { entries: Vec::new() }), max_entries: max_entries.max(1) }
    }

    pub fn clear(&self) {
        if let Ok(mut g) = self.inner.lock() {
            g.entries.clear();
        }
    }

    pub fn invalidate_scope(&self, scope_tag: u64) {
        if let Ok(mut g) = self.inner.lock() {
            g.entries.retain(|e| e.scope_tag != scope_tag);
        }
    }

    /// Returns `(layout, cache_hit, compute_duration_ms)`.
    /// On a cache hit returns precomputed positions/edges/quadtree immediately.
    /// On a miss seeds from previous positions of the same scope for incremental stability.
    pub fn get_or_compute(
        &self,
        scope_tag: u64,
        keys: &[String],
        parents: &[Option<usize>],
        node_w: f32,
        node_h: f32,
        col_gap: f32,
        row_gap: f32,
    ) -> (Arc<CachedLayout>, bool, f64) {
        let key_hashes: Vec<u64> = keys.iter().map(|k| key_hash_of(k)).collect();
        self.get_or_compute_prehashed(scope_tag, &key_hashes, keys, parents, node_w, node_h, col_gap, row_gap)
    }

    /// Same as `get_or_compute`, but reuses precomputed node key hashes so pan/zoom cache-hit
    /// checks cost only O(N) integer mixing (no string reads at all).
    pub fn get_or_compute_prehashed(
        &self,
        scope_tag: u64,
        key_hashes: &[u64],
        keys: &[String],
        parents: &[Option<usize>],
        node_w: f32,
        node_h: f32,
        col_gap: f32,
        row_gap: f32,
    ) -> (Arc<CachedLayout>, bool, f64) {
        let fp = graph_fingerprint_prehashed(scope_tag, key_hashes, parents);
        {
            if let Ok(g) = self.inner.lock() {
                for e in &g.entries {
                    if e.fingerprint == fp && e.positions.len() == keys.len() {
                        return (Arc::clone(e), true, 0.0);
                    }
                }
            }
        }

        let t0 = std::time::Instant::now();
        let prev_map: HashMap<usize, (f32, f32)> = {
            let mut pm = HashMap::new();
            if let Ok(g) = self.inner.lock() {
                if let Some(prev) = g.entries.iter().rev().find(|e| e.scope_tag == scope_tag) {
                    let mut by_key: HashMap<&str, (f32, f32)> = HashMap::with_capacity(prev.keys.len());
                    for (k, &pos) in prev.keys.iter().zip(prev.positions.iter()) {
                        by_key.insert(k.as_str(), pos);
                    }
                    for (i, k) in keys.iter().enumerate() {
                        if let Some(&p) = by_key.get(k.as_str()) {
                            pm.insert(i, p);
                        }
                    }
                }
            }
            pm
        };

        let (positions, edges, bridges, components) = compute_advanced_layout(
            keys.len(),
            parents,
            &[],
            if prev_map.is_empty() { None } else { Some(&prev_map) },
            node_w,
            node_h,
            col_gap,
            row_gap,
        );
        let quadtree = Quadtree::build(&positions, node_w, node_h);
        let arc = Arc::new(CachedLayout {
            fingerprint: fp,
            scope_tag,
            positions,
            edges,
            sibling_bridges: bridges,
            keys: keys.to_vec(),
            quadtree,
            components,
        });
        if let Ok(mut g) = self.inner.lock() {
            g.entries.retain(|e| e.fingerprint != fp);
            g.entries.push(Arc::clone(&arc));
            while g.entries.len() > self.max_entries {
                g.entries.remove(0);
            }
        }
        let ms = t0.elapsed().as_secs_f64() * 1000.0;
        (arc, false, ms)
    }
}

/// Pure merge deduplication helper: O(N) merge by precomputed identity tokens.
pub fn merge_unique_by_tokens<T>(
    items: Vec<T>,
    tokens_of: impl Fn(&T) -> Vec<String>,
) -> Vec<T> {
    let mut seen: HashSet<String> = HashSet::new();
    let mut out: Vec<T> = Vec::with_capacity(items.len());
    for item in items {
        let toks = tokens_of(&item);
        if toks.iter().any(|t| seen.contains(t)) {
            continue;
        }
        for t in toks {
            seen.insert(t);
        }
        out.push(item);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Instant;

    fn synthetic_parents(n: usize) -> Vec<Option<usize>> {
        let mut p = Vec::with_capacity(n);
        for i in 0..n {
            if i < 8 || i % 37 == 0 {
                p.push(None);
            } else {
                let parent = (i / 3).saturating_sub(1);
                p.push(Some(parent.min(i - 1)));
            }
        }
        p
    }

    #[test]
    fn test_isotonic_non_overlap_exact() {
        let y = isotonic_non_overlap(&[0.0, 1.0, 2.0, 50.0, 51.0, -10.0], 100.0);
        for i in 1..y.len() {
            assert!(y[i] - y[i - 1] >= 100.0 - 1e-3, "gap violated: {:?}", y);
        }
        let y2 = isotonic_non_overlap(&[0.0, 10.0, 20.0], 5.0);
        assert!((y2[0] - 0.0).abs() < 1e-4 && (y2[1] - 10.0).abs() < 1e-4);
    }

    #[test]
    fn test_dag_cycle_breaking() {
        let parents = vec![Some(2), Some(0), Some(1), None];
        let (edges, _, _) = build_dag_edges(4, &parents, &[]);
        let mut indeg = [0usize; 4];
        let mut adj = vec![Vec::new(); 4];
        for &(u, v) in &edges {
            indeg[v] += 1;
            adj[u].push(v);
        }
        let mut q = VecDeque::new();
        for i in 0..4 {
            if indeg[i] == 0 { q.push_back(i); }
        }
        let mut seen = 0;
        while let Some(u) = q.pop_front() {
            seen += 1;
            for &v in &adj[u] {
                indeg[v] -= 1;
                if indeg[v] == 0 { q.push_back(v); }
            }
        }
        assert_eq!(seen, 4, "kept edges must form a DAG");
    }

    #[test]
    fn test_benchmark_2000_and_5000_nodes() {
        for &n in &[2000usize, 5000usize] {
            let parents = synthetic_parents(n);
            let keys: Vec<String> = (0..n)
                .map(|i| format!("session-id-{:05}-c:/users/developer/workspaces/project-alpha/subfolder-{}", i, i % 17))
                .collect();
            let cache = LayoutCache::new(4);

            let t0 = Instant::now();
            let (layout, hit1, internal_ms) = cache.get_or_compute(
                1, &keys, &parents, DEFAULT_NODE_W, DEFAULT_NODE_H, DEFAULT_COL_GAP, DEFAULT_ROW_GAP,
            );
            let first_ms = t0.elapsed().as_secs_f64() * 1000.0;
            assert!(!hit1);
            eprintln!(
                "[PERF] N={} cold layout+quadtree: wall={:.2} ms, inner={:.2} ms, edges={}, components={}",
                n, first_ms, internal_ms, layout.edges.len(), layout.components
            );
            let budget_ms = if cfg!(debug_assertions) { 2000.0 } else { 150.0 };
            assert!(first_ms < budget_ms, "cold layout took {:.2} ms (budget {:.2})", first_ms, budget_ms);

            // Non-overlap verification via O(N) spatial hash check.
            let mut occupied: HashSet<(i32, i32)> = HashSet::new();
            let pitch_x = DEFAULT_NODE_W + DEFAULT_COL_GAP;
            let pitch_y = DEFAULT_NODE_H + DEFAULT_ROW_GAP;
            for &(x, y) in &layout.positions {
                let gx = (x / pitch_x + 1e-3).round() as i32;
                let gy = (y / pitch_y + 1e-3).round() as i32;
                assert!(occupied.insert((gx, gy)), "two nodes mapped to same grid slot");
            }

            // Cache hit with pan/zoom changes only (simulated 100 renders).
            // Viewport pans around a working region at 70%-110% zoom (typical interactive use).
            let focus_node = layout.positions[n / 2];
            let key_hashes: Vec<u64> = keys.iter().map(|k| key_hash_of(k)).collect();
            let t1 = Instant::now();
            let mut total_vis = 0usize;
            for frame in 0..100u32 {
                let pan_x = 300.0 - (frame % 20) as f32 * 6.0;
                let pan_y = 200.0 + (frame % 15) as f32 * 4.0;
                let zoom = 0.7 + (frame % 10) as f32 * 0.04;
                let (cached, hit, _) = cache.get_or_compute_prehashed(
                    1, &key_hashes, &keys, &parents, DEFAULT_NODE_W, DEFAULT_NODE_H, DEFAULT_COL_GAP, DEFAULT_ROW_GAP,
                );
                assert!(hit, "expected cache hit on frame {}", frame);
                let vp_w = 1280.0;
                let vp_h = 800.0;
                let world_rect = RectF {
                    x: focus_node.0 - pan_x / zoom,
                    y: focus_node.1 - pan_y / zoom,
                    w: vp_w / zoom,
                    h: vp_h / zoom,
                };
                let vis = cached.quadtree.visible_indices(&cached.positions, &world_rect, DEFAULT_NODE_W, DEFAULT_NODE_H);
                total_vis += vis.len();
            }
            let hundred_ms = t1.elapsed().as_secs_f64() * 1000.0;
            eprintln!("[PERF] N={} 100-frame avg visible nodes: {}", n, total_vis / 100);
            eprintln!(
                "[PERF] N={} 100x cached layout+quadtree query frames: total={:.3} ms, per-frame={:.4} ms",
                n, hundred_ms, hundred_ms / 100.0
            );
            assert!(hundred_ms < 50.0, "100 cached frames took {:.2} ms (budget 50 ms)", hundred_ms);

            // Viewport culling accuracy: small viewport showing a fraction of nodes.
            let sample = &layout.positions[0];
            let small_box = RectF { x: sample.0 - 20.0, y: sample.1 - 20.0, w: 1600.0, h: 900.0 };
            let vis = layout.quadtree.visible_indices(&layout.positions, &small_box, DEFAULT_NODE_W, DEFAULT_NODE_H);
            let brute: Vec<usize> = (0..n)
                .filter(|&i| {
                    let (x, y) = layout.positions[i];
                    RectF { x, y, w: DEFAULT_NODE_W, h: DEFAULT_NODE_H }.intersects(&small_box)
                })
                .collect();
            assert_eq!(vis, brute, "quadtree visible indices must match exact brute force");
            eprintln!(
                "[PERF] N={} viewport culling: {} / {} visible ({:.2}%)",
                n, vis.len(), n, (vis.len() as f64) * 100.0 / n as f64
            );
            assert!(vis.len() < n / 2, "expected far fewer visible nodes than total");
        }
    }

    #[test]
    fn test_cluster_aggregation_and_incremental() {
        let positions: Vec<(f32, f32)> =
            (0..1000).map(|i| ((i % 50) as f32 * 4.0, (i / 50) as f32 * 4.0)).collect();
        let vis: Vec<usize> = (0..1000).collect();
        let clusters = compute_clusters(&vis, &positions, 0.1, DEFAULT_NODE_W, DEFAULT_NODE_H, 40.0);
        assert!(clusters.len() < vis.len() / 4, "clusters must aggregate many nodes: {}", clusters.len());
        assert_eq!(clusters.iter().map(|c| c.members.len()).sum::<usize>(), 1000);

        let cache = LayoutCache::new(4);
        let keys1: Vec<String> = (0..100).map(|i| format!("k{}", i)).collect();
        let p1 = synthetic_parents(100);
        let (l1, _, _) =
            cache.get_or_compute(1, &keys1, &p1, DEFAULT_NODE_W, DEFAULT_NODE_H, DEFAULT_COL_GAP, DEFAULT_ROW_GAP);
        let mut keys2 = keys1.clone();
        for i in 100..130 {
            keys2.push(format!("k{}", i));
        }
        let p2 = synthetic_parents(130);
        let (l2, hit2, _) =
            cache.get_or_compute(1, &keys2, &p2, DEFAULT_NODE_W, DEFAULT_NODE_H, DEFAULT_COL_GAP, DEFAULT_ROW_GAP);
        assert!(!hit2);
        assert_eq!(l2.positions.len(), 130);
        // Existing first 100 nodes should mostly retain positions (incremental anchoring).
        let close = (0..100)
            .filter(|&i| (l1.positions[i].1 - l2.positions[i].1).abs() < 120.0)
            .count();
        assert!(close >= 60, "incremental layout moved too many old nodes: close={}", close);
        // Zero overlaps across all 130 nodes after incremental addition.
        for i in 0..l2.positions.len() {
            for j in (i + 1)..l2.positions.len() {
                let ov = (l2.positions[i].0 - l2.positions[j].0).abs() < DEFAULT_NODE_W + 7.5
                    && (l2.positions[i].1 - l2.positions[j].1).abs() < DEFAULT_NODE_H + 7.5;
                assert!(!ov, "incremental layout produced overlap {} vs {}: {:?} vs {:?}", i, j, l2.positions[i], l2.positions[j]);
            }
        }
    }

    #[test]
    fn test_graph_perf_nan_inf_and_duplicate_cluster_safety() {
        let pos = vec![(0.0, 0.0), (f32::NAN, 10.0), (f32::INFINITY, 20.0), (1e20, -1e20)];
        let qt = Quadtree::build(&pos, DEFAULT_NODE_W, DEFAULT_NODE_H);
        assert!(qt.hit_test(&pos, f32::NAN, 0.0, DEFAULT_NODE_W, DEFAULT_NODE_H).is_none());
        assert!(qt.visible_indices(&pos, &RectF { x: f32::NAN, y: 0.0, w: 100.0, h: 100.0 }, DEFAULT_NODE_W, DEFAULT_NODE_H).is_empty());

        let all_nan = vec![(f32::NAN, f32::NAN)];
        assert!(Quadtree::build(&all_nan, DEFAULT_NODE_W, DEFAULT_NODE_H).is_empty());

        // Duplicate indices in visible slice must not skew cluster center average.
        let finite_pos = vec![(100.0, 200.0)];
        let clusters = compute_clusters(&[0, 0, 0], &finite_pos, 0.1, DEFAULT_NODE_W, DEFAULT_NODE_H, 24.0);
        assert_eq!(clusters.len(), 1);
        assert!((clusters[0].center.0 - (100.0 + DEFAULT_NODE_W * 0.5)).abs() < 1e-3);
        assert!((clusters[0].center.1 - (200.0 + DEFAULT_NODE_H * 0.5)).abs() < 1e-3);

        // Extreme coordinates and NaN zoom/cell_px must not overflow or panic.
        let _ = compute_clusters(&[0, 1, 2, 3], &pos, f32::NAN, DEFAULT_NODE_W, DEFAULT_NODE_H, f32::NAN);
        assert_eq!(choose_lod(f32::NAN, 10), RenderLod::Clusters);
    }

    #[test]
    fn test_small_disconnected_graph_packs_compactly_and_choose_lod() {
        let parents = vec![None; 6];
        let (positions, _, _, comps) = compute_advanced_layout(
            6,
            &parents,
            &[],
            None,
            DEFAULT_NODE_W,
            DEFAULT_NODE_H,
            DEFAULT_COL_GAP,
            DEFAULT_ROW_GAP,
        );
        assert_eq!(comps, 6);
        assert_eq!(positions.len(), 6);
        let min_x = positions.iter().map(|p| p.0).fold(f32::MAX, f32::min);
        let max_x = positions.iter().map(|p| p.0 + DEFAULT_NODE_W).fold(f32::MIN, f32::max);
        let width = max_x - min_x;
        assert!(width <= 700.0, "6 disconnected sessions should pack compactly (<= 700), got {}", width);

        assert_eq!(choose_lod(0.23, 6), RenderLod::SimpleCards);
        assert_eq!(choose_lod(0.23, 100), RenderLod::Clusters);
        assert_eq!(choose_lod(0.10, 6), RenderLod::Clusters);
        assert_eq!(choose_lod(f32::NAN, 10), RenderLod::Clusters);
    }

    #[test]
    fn test_incremental_tree_growth_never_overlaps_standalone_roots() {
        // Exact reproduction of the real-world overlap bug:
        // Stage 1: tree A (root + 2 kids), tree B (root + 1 kid), plus 9 standalone roots.
        // Stage 2: tree B gains a 2nd child (growing downward toward row 3 standalone roots).
        let cache = LayoutCache::new(4);
        let keys1: Vec<String> = vec![
            "xdcli-works", "c-study", "c-affair",
            "xdcli-works--1", "qr-relay-research",
            "s1", "s2", "s3", "s4", "s5", "s6", "s7", "s8", "s9",
        ]
        .into_iter()
        .map(String::from)
        .collect();
        let parents1 = vec![
            None, Some(0), Some(0),
            None, Some(3),
            None, None, None, None, None, None, None, None, None,
        ];
        let (l1, _, _) = cache.get_or_compute(
            1, &keys1, &parents1, DEFAULT_NODE_W, DEFAULT_NODE_H, DEFAULT_COL_GAP, DEFAULT_ROW_GAP,
        );
        // Check zero overlaps in stage 1 AND verify xdcli-works is vertically centered between its 2 kids.
        for i in 0..l1.positions.len() {
            for j in (i + 1)..l1.positions.len() {
                let ov = (l1.positions[i].0 - l1.positions[j].0).abs() < DEFAULT_NODE_W - 0.1
                    && (l1.positions[i].1 - l1.positions[j].1).abs() < DEFAULT_NODE_H - 0.1;
                assert!(!ov, "stage1 overlap {} vs {}: {:?} vs {:?}", i, j, l1.positions[i], l1.positions[j]);
            }
        }
        let mid_kids_a = (l1.positions[1].1 + l1.positions[2].1) * 0.5;
        assert!(
            (l1.positions[0].1 - mid_kids_a).abs() < 1.0,
            "root should center vertically between children: root_y={}, kids_mid={}",
            l1.positions[0].1, mid_kids_a
        );

        // Stage 2: add 2nd child `qr-public-tunnel` under `xdcli-works--1` (idx 3).
        let mut keys2 = keys1.clone();
        keys2.insert(5, "qr-public-tunnel".to_string());
        let parents2 = vec![
            None, Some(0), Some(0),
            None, Some(3), Some(3),
            None, None, None, None, None, None, None, None, None,
        ];
        let (l2, _, _) = cache.get_or_compute(
            1, &keys2, &parents2, DEFAULT_NODE_W, DEFAULT_NODE_H, DEFAULT_COL_GAP, DEFAULT_ROW_GAP,
        );
        assert_eq!(l2.positions.len(), keys2.len());
        for i in 0..l2.positions.len() {
            for j in (i + 1)..l2.positions.len() {
                let ov = (l2.positions[i].0 - l2.positions[j].0).abs() < DEFAULT_NODE_W + 7.5
                    && (l2.positions[i].1 - l2.positions[j].1).abs() < DEFAULT_NODE_H + 7.5;
                assert!(
                    !ov,
                    "stage2 overlap {} ({}) vs {} ({}): {:?} vs {:?}",
                    i, keys2[i], j, keys2[j], l2.positions[i], l2.positions[j]
                );
            }
        }
    }

    #[test]
    fn test_enforce_no_overlaps_respects_pinned_manual_nodes() {
        let mut pos = vec![
            (100.0, 100.0), // pinned (manually dragged)
            (110.0, 110.0), // unpinned, collides with 0
            (100.0, 105.0), // unpinned, collides with 0
        ];
        let pinned = vec![true, false, false];
        let moved = enforce_no_overlaps(&mut pos, Some(&pinned), DEFAULT_NODE_W, DEFAULT_NODE_H, 16.0, 16.0);
        assert_eq!(moved, 2);
        assert_eq!(pos[0], (100.0, 100.0), "pinned node must stay fixed");
        for i in 0..pos.len() {
            for j in (i + 1)..pos.len() {
                let ov = (pos[i].0 - pos[j].0).abs() < DEFAULT_NODE_W + 15.5
                    && (pos[i].1 - pos[j].1).abs() < DEFAULT_NODE_H + 15.5;
                assert!(!ov, "overlap remaining {} vs {}: {:?}", i, j, pos);
            }
        }
    }
}
