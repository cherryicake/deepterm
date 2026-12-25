//! 流程图、类图等分层布局的图中连线的直角走线：把布局给出的各点连成只有横线和竖线的折线。
//!
//! 坐标在布局的方向里计算（见 [`Plan`]），最后按图的方向换成屏幕坐标。

use super::super::parser::{Dir, Flow, Head, Line, Shape};

use super::rank::{Plan, Route};
use super::{Label, Point};

/// 相邻两条轨道的间距，以字号为单位。取自调参：0.65 倍字号（字号 14 时约 9 逻辑像素）时并排的
/// 线仍能分辨，更小时看起来连成一片。
const PITCH: f32 = 0.65;
/// 轨道与上下两层之间留出的直线段的长度，以字号为单位：不短于箭头的长度。
const LEAD: f32 = 0.65;
/// 接点排开时留出的直线段的长度，以字号为单位：线端的记号比箭头长，取自调参，1.6 倍字号时
/// 类图和 ER 图的记号都画在直线上。
const LEAD_SPREAD: f32 = 1.6;
/// 拐角的圆角半径，以字号为单位。取自调参：再大时相邻轨道上的拐角互相接触。
const RADIUS: f32 = 0.45;
/// 连线经过的点对齐的范围，以字号为单位：等于布局中连线与节点之间的间距，对齐后不与节点接触。
const SNAP: f32 = 0.8;
/// 接点与节点的角之间留出的距离，以字号为单位。取自调参：0.35 倍字号时接点不落在节点的圆角
/// 上，上下两个节点错开不到半个节点宽时连线仍是直线。
const CORNER: f32 = 0.35;
/// 连线与其他连线的文字之间留出的距离，以字号为单位：大于文字底色两侧比文字宽出的 0.3 倍
/// 字号，连线不被底色遮住，并小于布局在文字与连线之间留出的距离。
const LABEL_CLEAR: f32 = 0.5;

/// 直角连线的排法。
#[derive(Clone, Copy, PartialEq)]
pub(super) enum Ports {
    /// 节点同一侧出发（或到达）的连线共用一个接点，先合为一条线再分开。
    Shared,
    /// 节点同一侧的连线各用一个接点，沿这一侧排开：线的两端有记号时互不遮挡。
    Spread,
}

/// 一条排成直角的连线：屏幕上经过的点和连线文字的中心。
pub(super) type Squared = (Vec<Point>, Option<Point>);

/// 把各条连线排成只有横线和竖线的折线；连到自己的线为 `None`。同时返回各层之后还需要增加的
/// 高度（逻辑像素）：横线段多到排不开时不为零，调用方据此重新布局。
///
/// 相比原始分层折线，额外做了四项走线简化：
/// 1. 菱形/圆形接点收紧在顶点附近，避免箭头滑落到斜边中段；
/// 2. 单跳带标签边（如 `判断 -->|否| 分支`）尽量把标签对齐到目标列，消除「先向左绕去标签、
///    再向右折回节点角」的 C 形/双 Z 形绕路；
/// 3. 跨多层长边/回边（如 `通过? -->|否| 起点`）在无节点冲突时统一收束到单条竖直通道，
///    将 4–6 次阶梯拐弯压成 2 次干净的直角转弯；
/// 4. 同空隙内重叠横线段按交叉数自动交换上下轨道，消除相邻双向回边的 X 形交叉。
pub(super) fn square_routes(
    plan: &Plan,
    flow: &Flow,
    sizes: &[(f32, f32)],
    texts: &[Label],
    s: f32,
    ports: Ports,
) -> (Vec<Option<Squared>>, Vec<f32>) {
    let vertical = matches!(flow.dir, Dir::Down | Dir::Up);
    let across = |node: usize| if vertical { sizes[node].0 } else { sizes[node].1 } / 2.0;
    let pointed = |node: usize| {
        let shape = flow.nodes[node].shape;
        let round = matches!(
            shape,
            Shape::Circle | Shape::DoubleCircle | Shape::Start | Shape::End
        );
        ports == Ports::Shared && (round || shape == Shape::Diamond)
    };
    // 形状在离中心横向 `off` 处的半高：菱形和圆形越靠边越矮。
    let reach = |node: usize, off: f32| {
        let along = if vertical {
            sizes[node].1
        } else {
            sizes[node].0
        } / 2.0;
        let t = (off.abs() / across(node).max(1.0)).min(1.0);
        match flow.nodes[node].shape {
            _ if !pointed(node) => along,
            Shape::Diamond => along * (1.0 - t),
            _ => along * (1.0 - t * t).sqrt(),
        }
    };
    // 接点离中心最远的距离：离角留出 [`CORNER`]，菱形和圆形收紧在顶点附近。
    let slack = |node: usize| {
        let half = across(node);
        if pointed(node) {
            (half * 0.28).min(s * 1.1)
        } else {
            (half - s * CORNER).max(half * 0.4)
        }
    };
    let routes: Vec<Option<&Route>> = plan
        .routes
        .iter()
        .enumerate()
        .map(|(k, route)| {
            (flow.edges[k].line != Line::Hidden)
                .then(|| route.as_ref().filter(|r| r.points.len() >= 2))
                .flatten()
        })
        .collect();

    // 检测相邻两节点间的双向边对（A -> B 且 B -> A），避免两端接点抢同一列导致交叉。
    let mut has_reverse = vec![false; flow.edges.len()];
    for (k, e) in flow.edges.iter().enumerate() {
        if e.from == e.to {
            continue;
        }
        if flow
            .edges
            .iter()
            .enumerate()
            .any(|(j, o)| j != k && o.from == e.to && o.to == e.from)
        {
            has_reverse[k] = true;
        }
    }

    // 节点的一侧（`true` 为朝向下一层）上各条连线的端点：连线、是否为终点、对面一点所在的列。
    type Side = Vec<(usize, bool, f32)>;
    let mut sides: std::collections::BTreeMap<(usize, bool), Side> = Default::default();
    for (k, edge) in flow.edges.iter().enumerate() {
        let Some(route) = routes[k] else { continue };
        let (p, n) = (&route.points, route.points.len());
        let far = 2.min(n - 1);
        sides
            .entry((edge.from, p[1].1 > p[0].1))
            .or_default()
            .push((k, false, p[far].0));
        sides
            .entry((edge.to, p[n - 2].1 > p[n - 1].1))
            .or_default()
            .push((k, true, p[n - 1 - far].0));
    }
    // 起点也有箭头的连线在共用接点时视为到达这一侧。
    let arrow_tail = |k: usize| ports == Ports::Shared && !matches!(flow.edges[k].tail, Head::None);
    // 依次定没有箭头的起点、有箭头的起点和终点的接点：只隔一层的连线，终点仅在起点靠近节点中心
    // 且无双向对边时对齐起点，避免箭头扎进矩形最边角。
    let mut tail = vec![0f32; flow.edges.len()];
    let mut head = vec![0f32; flow.edges.len()];
    for (heads, arrows) in [(false, false), (false, true), (true, false)] {
        for (&(node, _), side) in &sides {
            let center = plan.centers[node].0;
            let (low, high) = (center - slack(node), center + slack(node));
            let snap_half = slack(node) * 0.85;
            let mut ends: Vec<(usize, f32, f32)> = (side.iter())
                .filter(|end| end.1 == heads && (heads || arrow_tail(end.0) == arrows))
                .map(|&(k, _, far)| {
                    let direct = heads
                        && !has_reverse[k]
                        && routes[k].is_some_and(|r| r.points.len() == 3)
                        && (tail[k] - center).abs() <= snap_half;
                    (k, if direct { tail[k] } else { far }, far)
                })
                .collect();
            if ends.is_empty() {
                continue;
            }
            ends.sort_by(|a, b| a.1.total_cmp(&b.1));
            let count = ends.len();
            // 共用接点时，节点的一侧既有连线出发又有连线到达：到达的连线偏到来的那一边，箭头不
            // 压在出发的线上。
            let out = (side.iter())
                .find(|end| ports == Ports::Shared && !end.1 && !arrow_tail(end.0))
                .filter(|_| heads || arrows)
                .map(|end| tail[end.0]);
            for (i, &(k, near, far)) in ends.iter().enumerate() {
                let at = match (ports, out) {
                    (_, Some(out)) => {
                        let by = if pointed(node) {
                            slack(node).min(s * 0.9)
                        } else {
                            (slack(node) * 0.6).min(s * 1.4)
                        };
                        let side_dir = if (far - out).abs() < 1.0 {
                            // 对面与出发点同列时按节点相对位置偏开，避免重叠
                            let other = if heads {
                                flow.edges[k].from
                            } else {
                                flow.edges[k].to
                            };
                            if plan.centers[other].0 < center {
                                -1.0
                            } else {
                                1.0
                            }
                        } else if far < out {
                            -1.0
                        } else {
                            1.0
                        };
                        (out + side_dir * by).clamp(low, high)
                    }
                    (Ports::Spread, _) if count > 1 => {
                        low + (high - low) * (i as f32 + 0.5) / count as f32
                    }
                    (Ports::Spread, _) => near.clamp(low, high),
                    // 共用的接点取对面各点中在安全居中区内、离中心最近的一个，没有时取中心。
                    (Ports::Shared, _) => (ends.iter())
                        .map(|end| end.1)
                        .filter(|near| (near - center).abs() <= snap_half)
                        .min_by(|a, b| (a - center).abs().total_cmp(&(b - center).abs()))
                        .unwrap_or(center),
                };
                if heads {
                    head[k] = at
                } else {
                    tail[k] = at
                }
            }
        }
    }

    // 节点顶侧（`downward == false`）同时存在正向入边和向上回边时，让正向入边落在中心顶点，
    // 向上回边偏往走廊一侧，避免正向主干为了给回边让位而出现微小折弯。
    for (&(node, downward), side) in &sides {
        if downward || ports != Ports::Shared {
            continue;
        }
        let has_in = side.iter().any(|e| e.1);
        let has_out = side.iter().any(|e| !e.1 && !arrow_tail(e.0));
        if !(has_in && has_out) {
            continue;
        }
        let center = plan.centers[node].0;
        let (low, high) = (center - slack(node), center + slack(node));
        let by = if pointed(node) {
            slack(node).min(s * 0.9)
        } else {
            (slack(node) * 0.6).min(s * 1.4)
        };
        for &(k, is_head, far) in side {
            if is_head {
                head[k] = center;
                // 若入边是 1 跳直连且中心落在上层节点宽内，顺带把上层出发点拉直成纯竖线。
                if !has_reverse[k] && routes[k].is_some_and(|r| r.points.len() == 3) {
                    let from = flow.edges[k].from;
                    let fc = plan.centers[from].0;
                    if (center - fc).abs() <= slack(from) * 0.85 {
                        tail[k] = center;
                    }
                }
            } else if !arrow_tail(k) {
                let dir_sign = if far < center { -1.0 } else { 1.0 };
                tail[k] = (center + dir_sign * by).clamp(low, high);
            }
        }
    }

    // 针对相邻两层之间的双向边对（A -> B 与 B -> A，均 3 点）：
    // 让下层节点 B 的两个接点分列左右，与上层节点 A 的接点同序排列（不交叉）。
    for (k, e) in flow.edges.iter().enumerate() {
        if !has_reverse[k] || routes[k].is_none_or(|r| r.points.len() != 3) {
            continue;
        }
        // 只处理向下的那条边，顺带排好它的反向边。
        let p = &routes[k].unwrap().points;
        if p[2].1 <= p[0].1 {
            continue;
        }
        let Some(rev) = flow.edges.iter().enumerate().find_map(|(j, o)| {
            (j != k
                && o.from == e.to
                && o.to == e.from
                && routes[j].is_some_and(|r| r.points.len() == 3))
            .then_some(j)
        }) else {
            continue;
        };
        let (ax, bx) = (plan.centers[e.from].0, plan.centers[e.to].0);
        let sep_b = (slack(e.to) * 0.45).min(s * 1.3);
        let (low_b, high_b) = (bx - slack(e.to), bx + slack(e.to));
        // 若 B 在 A 左侧：向下边走内侧（B 偏右，A 底部中心），回边走外侧（B 偏左，A 偏左），零交叉。
        // 若 B 在 A 右侧：对称镜像。
        if bx <= ax {
            head[k] = (bx + sep_b).clamp(low_b, high_b);
            tail[rev] = (bx - sep_b).clamp(low_b, high_b);
            if head[rev] >= tail[k] {
                let sep_a = slack(e.from).min(s * 0.9);
                head[rev] = (tail[k] - sep_a).clamp(ax - slack(e.from), ax + slack(e.from));
            }
        } else {
            head[k] = (bx - sep_b).clamp(low_b, high_b);
            tail[rev] = (bx + sep_b).clamp(low_b, high_b);
            if head[rev] <= tail[k] {
                let sep_a = slack(e.from).min(s * 0.9);
                head[rev] = (tail[k] + sep_a).clamp(ax - slack(e.from), ax + slack(e.from));
            }
        }
    }

    // 一条横线段：所在的连线和段、两端的列、所在的空隙（上面一层的序号）、可用的纵向范围，
    // 以及分到的轨道。
    struct Jog {
        edge: usize,
        at: usize,
        columns: (f32, f32),
        /// 横线段上端（纵坐标较小一侧）对应的列。
        top_col: f32,
        /// 横线段下端（纵坐标较大一侧）对应的列。
        bot_col: f32,
        gap: usize,
        band: (f32, f32),
        track: usize,
    }
    let row_of = |along: f32| {
        let off = |r: &usize| (plan.rows[*r].center - along).abs();
        (0..plan.rows.len()).min_by(|a, b| off(a).total_cmp(&off(b)))
    };
    let near = |p: Point, q: Point| (p.0 - q.0).abs() < 0.01 && (p.1 - q.1).abs() < 0.01;
    let level = |p: Point, q: Point| (p.1 - q.1).abs() < 0.01;

    // 各条连线经过的点，两端是接点所在的列，没有路线的连线为空。
    let mut lanes: Vec<Vec<Point>> = vec![Vec::new(); flow.edges.len()];
    // 奇数层上无标签的过路点：连线和点的序号。
    let mut passing: Vec<(usize, usize)> = Vec::new();
    for (k, route) in routes.iter().enumerate() {
        let Some(route) = route else { continue };
        let mut centers = route.points.clone();
        let n = centers.len();
        centers[0].0 = tail[k];
        centers[n - 1].0 = head[k];
        // 相邻两个偶数层的点横向相差不到 [`SNAP`] 时对齐。
        for i in (2..n - 1).step_by(2) {
            if (centers[i].0 - centers[i - 2].0).abs() < s * SNAP {
                centers[i].0 = centers[i - 2].0;
            }
        }
        let has_label = !flow.edges[k].label.is_empty();
        // 真节点都在偶数层，奇数层只有连线经过的点：无标签的过路点移到下一点所在的列，避免
        // 逐层来回；带标签的奇数层点先保留布局列，后面再做单跳/长边拉直。
        // 相邻双向边对中的无标签回边（向上返回）：中间过路点保持在外侧出发列 `centers[0].0`，
        // 让竖直段留在外侧、横线段挪到上层空隙与正向边同隙分轨，彻底消除两线交叉。
        let outer_return = has_reverse[k] && n == 3 && !has_label && centers[2].1 < centers[0].1;
        for i in (1..n - 1).step_by(2) {
            if !(has_label && route.label.is_some_and(|p| near(p, route.points[i]))) {
                centers[i].0 = if outer_return {
                    centers[i - 1].0
                } else {
                    centers[i + 1].0
                };
                passing.push((k, i));
            }
        }
        lanes[k] = centers;
    }

    // 辅助：检查某列 `col_x` 在纵坐标 `y` 上是否与其他边的标签冲突。
    let label_half = |k: usize| {
        let extent = if vertical { texts[k].w } else { texts[k].h };
        extent / 2.0 + s * LABEL_CLEAR
    };
    let label_pos_in_lane = |k: usize, lanes: &[Vec<Point>]| -> Option<Point> {
        let route = routes[k]?;
        let p = route.label?;
        let idx = route.points.iter().position(|&q| near(p, q))?;
        lanes[k].get(idx).copied()
    };

    // 优化 A：单跳带标签边（n == 3），把中间标签列对齐到目标列 `head[k]`（若不与其他同层标签
    // 冲突），消除 C 形回折与双 Z 形阶梯！
    for k in 0..flow.edges.len() {
        if lanes[k].len() != 3 || flow.edges[k].label.is_empty() {
            continue;
        }
        let y_mid = lanes[k][1].1;
        let my_half = label_half(k);
        // 候选列优先选目标列 `head[k]`，其次起点列 `tail[k]`（二者相同则自然一条直线）。
        let candidates = [lanes[k][2].0, lanes[k][0].0];
        for cand in candidates {
            let collides_label = (0..flow.edges.len()).any(|other| {
                if other == k || flow.edges[other].label.is_empty() {
                    return false;
                }
                label_pos_in_lane(other, &lanes).is_some_and(|op| {
                    level(op, (cand, y_mid)) && (op.0 - cand).abs() < my_half + label_half(other)
                })
            });
            let collides_lane = (0..flow.edges.len()).any(|other| {
                if other == k || lanes[other].is_empty() {
                    return false;
                }
                lanes[other]
                    .iter()
                    .any(|&op| level(op, (cand, y_mid)) && (op.0 - cand).abs() < my_half)
            });
            if !collides_label && !collides_lane {
                lanes[k][1].0 = cand;
                break;
            }
        }
    }

    // 优化 B：跨多层长边/回边（n >= 5），把所有中间过路点统一收束到单条无遮挡的竖直通道，
    // 彻底消除每一层都左右小幅摆动的阶梯线。
    let node_margin = s * 0.75;
    for k in 0..flow.edges.len() {
        let n = lanes[k].len();
        if n < 5 {
            continue;
        }
        let y_min = lanes[k][0].1.min(lanes[k][n - 1].1);
        let y_max = lanes[k][0].1.max(lanes[k][n - 1].1);
        let mid_ys: Vec<f32> = lanes[k][1..n - 1].iter().map(|p| p.1).collect();

        // 收集候选通道列：标签原列、最右/最左过路列、各中间点列。
        let mut cands: Vec<f32> = Vec::with_capacity(n + 2);
        if let Some(lp) = label_pos_in_lane(k, &lanes) {
            cands.push(lp.0);
        }
        let max_mid = lanes[k][1..n - 1]
            .iter()
            .map(|p| p.0)
            .fold(f32::MIN, f32::max);
        let min_mid = lanes[k][1..n - 1]
            .iter()
            .map(|p| p.0)
            .fold(f32::MAX, f32::min);
        cands.push(max_mid);
        cands.push(min_mid);
        for p in &lanes[k][1..n - 1] {
            cands.push(p.0);
        }

        let start_x = lanes[k][0].0;
        let end_x = lanes[k][n - 1].0;
        let my_half = if flow.edges[k].label.is_empty() {
            s * 0.35
        } else {
            label_half(k)
        };

        let is_clear = |cx: f32| -> bool {
            // 1. 不穿过起止层之间的任何真实节点。
            let hits_node = (0..flow.nodes.len()).any(|v| {
                let (nx, ny) = plan.centers[v];
                if ny <= y_min + 1.0 || ny >= y_max - 1.0 {
                    return false;
                }
                let hw = across(v) + node_margin;
                (cx - nx).abs() < hw
            });
            if hits_node {
                return false;
            }
            // 2. 不与其他边在相同中间层上的标签或通道重叠。
            let hits_other = (0..flow.edges.len()).any(|other| {
                if other == k || lanes[other].is_empty() {
                    return false;
                }
                let other_label_x = label_pos_in_lane(other, &lanes);
                for &my_y in &mid_ys {
                    if let Some(ol) = other_label_x {
                        if level(ol, (cx, my_y))
                            && (ol.0 - cx).abs() < my_half + label_half(other)
                        {
                            return true;
                        }
                    }
                    if lanes[other]
                        .iter()
                        .skip(1)
                        .take(lanes[other].len().saturating_sub(2))
                        .any(|&op| level(op, (cx, my_y)) && (op.0 - cx).abs() < s * PITCH)
                    {
                        return true;
                    }
                }
                false
            });
            !hits_other
        };

        if let Some(best_col) = cands
            .into_iter()
            .filter(|&cx| is_clear(cx))
            .min_by(|&a, &b| {
                let cost = |x: f32| (x - start_x).abs() + (x - end_x).abs();
                cost(a).total_cmp(&cost(b))
            })
        {
            for p in &mut lanes[k][1..n - 1] {
                p.0 = best_col;
            }
        }
    }

    // 过路点所在的列上有其他连线的文字时，改用上一点的列。那一列也有文字或其他连线时，用布局
    // 为它预留的列。
    let on_text = |k: usize, at: Point, lanes: &[Vec<Point>]| {
        (0..flow.edges.len()).any(|other| {
            if other == k || flow.edges[other].label.is_empty() {
                return false;
            }
            label_pos_in_lane(other, lanes)
                .is_some_and(|p| level(p, at) && (p.0 - at.0).abs() < label_half(other))
        })
    };
    for (k, i) in passing {
        let (Some(route), at) = (routes[k], lanes[k][i]) else {
            continue;
        };
        if !on_text(k, at, &lanes) {
            continue;
        }
        let before = (lanes[k][i - 1].0, at.1);
        let taken = lanes.iter().enumerate().any(|(other, lane)| {
            let close = |&p: &Point| level(p, before) && (p.0 - before.0).abs() < s * PITCH;
            other != k && lane.iter().any(close)
        });
        lanes[k][i].0 = if taken || on_text(k, before, &lanes) {
            route.points[i].0
        } else {
            before.0
        };
    }

    let mut lines: Vec<Option<Vec<Point>>> = vec![None; flow.edges.len()];
    let mut labels: Vec<Option<Point>> = vec![None; flow.edges.len()];
    let mut jogs: Vec<Jog> = Vec::new();
    for (k, edge) in flow.edges.iter().enumerate() {
        let Some(route) = routes[k] else { continue };
        let centers = &lanes[k];
        let n = centers.len();
        labels[k] = route.label.map(|p| {
            let at = route.points.iter().position(|&q| near(p, q));
            plan.place(at.map_or(p, |i| centers[i]), flow.dir)
        });
        let mut points = centers.clone();
        let toward =
            |from: Point, to: Point, by: f32| (from.0, from.1 + by * (to.1 - from.1).signum());
        let off = |node: usize, at: f32| at - plan.centers[node].0;
        points[0] = toward(
            points[0],
            points[1],
            reach(edge.from, off(edge.from, tail[k])),
        );
        points[n - 1] = toward(
            points[n - 1],
            points[n - 2],
            reach(edge.to, off(edge.to, head[k])),
        );
        for (at, pair) in centers.windows(2).enumerate() {
            let (a, b) = (pair[0], pair[1]);
            // 相差不到 1.5 逻辑像素的不拐弯，画成一条几乎竖直的线。
            if (a.0 - b.0).abs() < 1.5 {
                continue;
            }
            let Some(gap) = row_of(a.1.min(b.1)) else {
                continue;
            };
            let (above, below) = (
                plan.rows[gap],
                plan.rows[(gap + 1).min(plan.rows.len() - 1)],
            );
            // 横线段走在两层的子图边距之间；没有这样的空隙时用两层之间的全部范围。
            let narrow = (above.bottom + above.clear.1, below.top - below.clear.0);
            let band = if narrow.1 - narrow.0 > s * 0.5 {
                narrow
            } else {
                (above.bottom, below.top)
            };
            let (top_col, bot_col) = if a.1 <= b.1 { (a.0, b.0) } else { (b.0, a.0) };
            jogs.push(Jog {
                edge: k,
                at,
                columns: (a.0, b.0),
                top_col,
                bot_col,
                gap,
                band,
                track: 0,
            });
        }
        lines[k] = Some(points);
    }

    // 同一个空隙里的横线段依次取第一条不冲突的轨道：横向不重叠，或者有一端在同一列。
    let same = |a: f32, b: f32| (a - b).abs() < 0.5;
    let left = |j: &Jog| j.columns.0.min(j.columns.1);
    let right = |j: &Jog| j.columns.0.max(j.columns.1);
    let mut order: Vec<usize> = (0..jogs.len()).collect();
    order.sort_by(|&a, &b| left(&jogs[a]).total_cmp(&left(&jogs[b])));
    for (i, &j) in order.iter().enumerate() {
        let fits = |track: usize| {
            order[..i].iter().all(|&o| {
                let (a, b) = (&jogs[o], &jogs[j]);
                let apart = a.gap != b.gap
                    || a.track != track
                    || right(a) + s * 0.4 < left(b)
                    || right(b) + s * 0.4 < left(a);
                apart || same(a.columns.0, b.columns.0) || same(a.columns.1, b.columns.1)
            })
        };
        jogs[j].track = (0..).find(|&t| fits(t)).unwrap_or(0);
    }

    // 优化 C：同空隙内，若交换两条不同轨道横线段的上下顺序能减少横/竖段交叉，则交换它们。
    let pair_crossings = |upper: &Jog, lower: &Jog| -> usize {
        let mut c = 0;
        let (ul, ur) = (left(upper), right(upper));
        let (ll, lr) = (left(lower), right(lower));
        // 下方横线的上竖段（在 lower.top_col）穿过上方横线
        if lower.top_col > ul + 0.5 && lower.top_col < ur - 0.5 {
            c += 1;
        }
        // 上方横线的下竖段（在 upper.bot_col）穿过下方横线
        if upper.bot_col > ll + 0.5 && upper.bot_col < lr - 0.5 {
            c += 1;
        }
        c
    };
    for _ in 0..4 {
        let mut swapped = false;
        for i in 0..jogs.len() {
            for j in (i + 1)..jogs.len() {
                if jogs[i].gap != jogs[j].gap || jogs[i].track == jogs[j].track {
                    continue;
                }
                let (ti, tj) = (jogs[i].track, jogs[j].track);
                let now = if ti < tj {
                    pair_crossings(&jogs[i], &jogs[j])
                } else {
                    pair_crossings(&jogs[j], &jogs[i])
                };
                let alt = if ti < tj {
                    pair_crossings(&jogs[j], &jogs[i])
                } else {
                    pair_crossings(&jogs[i], &jogs[j])
                };
                if alt < now {
                    // 仅当目标轨道上无其他冲突线段时交换。
                    let gap = jogs[i].gap;
                    let can_put = |idx: usize, tr: usize, ignore: usize| {
                        jogs.iter().enumerate().all(|(o, jo)| {
                            if o == idx || o == ignore || jo.gap != gap || jo.track != tr {
                                return true;
                            }
                            right(jo) + s * 0.4 < left(&jogs[idx])
                                || right(&jogs[idx]) + s * 0.4 < left(jo)
                                || same(jo.columns.0, jogs[idx].columns.0)
                                || same(jo.columns.1, jogs[idx].columns.1)
                        })
                    };
                    if can_put(i, tj, j) && can_put(j, ti, i) {
                        jogs[i].track = tj;
                        jogs[j].track = ti;
                        swapped = true;
                    }
                }
            }
        }
        if !swapped {
            break;
        }
    }

    let mut used = vec![0usize; plan.rows.len()];
    for jog in &jogs {
        used[jog.gap] = used[jog.gap].max(jog.track + 1);
    }
    // 轨道与上下两层之间各留一段直线，相邻两条轨道相隔 [`PITCH`]；空隙不够高时报告还需要增加的
    // 高度。
    let lead = s * if ports == Ports::Spread {
        LEAD_SPREAD
    } else {
        LEAD
    };
    let pitch = s * PITCH;
    let mut room = vec![0f32; plan.rows.len()];
    for jog in &jogs {
        let needed = lead * 2.0 + (used[jog.gap] - 1) as f32 * pitch;
        room[jog.gap] = room[jog.gap].max(needed - (jog.band.1 - jog.band.0));
    }
    let mut added = vec![0usize; flow.edges.len()];
    for jog in &jogs {
        // 各轨道在留出两段直线之后的范围内均匀排开；范围不足时都在空隙的正中。
        let inner = (jog.band.1 - jog.band.0 - lead * 2.0).max(0.0);
        let middle = (jog.band.0 + jog.band.1) / 2.0;
        let slot = (jog.track as f32 + 0.5) / used[jog.gap] as f32 - 0.5;
        let along = middle + inner * slot;
        let Some(points) = lines[jog.edge].as_mut() else {
            continue;
        };
        // 每条横线段在原来的两点之间加两个拐点；同一条连线上前面的段已加入的拐点使下标后移。
        let at = jog.at + 1 + added[jog.edge];
        points.splice(at..at, [(jog.columns.0, along), (jog.columns.1, along)]);
        added[jog.edge] += 2;
    }
    let radius = s * RADIUS;
    let squared = (lines.into_iter().zip(labels))
        .map(|(line, label)| {
            let line = rounded(&line?, radius);
            let line = line.into_iter().map(|p| plan.place(p, flow.dir)).collect();
            Some((line, label))
        })
        .collect();
    (squared, room)
}

/// 把折线 `points` 的各个拐角换成半径不超过 `radius` 的圆角（以二次贝塞尔曲线近似，各取 4 点）。
fn rounded(points: &[Point], radius: f32) -> Vec<Point> {
    let mut out = vec![points[0]];
    for w in points.windows(3) {
        let (a, corner, b) = (w[0], w[1], w[2]);
        // 三点共线时不是拐角，中间一点不必保留。
        let turn = (corner.0 - a.0) * (b.1 - corner.1) - (corner.1 - a.1) * (b.0 - corner.0);
        if turn.abs() < 0.01 {
            continue;
        }
        let length = |p: Point, q: Point| ((p.0 - q.0).powi(2) + (p.1 - q.1).powi(2)).sqrt();
        let r = radius
            .min(length(a, corner) / 2.0)
            .min(length(corner, b) / 2.0);
        let back = |from: Point| {
            let d = length(from, corner).max(1e-3);
            (
                corner.0 + (from.0 - corner.0) * r / d,
                corner.1 + (from.1 - corner.1) * r / d,
            )
        };
        let (start, end) = (back(a), back(b));
        for k in 0..=4 {
            let t = k as f32 / 4.0;
            let u = 1.0 - t;
            out.push((
                u * u * start.0 + 2.0 * u * t * corner.0 + t * t * end.0,
                u * u * start.1 + 2.0 * u * t * corner.1 + t * t * end.1,
            ));
        }
    }
    out.push(points[points.len() - 1]);
    out.dedup_by(|a, b| (a.0 - b.0).abs() < 0.01 && (a.1 - b.1).abs() < 0.01);
    out
}
