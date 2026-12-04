//! Shared layered-graph layout geometry, cycle-safe rank assignment, and orthogonal edge routing
//! used by Mermaid `flowchart`, `stateDiagram`, `classDiagram`, and `erDiagram`.

/// Placed rectangular node or entity box on the 2D diagram canvas.
#[derive(Clone, Copy, Debug, Default)]
pub(super) struct PlacedBox {
    pub x: usize,
    pub y: usize,
    pub w: usize,
    pub h: usize,
}

impl PlacedBox {
    pub(super) fn cx(self) -> usize {
        self.x + self.w / 2
    }

    pub(super) fn cy(self) -> usize {
        self.y + self.h / 2
    }

    pub(super) fn right(self) -> usize {
        self.x + self.w - 1
    }

    pub(super) fn bottom(self) -> usize {
        self.y + self.h - 1
    }
}

/// Assign longest-path layer ranks over an arbitrary directed graph.
/// Cycles are broken via iterative DFS back-edge omission before Bellman-Ford relaxation.
pub(super) fn assign_layers(node_count: usize, edges: &[(usize, usize)]) -> Vec<usize> {
    let mut adj: Vec<Vec<usize>> = vec![Vec::new(); node_count];
    for &(from, to) in edges {
        if from != to && from < node_count && to < node_count && !adj[from].contains(&to) {
            adj[from].push(to);
        }
    }

    let mut state = vec![0u8; node_count]; // 0=unvisited, 1=active, 2=done
    let mut dag_edges: Vec<(usize, usize)> = Vec::new();
    for start in 0..node_count {
        if state[start] != 0 {
            continue;
        }
        let mut stack: Vec<(usize, usize)> = vec![(start, 0)];
        state[start] = 1;
        while let Some((u, idx)) = stack.last_mut() {
            let uv = *u;
            if *idx < adj[uv].len() {
                let v = adj[uv][*idx];
                *idx += 1;
                if state[v] == 0 {
                    dag_edges.push((uv, v));
                    state[v] = 1;
                    stack.push((v, 0));
                } else if state[v] == 2 {
                    dag_edges.push((uv, v));
                }
            } else {
                state[uv] = 2;
                stack.pop();
            }
        }
    }

    let mut rank = vec![0usize; node_count];
    for _ in 0..node_count {
        let mut changed = false;
        for &(u, v) in &dag_edges {
            if rank[v] < rank[u] + 1 {
                rank[v] = rank[u] + 1;
                changed = true;
            }
        }
        if !changed {
            break;
        }
    }
    rank
}

/// Routed orthogonal polyline and endpoint/label anchors.
pub(super) struct EdgeGeometry {
    pub points: Vec<(usize, usize)>,
    pub label_pos: (usize, usize),
    pub start: (usize, usize),
    pub end: (usize, usize),
}

/// Build an orthogonal vertical polyline between adjacent layers (`downward` or upward).
pub(super) fn vertical_adjacent_route(
    a: PlacedBox,
    b: PlacedBox,
    downward: bool,
) -> EdgeGeometry {
    let sx = a.cx();
    let tx = b.cx();
    let (sy, ty, mid_y) = if downward {
        let sy = a.bottom() + 1;
        let ty = b.y.saturating_sub(1);
        let mid_y = if sy <= ty { (sy + ty) / 2 } else { sy };
        (sy, ty, mid_y)
    } else {
        let sy = a.y.saturating_sub(1);
        let ty = b.bottom() + 1;
        (sy, ty, (sy + ty) / 2)
    };
    let points = if sx == tx {
        vec![(sx, sy), (tx, ty)]
    } else {
        vec![(sx, sy), (sx, mid_y), (tx, mid_y), (tx, ty)]
    };
    EdgeGeometry {
        points,
        label_pos: ((sx + tx) / 2, mid_y),
        start: (sx, sy),
        end: (tx, ty),
    }
}

/// Route a non-adjacent vertical edge around the right outer gutter.
pub(super) fn outer_right_route(a: PlacedBox, b: PlacedBox, lane_x: usize) -> EdgeGeometry {
    let sx = a.right() + 1;
    let sy = a.cy();
    let tx = b.right() + 1;
    let ty = b.cy();
    EdgeGeometry {
        points: vec![(sx, sy), (lane_x, sy), (lane_x, ty), (tx, ty)],
        label_pos: (lane_x, (sy + ty) / 2),
        start: (sx, sy),
        end: (tx, ty),
    }
}
