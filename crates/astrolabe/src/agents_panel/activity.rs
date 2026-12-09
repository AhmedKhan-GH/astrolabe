//! Agents Activity view: live Spawn Tree, Message Flow graph with Bezier packet
//! transit, chronological Live Feed inspector, and Watched Coordination Files modal.

use std::collections::{HashMap, HashSet};
use std::path::PathBuf;

use astrolabe_engines::agents::{
    self, ActivitySnapshot, AgentId, AgentMessage, AgentNode, AgentRunState, FeedItem, FeedKind,
    MessageKind, paths,
};
use astrolabe_kit::sternbild_tokens::{motion, space};
use astrolabe_kit::{
    Pane, StatusTone, color, draw, font_size, metric, paint_status_chip, pane_child,
    primary_button, split_horizontal, split_vertical, status_chip_size, theme,
};
use egui::{
    Align, Color32, CursorIcon, FontId, Layout, Pos2, Rect, RichText, ScrollArea, Sense, Shape,
    Stroke, Ui, UiBuilder, Vec2, pos2, vec2,
};

use super::{AgentsPanel, Click, ICON, PAD};
use crate::widgets;

/// Packet edge transit duration derived from `sternbild_tokens::motion::duration::MOVE_MS` (`0.3 s`).
pub(crate) const PACKET_DURATION: f64 = motion::duration::MOVE_MS as f64 / 1000.0;

/// Packet easing curve derived from `sternbild_tokens::motion::easing::STANDARD`.
pub(crate) const PACKET_EASING: [f32; 4] = motion::easing::STANDARD;

/// Exit notice hold duration (`5.0 s`) matching `agents::limits::ollama::EVERY` reconciliation.
pub(crate) const EXIT_NOTICE_SECS: f64 = agents::limits::ollama::EVERY.as_secs_f64();

/// Exit fade duration (`0.3 s`) matching `egui::style::ScrollAnimation::default().duration.max`.
pub(crate) const EXIT_FADE_SECS: f32 = PACKET_DURATION as f32;

/// Visible row in the Activity live map with its pre-order depth and animated opacity.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct MapRow {
    pub(crate) agent_idx: usize,
    pub(crate) depth: usize,
    pub(crate) opacity: f32,
}

/// Evaluates a CSS cubic Bezier easing curve `[x1, y1, x2, y2]` at normalized time `u in [0, 1]`.
pub(crate) fn eval_cubic_bezier(control: [f32; 4], u: f32) -> f32 {
    let x = u.clamp(0.0, 1.0);
    if x <= 0.0 {
        return 0.0;
    }
    if x >= 1.0 {
        return 1.0;
    }

    let [x1, y1, x2, y2] = control;
    let cx = 3.0 * x1;
    let bx = 3.0 * (x2 - x1) - cx;
    let ax = 1.0 - cx - bx;

    let cy = 3.0 * y1;
    let by = 3.0 * (y2 - y1) - cy;
    let ay = 1.0 - cy - by;

    let sample_x = |t: f32| ((ax * t + bx) * t + cx) * t;
    let sample_dx = |t: f32| (3.0 * ax * t + 2.0 * bx) * t + cx;
    let sample_y = |t: f32| ((ay * t + by) * t + cy) * t;

    // Bracketed Newton-Raphson guarantees convergence for monotonic x(t).
    let mut lo = 0.0_f32;
    let mut hi = 1.0_f32;
    let mut t = x;
    for _ in 0..16 {
        let err = sample_x(t) - x;
        if err.abs() < 1e-6 {
            break;
        }
        if err < 0.0 {
            lo = t;
        } else {
            hi = t;
        }
        let dx = sample_dx(t);
        let candidate = if dx.abs() > 1e-6 {
            t - err / dx
        } else {
            0.5 * (lo + hi)
        };
        t = if candidate > lo && candidate < hi {
            candidate
        } else {
            0.5 * (lo + hi)
        };
    }

    sample_y(t).clamp(0.0, 1.0)
}

/// Returns eased packet transit progress in `0.0..=1.0` while `msg_at` is in flight at `now`.
pub(crate) fn packet_progress(msg_at: f64, now: f64) -> Option<f32> {
    let dt = now - msg_at;
    if dt < 0.0 || dt >= PACKET_DURATION - f64::from(f32::EPSILON) {
        return None;
    }
    let u = (dt / PACKET_DURATION).clamp(0.0, 1.0) as f32;
    Some(eval_cubic_bezier(PACKET_EASING, u))
}

/// Computes the three non-overlapping horizontal pane rectangles for the Activity workspace.
pub(crate) fn activity_pane_rects(workspace: Rect, scale: f32) -> (Rect, Rect, Rect) {
    let left_min = 320.0 * scale;
    let mid_min = 300.0 * scale;
    let right_min = 320.0 * scale;
    let (tree_rect, rest) = split_horizontal(workspace, 0.31, left_min, mid_min + right_min);
    let (flow_rect, feed_rect) = split_horizontal(rest, 0.46, mid_min, right_min);
    (tree_rect, flow_rect, feed_rect)
}

/// Placed node rectangle in the Message Flow graph canvas.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct PlacedNode {
    pub(crate) agent_idx: usize,
    pub(crate) depth: usize,
    pub(crate) rect: Rect,
}

/// Computed graph layout for all agent nodes inside a canvas `Rect`.
#[derive(Clone, Debug, Default)]
pub(crate) struct GraphLayout {
    pub(crate) nodes: Vec<PlacedNode>,
    pub(crate) by_id: HashMap<AgentId, Rect>,
}

/// Lays out agent nodes left-to-right by tree depth and top-to-bottom in `tree_rows()` order.
pub(crate) fn compute_graph_layout(
    canvas: Rect,
    snapshot: &ActivitySnapshot,
    rows: &[(usize, usize)],
    scale: f32,
) -> GraphLayout {
    if rows.is_empty() || canvas.width() <= 2.0 || canvas.height() <= 2.0 {
        return GraphLayout::default();
    }

    let pad_x = (metric::GAP * scale).min(canvas.width() * 0.15).floor();
    let pad_y = (metric::GAP * scale).min(canvas.height() * 0.15).floor();
    let inner = Rect::from_min_max(
        pos2(canvas.left() + pad_x, canvas.top() + pad_y),
        pos2(
            (canvas.right() - pad_x).max(canvas.left() + pad_x + 1.0),
            (canvas.bottom() - pad_y).max(canvas.top() + pad_y + 1.0),
        ),
    );

    let max_depth = rows.iter().map(|&(_, depth)| depth).max().unwrap_or(0);
    let cols = max_depth + 1;
    let mut columns: Vec<Vec<usize>> = vec![Vec::new(); cols];
    for &(idx, depth) in rows {
        columns[depth].push(idx);
    }

    let max_per_col = columns.iter().map(Vec::len).max().unwrap_or(1).max(1);

    let node_w = if cols == 1 {
        (inner.width() * 0.50)
            .clamp(100.0 * scale, 168.0 * scale)
            .min(inner.width())
            .floor()
            .max(1.0)
    } else {
        let slot_w = inner.width() / cols as f32;
        let min_col_gap = (space::S3 * scale).min(inner.width() / (cols as f32 * 2.0));
        let max_fit_w = ((inner.width() - min_col_gap * (cols - 1) as f32) / cols as f32).max(1.0);
        (slot_w * 0.70)
            .clamp(84.0 * scale, 160.0 * scale)
            .min(max_fit_w)
            .floor()
            .max(1.0)
    };

    let ideal_h = (metric::ROW * 2.0 * scale).floor();
    let avail_h = inner.height().max(1.0);
    let row_gap = (space::S2 * scale).min(avail_h / (max_per_col as f32 * 2.0));
    let max_fit_h = ((avail_h - row_gap * (max_per_col - 1) as f32) / max_per_col as f32).max(1.0);
    let node_h = ideal_h.min(max_fit_h).floor().max(1.0);

    let mut nodes = Vec::with_capacity(rows.len());
    let mut by_id = HashMap::with_capacity(rows.len());

    for (depth, col) in columns.iter().enumerate() {
        if col.is_empty() {
            continue;
        }
        let x = if cols == 1 {
            (inner.center().x - node_w * 0.5).floor()
        } else {
            let step_x = (inner.width() - node_w) / (cols - 1) as f32;
            (inner.left() + depth as f32 * step_x).floor()
        };
        let slot_h = avail_h / col.len() as f32;
        for (slot, &agent_idx) in col.iter().enumerate() {
            let cy = inner.top() + (slot as f32 + 0.5) * slot_h;
            let top = (cy - node_h * 0.5)
                .clamp(inner.top(), (inner.bottom() - node_h).max(inner.top()))
                .floor();
            let rect = Rect::from_min_size(pos2(x, top), vec2(node_w, node_h));
            by_id.insert(snapshot.agents[agent_idx].id.clone(), rect);
            nodes.push(PlacedNode {
                agent_idx,
                depth,
                rect,
            });
        }
    }

    GraphLayout { nodes, by_id }
}

/// Computes directed edge anchor points between `from` and `to` with optional perpendicular offset.
pub(crate) fn edge_endpoints(from: Rect, to: Rect, offset: f32) -> (Pos2, Pos2) {
    let dx = to.center().x - from.center().x;
    if dx.abs() > 1.0 {
        let max_off = (from.height().min(to.height()) * 0.35).max(0.0);
        let dy = offset.clamp(-max_off, max_off);
        if dx > 0.0 {
            (
                pos2(from.right(), from.center().y + dy),
                pos2(to.left(), to.center().y + dy),
            )
        } else {
            (
                pos2(from.left(), from.center().y + dy),
                pos2(to.right(), to.center().y + dy),
            )
        }
    } else {
        let max_off = (from.width().min(to.width()) * 0.35).max(0.0);
        let dx_off = offset.clamp(-max_off, max_off);
        if to.center().y >= from.center().y {
            (
                pos2(from.center().x + dx_off, from.bottom()),
                pos2(to.center().x + dx_off, to.top()),
            )
        } else {
            (
                pos2(from.center().x + dx_off, from.top()),
                pos2(to.center().x + dx_off, to.bottom()),
            )
        }
    }
}

fn run_state_tone(state: AgentRunState) -> StatusTone {
    match state {
        AgentRunState::Running => StatusTone::Ok,
        AgentRunState::Finished => StatusTone::Neutral,
        AgentRunState::Died => StatusTone::Error,
    }
}

fn message_kind_tone(kind: &MessageKind) -> StatusTone {
    match kind {
        MessageKind::SpawnPrompt => StatusTone::Ok,
        MessageKind::CoordinationFile { .. } => StatusTone::Info,
    }
}

fn feed_item_tone(item: &FeedItem) -> StatusTone {
    match item.kind {
        FeedKind::Prompt => StatusTone::Info,
        FeedKind::ToolCall => StatusTone::Warn,
        FeedKind::ToolResult if item.is_error => StatusTone::Error,
        FeedKind::ToolResult => StatusTone::Ok,
        FeedKind::Reply => StatusTone::Neutral,
    }
}

fn agent_row_a11y_label(node: &AgentNode) -> String {
    match node.pid {
        Some(pid) => format!("{} {}: {}", node.label, pid, node.state.label()),
        None => format!("{}: {}", node.label, node.state.label()),
    }
}

fn agent_tooltip(node: &AgentNode, now: f64) -> String {
    let mut lines = Vec::new();
    match node.pid {
        Some(pid) => lines.push(format!("{} · PID {pid}", node.label)),
        None => lines.push(node.label.clone()),
    }
    if let Some(model) = &node.model {
        lines.push(format!("Model: {model}"));
    }
    lines.push(format!("State: {}", node.state.label()));
    lines.push(format!(
        "Link: {}",
        if node.link.is_linked() {
            "Linked"
        } else {
            "Unlinked"
        }
    ));
    lines.push(format!("Age: {}", agents::elapsed(node.age_secs(now))));
    lines.join("\n")
}

fn continues_at_depth(rows: &[MapRow], pos: usize, target_depth: usize) -> bool {
    for row in &rows[pos + 1..] {
        if row.depth == target_depth {
            return true;
        }
        if row.depth < target_depth {
            return false;
        }
    }
    false
}

fn paint_directed_edge(
    painter: &egui::Painter,
    p0: Pos2,
    p1: Pos2,
    edge_color: Color32,
    scale: f32,
) {
    let delta = p1 - p0;
    let len = delta.length();
    if len < 2.0 {
        return;
    }
    let dir = delta / len;
    let perp = vec2(-dir.y, dir.x);
    let head_len = (7.0 * scale).min(len * 0.4);
    let head_half_w = 3.2 * scale;
    let shaft_end = p1 - dir * head_len;
    painter.line_segment([p0, shaft_end], Stroke::new(metric::RULE, edge_color));
    painter.add(Shape::convex_polygon(
        vec![
            p1,
            shaft_end + perp * head_half_w,
            shaft_end - perp * head_half_w,
        ],
        edge_color,
        Stroke::NONE,
    ));
}

fn paint_centered_muted(ui: &mut Ui, rect: Rect, text: &str) {
    let resp = ui.interact(
        rect,
        ui.scope_id().with(("activity_empty", text)),
        Sense::hover(),
    );
    resp.widget_info(|| egui::WidgetInfo::labeled(egui::Role::Label, true, text));
    theme::paint_job(
        ui.painter(),
        rect,
        theme::sans_job(text, font_size::BODY, color::FAINT, false),
        Align::Center,
        false,
    );
}

fn short_agent_name<'a>(snapshot: &'a ActivitySnapshot, id: &'a AgentId) -> &'a str {
    snapshot.agent(id).map_or(id.as_str(), |n| n.label.as_str())
}

struct TreeColumns {
    agent: (f32, f32),
    model: (f32, f32),
    state: (f32, f32),
    age: (f32, f32),
}

impl TreeColumns {
    fn compute(rect: Rect, state_w: f32, scale: f32) -> Self {
        let pad = metric::PAD * scale;
        let gap = space::S2 * scale * 0.75;
        let age_w = (54.0 * scale).min((rect.width() * 0.18).max(32.0));
        let age_r = (rect.right() - pad).floor();
        let age_l = (age_r - age_w).max(rect.left() + pad).floor();

        let state_r = (age_l - gap).max(rect.left() + pad);
        let state_l = (state_r - state_w).max(rect.left() + pad).floor();

        let left_start = (rect.left() + pad).floor();
        let rem = (state_l - gap - left_start).max(2.0);
        let agent_w = (rem * 0.62).floor().max(1.0);
        let agent_r = (left_start + agent_w)
            .min(state_l - gap)
            .max(left_start + 1.0);
        let model_l = (agent_r + gap).min(state_l - gap).floor();
        let model_r = (state_l - gap).max(model_l + 1.0);

        Self {
            agent: (left_start, agent_r),
            model: (model_l, model_r),
            state: (state_l, state_r.max(state_l + 1.0)),
            age: (age_l, age_r.max(age_l + 1.0)),
        }
    }
}

struct MsgColumns {
    channel: (f32, f32),
    kind: (f32, f32),
    message: (f32, f32),
    when: (f32, f32),
}

impl MsgColumns {
    fn compute(rect: Rect, kind_w: f32, scale: f32) -> Self {
        let pad = metric::PAD * scale;
        let gap = space::S2 * scale * 0.75;
        let when_w = (68.0 * scale).min((rect.width() * 0.22).max(40.0));
        let when_r = (rect.right() - pad).floor();
        let when_l = (when_r - when_w).max(rect.left() + pad).floor();

        let left_start = (rect.left() + pad).floor();
        let rem = (when_l - gap - left_start - kind_w - gap * 2.0).max(2.0);
        let chan_w = (rem * 0.44).floor().max(1.0);
        let chan_r = (left_start + chan_w).max(left_start + 1.0);

        let kind_l = (chan_r + gap).floor();
        let kind_r = (kind_l + kind_w).min(when_l - gap).max(kind_l + 1.0);

        let msg_l = (kind_r + gap).min(when_l - gap).floor();
        let msg_r = (when_l - gap).max(msg_l + 1.0);

        Self {
            channel: (left_start, chan_r),
            kind: (kind_l, kind_r),
            message: (msg_l, msg_r),
            when: (when_l, when_r.max(when_l + 1.0)),
        }
    }
}

impl AgentsPanel {
    /// Computes visible `MapRow` entries for the Activity map at `now`, plus the shortest
    /// remaining exit-notice duration (in seconds) when any exited node awaits fade-out.
    pub(crate) fn visible_activity_rows(
        &self,
        ctx: &egui::Context,
        now: f64,
    ) -> (Vec<MapRow>, Option<f64>) {
        let activity = &self.shared.activity;
        let all_rows = activity.tree_rows();
        if all_rows.is_empty() {
            return (Vec::new(), None);
        }
        if self.show_finished {
            let rows = all_rows
                .into_iter()
                .map(|(agent_idx, depth)| MapRow {
                    agent_idx,
                    depth,
                    opacity: 1.0,
                })
                .collect();
            return (rows, None);
        }

        let n = activity.agents.len();
        let disabled_alpha = ctx.style_of(ctx.theme()).visuals.disabled_alpha();
        let mut tree_children: Vec<Vec<usize>> = vec![Vec::new(); n];
        let mut ancestor_at_depth: Vec<usize> = Vec::new();
        for &(idx, depth) in &all_rows {
            if depth > 0
                && let Some(&parent_idx) = ancestor_at_depth.get(depth - 1)
            {
                tree_children[parent_idx].push(idx);
            }
            if ancestor_at_depth.len() <= depth {
                ancestor_at_depth.resize(depth + 1, idx);
            } else {
                ancestor_at_depth[depth] = idx;
            }
        }

        let mut subtree_active = vec![false; n];
        let mut opacities = vec![0.0_f32; n];
        let mut min_remaining_notice: Option<f64> = None;

        for &(idx, _) in all_rows.iter().rev() {
            let node = &activity.agents[idx];
            let is_running = node.state == AgentRunState::Running;
            let remaining_notice = if is_running {
                None
            } else {
                node.ended_at
                    .map(|end| EXIT_NOTICE_SECS - (now - end))
                    .filter(|&rem| rem > 0.0)
            };
            if let Some(rem) = remaining_notice {
                let clamped = rem.min(EXIT_NOTICE_SECS);
                min_remaining_notice =
                    Some(min_remaining_notice.map_or(clamped, |cur| cur.min(clamped)));
            }
            let is_noticing = remaining_notice.is_some();
            let has_active_descendant = tree_children[idx].iter().any(|&c| subtree_active[c]);
            subtree_active[idx] = is_running || is_noticing || has_active_descendant;

            let target = if is_running || (!has_active_descendant && is_noticing) {
                1.0
            } else if has_active_descendant {
                disabled_alpha
            } else {
                0.0
            };

            let anim_id =
                egui::Id::unique(("activity_live_opacity", self.show_finished_gen, &node.id.0));
            let mut opacity = ctx.animate_value_with_time(anim_id, target, EXIT_FADE_SECS);
            let max_child_opacity = tree_children[idx]
                .iter()
                .map(|&c| opacities[c])
                .fold(0.0_f32, f32::max);
            if max_child_opacity > 0.0 {
                opacity = opacity.max(max_child_opacity * disabled_alpha);
            }
            opacities[idx] = opacity;
        }

        let visible = all_rows
            .into_iter()
            .filter_map(|(agent_idx, depth)| {
                let opacity = opacities[agent_idx];
                (opacity > 0.0).then_some(MapRow {
                    agent_idx,
                    depth,
                    opacity,
                })
            })
            .collect();
        (visible, min_remaining_notice)
    }

    /// Ensures `selected_agent` stays pinned to a present session agent (even after exit and fade)
    /// or defaults to the first visible agent on the map when nothing is selected.
    pub(super) fn ensure_selected_agent(&mut self, visible_rows: &[MapRow]) {
        let activity = &self.shared.activity;
        if activity.agents.is_empty() {
            self.selected_agent = None;
            return;
        }
        let still_present = self
            .selected_agent
            .as_ref()
            .is_some_and(|id| activity.agent(id).is_some());
        if !still_present {
            self.selected_agent = visible_rows
                .first()
                .map(|row| activity.agents[row.agent_idx].id.clone());
        }
    }

    /// Steps selection forward (`+1`) or backward (`-1`) through currently visible map rows.
    pub(super) fn step_activity_selection(
        &self,
        ctx: &egui::Context,
        delta: isize,
    ) -> Option<AgentId> {
        let (rows, _) = self.visible_activity_rows(ctx, self.now());
        if rows.is_empty() {
            return None;
        }
        let current = self.selected_agent.as_ref().and_then(|id| {
            rows.iter()
                .position(|row| &self.shared.activity.agents[row.agent_idx].id == id)
        });
        let next = match current {
            Some(pos) => {
                let max_idx = rows.len() - 1;
                if delta < 0 {
                    pos.saturating_sub(delta.unsigned_abs())
                } else {
                    pos.saturating_add(delta as usize).min(max_idx)
                }
            }
            None if delta < 0 => rows.len() - 1,
            None => 0,
        };
        Some(self.shared.activity.agents[rows[next].agent_idx].id.clone())
    }

    /// Renders the three-pane Agents Activity workspace (`Spawn Tree`, `Message Flow`, `Live Feed`).
    pub(super) fn show_activity_workspace(
        &mut self,
        ui: &mut Ui,
        workspace: Rect,
        clicks: &mut Vec<Click>,
    ) {
        let now = self.now();
        let (visible_rows, next_notice_expiry) = self.visible_activity_rows(ui.ctx(), now);
        if !self.demo
            && let Some(rem) = next_notice_expiry
        {
            ui.ctx()
                .request_repaint_after(std::time::Duration::from_secs_f64(rem.max(0.01)));
        }
        self.ensure_selected_agent(&visible_rows);

        let scale = theme::text_scale(ui.ctx());
        let (tree_rect, flow_rect, feed_rect) = activity_pane_rects(workspace, scale);

        let activity = &self.shared.activity;
        let running = activity.running_count();
        let total = activity.agents.len();
        let tree_meta = format!("{running} RUNNING · {total} TOTAL");

        Pane::new("agents_activity_tree", "Spawn Tree", true)
            .meta(&tree_meta)
            .shortcut("⌘4")
            .padding(0.0)
            .show(ui, tree_rect, |ui| {
                self.spawn_tree_body(ui, &visible_rows, now, scale, clicks);
            });

        let opacity_by_id: HashMap<AgentId, f32> = visible_rows
            .iter()
            .map(|row| (activity.agents[row.agent_idx].id.clone(), row.opacity))
            .collect();
        let map_messages: Vec<(&AgentMessage, f32)> = activity
            .messages
            .iter()
            .filter_map(|m| {
                let (&from_op, &to_op) = (opacity_by_id.get(&m.from)?, opacity_by_id.get(&m.to)?);
                Some((m, from_op.min(to_op)))
            })
            .collect();
        let in_flight = map_messages
            .iter()
            .filter(|(m, _)| packet_progress(m.at, now).is_some())
            .count();
        let total_msgs = map_messages.len();
        let flow_meta = if in_flight > 0 {
            format!("{in_flight} IN FLIGHT · {total_msgs} MESSAGES")
        } else {
            format!("{total_msgs} MESSAGES")
        };

        Pane::new("agents_activity_flow", "Message Flow", false)
            .meta(&flow_meta)
            .left_rule(true)
            .padding(0.0)
            .show(ui, flow_rect, |ui| {
                self.message_flow_body(
                    ui,
                    &visible_rows,
                    &opacity_by_id,
                    &map_messages,
                    in_flight,
                    now,
                    scale,
                    clicks,
                );
            });

        let selected_node = self
            .selected_agent
            .as_ref()
            .and_then(|id| activity.agent(id));
        let feed_meta = match selected_node {
            Some(node) if !node.link.is_linked() => "UNLINKED".to_owned(),
            Some(node) => format!("{} EVENTS", node.feed.len()),
            None => "0 EVENTS".to_owned(),
        };

        Pane::new("agents_activity_feed", "Live Feed", false)
            .meta(&feed_meta)
            .left_rule(true)
            .padding(0.0)
            .show(ui, feed_rect, |ui| {
                self.live_feed_body(ui, selected_node, scale);
            });
    }

    // -----------------------------------------------------------------------
    // Left Pane: Spawn Tree

    fn spawn_tree_body(
        &self,
        ui: &mut Ui,
        tree_rows: &[MapRow],
        now: f64,
        scale: f32,
        clicks: &mut Vec<Click>,
    ) {
        ui.spacing_mut().item_spacing = vec2(0.0, 0.0);
        let width = ui.available_width().max(1.0);
        let state_w = (status_chip_size(ui.painter(), "Finished").x + space::S1 * scale)
            .ceil()
            .max(76.0 * scale);

        // Sticky column header strip.
        let (head, _) =
            ui.allocate_exact_size(vec2(width, metric::TABLE_HEADER * scale), Sense::hover());
        let cols = TreeColumns::compute(head, state_w, scale);
        let p = ui.painter();
        draw::rule_h(
            p,
            head.left(),
            head.right(),
            head.bottom() - 1.0,
            color::RULE,
        );

        for (label, (left, right), align) in [
            ("Agent", cols.agent, Align::Min),
            ("Model", cols.model, Align::Min),
            ("State", cols.state, Align::Min),
            ("Age", cols.age, Align::Max),
        ] {
            let cell = Rect::from_min_max(pos2(left, head.top()), pos2(right, head.bottom() - 1.0));
            theme::paint_job(
                p,
                cell,
                theme::label_job(label, color::SECONDARY),
                align,
                true,
            );
        }

        if tree_rows.is_empty() {
            let empty_rect = ui.available_rect_before_wrap();
            paint_centered_muted(ui, empty_rect, "No Active Agents");
            return;
        }

        let indent_step = egui::Style::default().spacing.indent * scale;
        let row_h = ((metric::ROW + space::S3) * scale).floor();
        let icon_size = metric::MARK * scale;
        let pad = metric::PAD * scale;

        ScrollArea::vertical()
            .id_salt("agents_activity_tree_scroll")
            .auto_shrink([false, false])
            .show(ui, |ui| {
                ui.spacing_mut().item_spacing = vec2(0.0, 0.0);
                let w = ui.available_width().max(1.0);

                for (row_pos, row) in tree_rows.iter().enumerate() {
                    let (agent_idx, depth) = (row.agent_idx, row.depth);
                    let node = &self.shared.activity.agents[agent_idx];
                    let is_selected = self.selected_agent.as_ref() == Some(&node.id);
                    let is_exited = node.state != AgentRunState::Running;
                    let row_label = agent_row_a11y_label(node);

                    let (rect, resp) = ui.allocate_exact_size(vec2(w, row_h), Sense::click());
                    resp.widget_info(|| {
                        egui::WidgetInfo::selected(
                            egui::Role::Button,
                            true,
                            is_selected,
                            row_label.clone(),
                        )
                    });

                    let rcols = TreeColumns::compute(rect, state_w, scale);
                    let mut p = ui.painter().clone();
                    p.multiply_opacity(row.opacity);

                    if is_selected {
                        p.rect_filled(rect, 0.0, color::SELECTED);
                        p.rect_filled(
                            Rect::from_min_size(
                                rect.min,
                                vec2(metric::SELECTION_BAR, rect.height()),
                            ),
                            0.0,
                            color::BRONZE,
                        );
                    } else if resp.hovered() {
                        p.rect_filled(rect, 0.0, color::PLATE_HOVER);
                    } else if is_exited {
                        p.rect_filled(rect, 0.0, color::BACKGROUND_APP);
                    }
                    draw::rule_h(
                        &p,
                        rect.left(),
                        rect.right(),
                        rect.bottom() - 1.0,
                        color::RULE_FAINT,
                    );

                    // Tree elbow connectors for child rows.
                    let indent_x = (depth as f32) * indent_step;
                    if depth > 0 {
                        for anc_depth in 1..depth {
                            if continues_at_depth(tree_rows, row_pos, anc_depth) {
                                let anc_x = rect.left()
                                    + pad
                                    + ((anc_depth - 1) as f32) * indent_step
                                    + (indent_step * 0.5).floor();
                                draw::rule_v(
                                    &p,
                                    anc_x,
                                    rect.top(),
                                    rect.bottom(),
                                    color::RULE_FAINT,
                                );
                            }
                        }
                        let branch_x = rect.left()
                            + pad
                            + ((depth - 1) as f32) * indent_step
                            + (indent_step * 0.5).floor();
                        let stem_bottom = if continues_at_depth(tree_rows, row_pos, depth) {
                            rect.bottom()
                        } else {
                            rect.center().y + 1.0
                        };
                        draw::rule_v(&p, branch_x, rect.top(), stem_bottom, color::RULE_FAINT);
                        let elbow_end = (rect.left() + pad + indent_x - 2.0).max(branch_x + 1.0);
                        draw::rule_h(&p, branch_x, elbow_end, rect.center().y, color::RULE_FAINT);
                    }

                    // Agent cell: provider icon + label + optional PID + optional Unlinked tag.
                    let tile_left = (rcols.agent.0 + indent_x)
                        .min((rcols.agent.1 - icon_size).max(rcols.agent.0));
                    let tile_rect = Rect::from_center_size(
                        pos2(tile_left + icon_size * 0.5, rect.center().y),
                        Vec2::splat(icon_size),
                    );
                    self.paint_tile_on(
                        &p,
                        tile_rect,
                        self.provider_icon(node.kind.provider()),
                        &node.label,
                    );

                    let text_left = tile_rect.right() + space::S2 * scale * 0.75;
                    let text_right = rcols.agent.1.max(text_left + 1.0);
                    let unlinked = !node.link.is_linked();
                    let name_ink = if is_selected {
                        color::BRONZE
                    } else if is_exited {
                        color::SECONDARY
                    } else {
                        color::PARCHMENT
                    };

                    let pid_str = node.pid.map(|pid| format!("· {pid}"));
                    let name_w_est = theme::job_width(
                        ui,
                        theme::sans_job(&node.label, font_size::BODY, name_ink, is_selected),
                    );
                    let pid_w_est = pid_str.as_deref().map_or(0.0, |s| {
                        theme::job_width(ui, theme::mono_job(s, font_size::CHIP, color::SECONDARY))
                            + 5.0
                    });
                    let unlinked_w_est = if unlinked {
                        theme::job_width(
                            ui,
                            theme::sans_job("Unlinked", font_size::CHIP, color::FAINT, false),
                        ) + 6.0
                    } else {
                        0.0
                    };
                    let inline_unlinked = unlinked
                        && (text_left + name_w_est + pid_w_est + unlinked_w_est <= text_right);
                    let stacked_unlinked = unlinked && !inline_unlinked;

                    let line1_rect = if stacked_unlinked {
                        Rect::from_min_max(
                            pos2(text_left, rect.top() + 2.0),
                            pos2(text_right, rect.center().y + 1.0),
                        )
                    } else {
                        Rect::from_min_max(
                            pos2(text_left, rect.top()),
                            pos2(text_right, rect.bottom() - 1.0),
                        )
                    };

                    let painted_name_w = theme::paint_job(
                        &p,
                        line1_rect,
                        theme::sans_job(&node.label, font_size::BODY, name_ink, is_selected),
                        Align::Min,
                        true,
                    );
                    let mut cursor_x = line1_rect.left() + painted_name_w + 5.0;
                    if let Some(pid_text) = &pid_str
                        && cursor_x + 18.0 < text_right
                    {
                        let pid_rect =
                            Rect::from_min_max(pos2(cursor_x, line1_rect.top()), line1_rect.max);
                        let pw = theme::paint_job(
                            &p,
                            pid_rect,
                            theme::mono_job(pid_text, font_size::CHIP, color::SECONDARY),
                            Align::Min,
                            true,
                        );
                        cursor_x += pw + 6.0;
                    }
                    if inline_unlinked && cursor_x + 20.0 < text_right {
                        let tag_rect =
                            Rect::from_min_max(pos2(cursor_x, line1_rect.top()), line1_rect.max);
                        theme::paint_job(
                            &p,
                            tag_rect,
                            theme::sans_job("Unlinked", font_size::CHIP, color::FAINT, false),
                            Align::Min,
                            true,
                        );
                    } else if stacked_unlinked {
                        let line2_rect = Rect::from_min_max(
                            pos2(text_left, rect.center().y),
                            pos2(text_right, rect.bottom() - 2.0),
                        );
                        theme::paint_job(
                            &p,
                            line2_rect,
                            theme::sans_job("Unlinked", font_size::CHIP, color::FAINT, false),
                            Align::Min,
                            true,
                        );
                    }

                    // Model cell.
                    let model_rect = Rect::from_min_max(
                        pos2(rcols.model.0, rect.top()),
                        pos2(rcols.model.1, rect.bottom() - 1.0),
                    );
                    let (model_text, model_color) = match node.model.as_deref() {
                        Some(m) => (m, color::SECONDARY),
                        None => ("—", color::FAINT),
                    };
                    theme::paint_job(
                        &p,
                        model_rect,
                        theme::mono_job(model_text, font_size::MONO_SMALL, model_color),
                        Align::Min,
                        true,
                    );

                    // State cell.
                    let state_rect = Rect::from_min_max(
                        pos2(rcols.state.0, rect.top()),
                        pos2(rcols.state.1, rect.bottom() - 1.0),
                    );
                    let state_painter = p.with_clip_rect(state_rect.intersect(ui.clip_rect()));
                    paint_status_chip(
                        &state_painter,
                        state_rect.left(),
                        rect.center().y,
                        node.state.label(),
                        run_state_tone(node.state),
                    );

                    // Age cell.
                    let age_rect = Rect::from_min_max(
                        pos2(rcols.age.0, rect.top()),
                        pos2(rcols.age.1, rect.bottom() - 1.0),
                    );
                    let age_text = agents::elapsed(node.age_secs(now));
                    theme::paint_job(
                        &p,
                        age_rect,
                        theme::mono_job(&age_text, font_size::MONO_SMALL, color::SECONDARY),
                        Align::Max,
                        true,
                    );

                    let resp = resp
                        .on_hover_cursor(CursorIcon::PointingHand)
                        .on_hover_text(agent_tooltip(node, now));
                    if resp.clicked() {
                        clicks.push(Click::SelectAgent(node.id.clone()));
                    }
                }
            });
    }

    // -----------------------------------------------------------------------
    // Middle Pane: Message Flow (Graph Canvas + Message Table)

    #[allow(clippy::too_many_arguments)]
    fn message_flow_body(
        &self,
        ui: &mut Ui,
        visible_rows: &[MapRow],
        opacity_by_id: &HashMap<AgentId, f32>,
        map_messages: &[(&AgentMessage, f32)],
        in_flight: usize,
        now: f64,
        scale: f32,
        clicks: &mut Vec<Click>,
    ) {
        let inner = ui.max_rect();
        let (graph_rect, table_rect) = split_vertical(inner, 0.58, 180.0 * scale, 130.0 * scale);

        pane_child(ui, "activity_flow_graph", graph_rect, |ui| {
            self.message_flow_graph(
                ui,
                graph_rect,
                visible_rows,
                opacity_by_id,
                map_messages,
                in_flight,
                now,
                scale,
                clicks,
            );
        });

        draw::rule_h(
            ui.painter(),
            table_rect.left(),
            table_rect.right(),
            table_rect.top(),
            color::RULE,
        );
        let table_inner = Rect::from_min_max(
            pos2(table_rect.left(), table_rect.top() + 1.0),
            table_rect.max,
        );
        pane_child(ui, "activity_flow_table", table_inner, |ui| {
            self.message_flow_table(ui, map_messages, now, scale, clicks);
        });
    }

    #[allow(clippy::too_many_arguments)]
    fn message_flow_graph(
        &self,
        ui: &mut Ui,
        graph_rect: Rect,
        visible_rows: &[MapRow],
        opacity_by_id: &HashMap<AgentId, f32>,
        map_messages: &[(&AgentMessage, f32)],
        in_flight: usize,
        now: f64,
        scale: f32,
        clicks: &mut Vec<Click>,
    ) {
        let p = ui.painter().clone();
        p.rect_filled(graph_rect, 0.0, color::WELL);

        // Top legend strip with three symbol-noun entries.
        let legend_h = (metric::PANE_HEADER * scale).min(graph_rect.height());
        let legend_rect = Rect::from_min_size(graph_rect.min, vec2(graph_rect.width(), legend_h));
        draw::rule_h(
            &p,
            legend_rect.left(),
            legend_rect.right(),
            legend_rect.bottom() - 1.0,
            color::RULE_FAINT,
        );
        paint_graph_legend(ui, &p, legend_rect, scale);

        let canvas_rect = Rect::from_min_max(
            pos2(graph_rect.left(), legend_rect.bottom()),
            graph_rect.max,
        );
        let activity = &self.shared.activity;
        if visible_rows.is_empty() {
            paint_centered_muted(ui, canvas_rect, "No Active Agents");
            return;
        }

        let layout_rows: Vec<(usize, usize)> = visible_rows
            .iter()
            .map(|r| (r.agent_idx, r.depth))
            .collect();
        let layout = compute_graph_layout(canvas_rect, activity, &layout_rows, scale);
        let selected_id = self.selected_agent.as_ref();

        // Collect spawn edges between visible map agents so coordination edges offset cleanly.
        let mut spawn_pairs: HashSet<(&AgentId, &AgentId)> = HashSet::new();
        for row in visible_rows {
            let node = &activity.agents[row.agent_idx];
            if let Some(parent_id) = &node.parent_id
                && let (Some(&from_rect), Some(&to_rect)) =
                    (layout.by_id.get(parent_id), layout.by_id.get(&node.id))
            {
                spawn_pairs.insert((parent_id, &node.id));
                let incident = selected_id.is_some_and(|s| s == parent_id || s == &node.id);
                let edge_color = if incident {
                    color::PARCHMENT
                } else {
                    color::RULE
                };
                let pair_opacity = opacity_by_id
                    .get(parent_id)
                    .copied()
                    .unwrap_or(1.0)
                    .min(row.opacity);
                let mut ep = p.clone();
                ep.multiply_opacity(pair_opacity);
                let (p0, p1) = edge_endpoints(from_rect, to_rect, 0.0);
                paint_directed_edge(&ep, p0, p1, edge_color, scale);
            }
        }

        // Draw unique coordination edges between visible map agents in `color::INFO`.
        let mut seen_coord: HashSet<(&AgentId, &AgentId)> = HashSet::new();
        for &(msg, pair_opacity) in map_messages {
            if !matches!(msg.kind, MessageKind::CoordinationFile { .. }) {
                continue;
            }
            if !seen_coord.insert((&msg.from, &msg.to)) {
                continue;
            }
            if let (Some(&from_rect), Some(&to_rect)) =
                (layout.by_id.get(&msg.from), layout.by_id.get(&msg.to))
            {
                let parallel = spawn_pairs.contains(&(&msg.from, &msg.to))
                    || spawn_pairs.contains(&(&msg.to, &msg.from));
                let offset = if parallel { space::S1 * scale } else { 0.0 };
                let mut ep = p.clone();
                ep.multiply_opacity(pair_opacity);
                let (p0, p1) = edge_endpoints(from_rect, to_rect, offset);
                paint_directed_edge(&ep, p0, p1, color::INFO, scale);
            }
        }

        // Draw moving packets along active visible edges.
        for &(msg, pair_opacity) in map_messages {
            let Some(progress) = packet_progress(msg.at, now) else {
                continue;
            };
            let (Some(&from_rect), Some(&to_rect)) =
                (layout.by_id.get(&msg.from), layout.by_id.get(&msg.to))
            else {
                continue;
            };
            let parallel = matches!(msg.kind, MessageKind::CoordinationFile { .. })
                && (spawn_pairs.contains(&(&msg.from, &msg.to))
                    || spawn_pairs.contains(&(&msg.to, &msg.from)));
            let offset = if parallel { space::S1 * scale } else { 0.0 };
            let (p0, p1) = edge_endpoints(from_rect, to_rect, offset);
            let pos = p0 + (p1 - p0) * progress;
            let tone_color = message_kind_tone(&msg.kind).color();

            let mut pp = p.clone();
            pp.multiply_opacity(pair_opacity);
            let plate = Rect::from_center_size(pos, Vec2::splat(15.0 * scale));
            pp.rect_filled(plate, 0.0, color::SURFACE);
            draw::box_outline(&pp, plate, tone_color);
            draw::diamond(&pp, pos, 5.5, tone_color, true);
        }

        if in_flight > 0 && !self.demo {
            ui.ctx().request_repaint();
        }

        // Draw interactive square Artisan node plates.
        for placed in &layout.nodes {
            let node = &activity.agents[placed.agent_idx];
            let is_selected = selected_id == Some(&node.id);
            let is_exited = node.state != AgentRunState::Running;
            let node_opacity = opacity_by_id.get(&node.id).copied().unwrap_or(1.0);
            let mut np = p.clone();
            np.multiply_opacity(node_opacity);

            let resp = ui.interact(
                placed.rect,
                ui.scope_id().with(("activity_graph_node", &node.id.0)),
                Sense::click(),
            );
            let a11y_label = format!("Graph node: {}", agent_row_a11y_label(node));
            resp.widget_info(|| {
                egui::WidgetInfo::selected(
                    egui::Role::Button,
                    true,
                    is_selected,
                    a11y_label.clone(),
                )
            });

            let fill = if is_selected {
                color::SELECTED
            } else if resp.hovered() {
                color::SURFACE_HOVER
            } else if is_exited {
                color::BACKGROUND_APP
            } else {
                color::SURFACE
            };
            let border = if is_selected {
                color::BRONZE
            } else if is_exited {
                color::RULE_FAINT
            } else {
                color::RULE
            };
            np.rect_filled(placed.rect, 0.0, fill);
            draw::box_outline(&np, placed.rect, border);

            let pad_x = space::S2 * scale;
            let pad_y = space::S1 * scale;
            let inner = Rect::from_min_max(
                pos2(placed.rect.left() + pad_x, placed.rect.top() + pad_y),
                pos2(
                    (placed.rect.right() - pad_x).max(placed.rect.left() + pad_x + 1.0),
                    (placed.rect.bottom() - pad_y).max(placed.rect.top() + pad_y + 1.0),
                ),
            );
            let mid_y = inner.center().y;
            let top_rect = Rect::from_min_max(inner.min, pos2(inner.right(), mid_y));
            let bot_rect = Rect::from_min_max(pos2(inner.left(), mid_y), inner.max);

            let state_color = run_state_tone(node.state).color();
            let diamond_center = pos2(top_rect.left() + 4.5, top_rect.center().y);
            draw::diamond(
                &np,
                diamond_center,
                3.5,
                state_color,
                node.state == AgentRunState::Running,
            );

            let label_rect = Rect::from_min_max(
                pos2(
                    (top_rect.left() + 12.0).min(top_rect.right()),
                    top_rect.top(),
                ),
                top_rect.max,
            );
            let name_ink = if is_selected {
                color::BRONZE
            } else if is_exited {
                color::SECONDARY
            } else {
                color::PARCHMENT
            };
            theme::paint_job(
                &np,
                label_rect,
                theme::sans_job(&node.label, font_size::BODY, name_ink, is_selected),
                Align::Min,
                true,
            );

            let sub_text = if is_exited {
                let state_word = node.state.label();
                match node.pid {
                    Some(pid) => format!("PID {pid} · {state_word}"),
                    None => state_word.to_owned(),
                }
            } else {
                match (node.pid, node.link.is_linked()) {
                    (Some(pid), true) => format!("PID {pid}"),
                    (Some(pid), false) => format!("PID {pid} · Unlinked"),
                    (None, true) => node.link.session_id().unwrap_or("Subagent").to_owned(),
                    (None, false) => "Unlinked".to_owned(),
                }
            };
            let sub_color = if is_exited || !node.link.is_linked() {
                color::FAINT
            } else {
                color::SECONDARY
            };
            theme::paint_job(
                &np,
                bot_rect,
                theme::mono_job(&sub_text, font_size::CHIP, sub_color),
                Align::Min,
                true,
            );

            let resp = resp
                .on_hover_cursor(CursorIcon::PointingHand)
                .on_hover_text(agent_tooltip(node, now));
            if resp.clicked() {
                clicks.push(Click::SelectAgent(node.id.clone()));
            }
        }
    }

    fn message_flow_table(
        &self,
        ui: &mut Ui,
        map_messages: &[(&AgentMessage, f32)],
        now: f64,
        scale: f32,
        clicks: &mut Vec<Click>,
    ) {
        ui.spacing_mut().item_spacing = vec2(0.0, 0.0);
        let width = ui.available_width().max(1.0);
        let kind_w = (status_chip_size(ui.painter(), "Watched File").x + space::S1 * scale)
            .ceil()
            .max(106.0 * scale);

        let (head, _) =
            ui.allocate_exact_size(vec2(width, metric::TABLE_HEADER * scale), Sense::hover());
        let cols = MsgColumns::compute(head, kind_w, scale);
        let p = ui.painter();
        draw::rule_h(
            p,
            head.left(),
            head.right(),
            head.bottom() - 1.0,
            color::RULE,
        );

        for (label, (left, right), align) in [
            ("Channel", cols.channel, Align::Min),
            ("Kind", cols.kind, Align::Min),
            ("Message", cols.message, Align::Min),
            ("When", cols.when, Align::Max),
        ] {
            let cell = Rect::from_min_max(pos2(left, head.top()), pos2(right, head.bottom() - 1.0));
            theme::paint_job(
                p,
                cell,
                theme::label_job(label, color::SECONDARY),
                align,
                true,
            );
        }

        let activity = &self.shared.activity;
        if map_messages.is_empty() {
            let empty_rect = ui.available_rect_before_wrap();
            paint_centered_muted(ui, empty_rect, "No Messages Yet");
            return;
        }

        let mut ordered: Vec<(&AgentMessage, f32)> = map_messages.to_vec();
        ordered.sort_by(|(a, _), (b, _)| b.at.total_cmp(&a.at).then_with(|| b.id.cmp(&a.id)));

        let row_h = ((metric::ROW + space::S2) * scale).floor();
        let selected_id = self.selected_agent.as_ref();

        ScrollArea::vertical()
            .id_salt("agents_activity_msgs_scroll")
            .auto_shrink([false, false])
            .show(ui, |ui| {
                ui.spacing_mut().item_spacing = vec2(0.0, 0.0);
                let w = ui.available_width().max(1.0);

                for (i, &(msg, pair_opacity)) in ordered.iter().enumerate() {
                    let from_name = short_agent_name(activity, &msg.from);
                    let to_name = short_agent_name(activity, &msg.to);
                    let channel = format!("{from_name} → {to_name}");
                    let row_a11y = format!("Message: {channel} · {}", msg.kind.label());

                    let (rect, resp) = ui.allocate_exact_size(vec2(w, row_h), Sense::click());
                    resp.widget_info(|| {
                        egui::WidgetInfo::labeled(egui::Role::Button, true, row_a11y.clone())
                    });

                    let rcols = MsgColumns::compute(rect, kind_w, scale);
                    let mut p = ui.painter().clone();
                    p.multiply_opacity(pair_opacity);
                    let related = selected_id.is_some_and(|s| s == &msg.from || s == &msg.to);
                    if resp.hovered() {
                        p.rect_filled(rect, 0.0, color::PLATE_HOVER);
                    } else if related {
                        p.rect_filled(rect, 0.0, color::SURFACE);
                    }
                    if i + 1 < ordered.len() {
                        draw::rule_h(
                            &p,
                            rect.left(),
                            rect.right(),
                            rect.bottom() - 1.0,
                            color::RULE_FAINT,
                        );
                    }

                    let chan_rect = Rect::from_min_max(
                        pos2(rcols.channel.0, rect.top()),
                        pos2(rcols.channel.1, rect.bottom() - 1.0),
                    );
                    theme::paint_job(
                        &p,
                        chan_rect,
                        theme::sans_job(&channel, font_size::MONO_SMALL, color::PARCHMENT, false),
                        Align::Min,
                        true,
                    );

                    let kind_rect = Rect::from_min_max(
                        pos2(rcols.kind.0, rect.top()),
                        pos2(rcols.kind.1, rect.bottom() - 1.0),
                    );
                    let kind_painter = p.with_clip_rect(kind_rect.intersect(ui.clip_rect()));
                    paint_status_chip(
                        &kind_painter,
                        kind_rect.left(),
                        rect.center().y,
                        msg.kind.label(),
                        message_kind_tone(&msg.kind),
                    );

                    let msg_rect = Rect::from_min_max(
                        pos2(rcols.message.0, rect.top()),
                        pos2(rcols.message.1, rect.bottom() - 1.0),
                    );
                    let summary = msg.text.replace('\n', " ");
                    theme::paint_job(
                        &p,
                        msg_rect,
                        theme::sans_job(&summary, font_size::MONO_SMALL, color::SECONDARY, false),
                        Align::Min,
                        true,
                    );

                    let when_rect = Rect::from_min_max(
                        pos2(rcols.when.0, rect.top()),
                        pos2(rcols.when.1, rect.bottom() - 1.0),
                    );
                    let when_text = agents::limits::ago((now - msg.at).max(0.0));
                    theme::paint_job(
                        &p,
                        when_rect,
                        theme::mono_job(&when_text, font_size::CHIP, color::FAINT),
                        Align::Max,
                        true,
                    );

                    let tooltip = match &msg.kind {
                        MessageKind::SpawnPrompt => format!("{channel}\n{}", msg.text),
                        MessageKind::CoordinationFile { path } => {
                            format!("{channel}\n{}\n{}", paths::tilde(path), msg.text)
                        }
                    };
                    let resp = resp
                        .on_hover_cursor(CursorIcon::PointingHand)
                        .on_hover_text(tooltip);
                    if resp.clicked() {
                        let target = if selected_id == Some(&msg.to) {
                            msg.from.clone()
                        } else {
                            msg.to.clone()
                        };
                        clicks.push(Click::SelectAgent(target));
                    }
                }
            });
    }

    // -----------------------------------------------------------------------
    // Right Pane: Live Feed

    fn live_feed_body(&self, ui: &mut Ui, selected: Option<&AgentNode>, scale: f32) {
        ui.spacing_mut().item_spacing = vec2(0.0, 0.0);
        let Some(node) = selected else {
            let empty_rect = ui.available_rect_before_wrap();
            paint_centered_muted(ui, empty_rect, "No Agent Selected");
            return;
        };

        let width = ui.available_width().max(1.0);
        self.live_feed_metadata(ui, width, node, scale);

        if !node.link.is_linked() && node.feed.is_empty() {
            let empty_rect = ui.available_rect_before_wrap();
            paint_centered_muted(ui, empty_rect, "Session Unlinked");
            return;
        }
        if node.feed.is_empty() {
            let empty_rect = ui.available_rect_before_wrap();
            paint_centered_muted(ui, empty_rect, "No Events Yet");
            return;
        }

        ScrollArea::vertical()
            .id_salt(("agents_activity_feed_scroll", &node.id.0))
            .auto_shrink([false, false])
            .show(ui, |ui| {
                ui.spacing_mut().item_spacing = vec2(0.0, 0.0);
                let w = ui.available_width().max(1.0);
                let total = node.feed.len();
                for (i, item) in node.feed.iter().enumerate() {
                    paint_feed_item(ui, w, node.started_at, item, i + 1 == total, scale);
                }
            });
    }

    fn live_feed_metadata(&self, ui: &mut Ui, width: f32, node: &AgentNode, scale: f32) {
        let pad = PAD * scale;
        let header_h = (ICON + space::S2) * scale;
        let field_h = metric::ROW * scale;
        let field_count = if node.tokens.is_some() { 4 } else { 3 };
        let block_h =
            (pad + header_h + space::S2 * scale + field_count as f32 * field_h + pad).ceil();

        let (block_rect, _) = ui.allocate_exact_size(vec2(width, block_h), Sense::hover());
        let p = ui.painter().clone();
        p.rect_filled(block_rect, 0.0, color::SURFACE);
        draw::rule_h(
            &p,
            block_rect.left(),
            block_rect.right(),
            block_rect.bottom() - 1.0,
            color::RULE_FAINT,
        );

        let inner_left = block_rect.left() + pad;
        let inner_right = (block_rect.right() - pad).max(inner_left + 1.0);
        let mut y = block_rect.top() + pad;

        // Artisan header row: provider icon tile, agent name + PID, run-state chip, link chip.
        let header_rect = Rect::from_min_max(pos2(inner_left, y), pos2(inner_right, y + header_h));
        let tile_size = ICON * scale;
        let tile_rect = Rect::from_center_size(
            pos2(header_rect.left() + tile_size * 0.5, header_rect.center().y),
            Vec2::splat(tile_size),
        );
        self.paint_tile(
            ui,
            tile_rect,
            self.provider_icon(node.kind.provider()),
            &node.label,
        );

        let link_label = if node.link.is_linked() {
            "Linked"
        } else {
            "Unlinked"
        };
        let link_tone = if node.link.is_linked() {
            StatusTone::Ok
        } else {
            StatusTone::Warn
        };
        let state_label = node.state.label();
        let state_tone = run_state_tone(node.state);

        let link_w = status_chip_size(&p, link_label).x;
        let state_w = status_chip_size(&p, state_label).x;
        let chip_gap = space::S2 * scale;
        let link_left = (header_rect.right() - link_w).max(tile_rect.right() + chip_gap);
        let state_left = (link_left - chip_gap - state_w).max(tile_rect.right() + chip_gap);

        let link_chip_rect =
            paint_status_chip(&p, link_left, header_rect.center().y, link_label, link_tone);
        ui.interact(
            link_chip_rect,
            ui.scope_id().with(("feed_link_chip", &node.id.0)),
            Sense::hover(),
        )
        .widget_info(|| egui::WidgetInfo::labeled(egui::Role::Label, true, link_label));

        let state_chip_rect = paint_status_chip(
            &p,
            state_left,
            header_rect.center().y,
            state_label,
            state_tone,
        );
        ui.interact(
            state_chip_rect,
            ui.scope_id().with(("feed_state_chip", &node.id.0)),
            Sense::hover(),
        )
        .widget_info(|| egui::WidgetInfo::labeled(egui::Role::Label, true, state_label));

        let title_left = tile_rect.right() + space::S2 * scale;
        let title_right = (state_left - chip_gap).max(title_left + 1.0);
        let title_rect = Rect::from_min_max(
            pos2(title_left, header_rect.top()),
            pos2(title_right, header_rect.bottom()),
        );
        let title_w = theme::paint_job(
            &p,
            title_rect,
            theme::sans_job(&node.label, font_size::TITLE, color::PARCHMENT, true),
            Align::Min,
            true,
        );
        if let Some(pid) = node.pid {
            let pid_left = title_rect.left() + title_w + space::S2 * scale;
            if pid_left + 24.0 < title_right {
                let pid_rect = Rect::from_min_max(pos2(pid_left, title_rect.top()), title_rect.max);
                theme::paint_job(
                    &p,
                    pid_rect,
                    theme::mono_job(&format!("· {pid}"), font_size::MONO_SMALL, color::SECONDARY),
                    Align::Min,
                    true,
                );
            }
        }

        y += header_h + space::S2 * scale;

        // Compact monospace metadata rows.
        let model_val = node.model.as_deref().unwrap_or("—").to_owned();
        let folder_val = node
            .cwd
            .as_deref()
            .map(paths::tilde)
            .unwrap_or_else(|| "—".to_owned());
        let session_val = node
            .link
            .path()
            .map(paths::tilde)
            .unwrap_or_else(|| "—".to_owned());

        let mut rows = vec![
            (
                "Model",
                model_val,
                if node.model.is_some() {
                    color::PARCHMENT
                } else {
                    color::FAINT
                },
            ),
            (
                "Folder",
                folder_val,
                if node.cwd.is_some() {
                    color::SECONDARY
                } else {
                    color::FAINT
                },
            ),
            (
                "Session",
                session_val,
                if node.link.is_linked() {
                    color::SECONDARY
                } else {
                    color::FAINT
                },
            ),
        ];
        if let Some(tok) = node.tokens {
            let tok_str = format!(
                "IN {} · OUT {} · TOTAL {}",
                agents::grouped(tok.input_tokens),
                agents::grouped(tok.output_tokens),
                agents::grouped(tok.total_tokens),
            );
            rows.push(("Tokens", tok_str, color::PARCHMENT));
        }

        let label_w = (72.0 * scale).min((inner_right - inner_left) * 0.30);
        for (label, value, val_color) in rows {
            let row_rect = Rect::from_min_max(pos2(inner_left, y), pos2(inner_right, y + field_h));
            let label_rect = Rect::from_min_size(row_rect.min, vec2(label_w, field_h));
            let val_rect = Rect::from_min_max(
                pos2(
                    (row_rect.left() + label_w + space::S2 * scale).min(inner_right),
                    y,
                ),
                row_rect.max,
            );
            theme::paint_job(
                &p,
                label_rect,
                theme::label_job(label, color::FAINT),
                Align::Min,
                true,
            );
            let painted_w = theme::paint_job(
                &p,
                val_rect,
                theme::mono_job(&value, font_size::MONO_SMALL, val_color),
                Align::Min,
                true,
            );
            if painted_w >= val_rect.width() - 1.0 && value != "—" {
                ui.interact(
                    val_rect,
                    ui.scope_id().with(("feed_meta", &node.id.0, label)),
                    Sense::hover(),
                )
                .on_hover_text(&value);
            }
            y += field_h;
        }
    }

    // -----------------------------------------------------------------------
    // Watched Coordination Files Modal

    pub(super) fn watched_files_dialog(&mut self, ctx: &egui::Context, clicks: &mut Vec<Click>) {
        let watched: Vec<PathBuf> = self.shared.activity.watched_files.clone();
        let modal = egui::Modal::new(egui::Id::unique("agents_watched_files"))
            .frame(widgets::modal_frame())
            .show(ctx, |ui| {
                let dialog_w = 480.0;
                ui.set_width(dialog_w);

                ui.horizontal(|ui| {
                    ui.label(
                        RichText::new("WATCHED COORDINATION FILES")
                            .font(FontId::new(font_size::LABEL, theme::ui_family()))
                            .extra_letter_spacing(metric::TRACKING)
                            .color(color::PARCHMENT),
                    );
                });

                ui.add_space(10.0);

                let row_h = metric::ROW + space::S2;
                let well_h = row_h * 4.0;
                let (well_rect, _) = ui.allocate_exact_size(vec2(dialog_w, well_h), Sense::hover());
                ui.painter().rect_filled(well_rect, 0.0, color::WELL);
                draw::box_outline(ui.painter(), well_rect, color::RULE);
                let well_inner = well_rect.shrink(1.0);

                pane_child(ui, "agents_watched_files_well", well_inner, |ui| {
                    if watched.is_empty() {
                        paint_centered_muted(ui, well_inner, "No Watched Files");
                    } else {
                        ScrollArea::vertical()
                            .id_salt("agents_watched_files_scroll")
                            .auto_shrink([false, false])
                            .show(ui, |ui| {
                                ui.spacing_mut().item_spacing = vec2(0.0, 0.0);
                                let w = ui.available_width().max(1.0);
                                for (i, path) in watched.iter().enumerate() {
                                    let display = paths::tilde(path);
                                    let (rect, _) =
                                        ui.allocate_exact_size(vec2(w, row_h), Sense::hover());
                                    let p = ui.painter().clone();
                                    draw::rule_h(
                                        &p,
                                        rect.left(),
                                        rect.right(),
                                        rect.bottom() - 1.0,
                                        color::RULE_FAINT,
                                    );

                                    let btn_w = 72.0;
                                    let pad_x = metric::PAD;
                                    let path_rect = Rect::from_min_max(
                                        pos2(rect.left() + pad_x, rect.top()),
                                        pos2(
                                            (rect.right() - pad_x - btn_w - space::S2)
                                                .max(rect.left() + pad_x + 1.0),
                                            rect.bottom() - 1.0,
                                        ),
                                    );
                                    let path_resp = ui.interact(
                                        path_rect,
                                        ui.scope_id().with(("watched_file_path", i)),
                                        Sense::hover(),
                                    );
                                    path_resp.widget_info(|| {
                                        egui::WidgetInfo::labeled(
                                            egui::Role::Label,
                                            true,
                                            display.clone(),
                                        )
                                    });
                                    theme::paint_job(
                                        &p,
                                        path_rect,
                                        theme::mono_job(
                                            &display,
                                            font_size::MONO_SMALL,
                                            color::PARCHMENT,
                                        ),
                                        Align::Min,
                                        true,
                                    );
                                    path_resp.on_hover_text(&display);

                                    let btn_rect = Rect::from_min_max(
                                        pos2(rect.right() - pad_x - btn_w, rect.top()),
                                        pos2(rect.right() - pad_x, rect.bottom() - 1.0),
                                    );
                                    let mut btn_ui = ui.new_child(
                                        UiBuilder::new()
                                            .id_salt(("watched_file_remove", i))
                                            .max_rect(btn_rect)
                                            .layout(Layout::right_to_left(Align::Center)),
                                    );
                                    if widgets::action_button(&mut btn_ui, "Remove", true, btn_w)
                                        .clicked()
                                    {
                                        clicks.push(Click::RemoveWatchedFile(path.clone()));
                                    }
                                }
                            });
                    }
                });

                ui.add_space(10.0);
                let (field_rect, _) = ui.allocate_exact_size(vec2(dialog_w, 26.0), Sense::hover());
                let id = ui.scope_id().with("watched-file-input");
                let resp = widgets::text_field(
                    ui,
                    field_rect,
                    id,
                    &mut self.watched_file_input,
                    "~/path/to/coordination-file.md",
                    true,
                    false,
                );
                ui.ctx().accesskit_node_builder(resp.id, |node| {
                    node.set_label("Watched file path");
                });

                ui.add_space(14.0);
                ui.horizontal(|ui| {
                    let can_add = !self.watched_file_input.trim().is_empty();
                    let add = primary_button(ui, "Add File", None, can_add);
                    if add.clicked()
                        || (resp.lost_focus()
                            && ui.input(|i| i.key_pressed(egui::Key::Enter))
                            && can_add)
                    {
                        clicks.push(Click::AddWatchedFile);
                    }
                    if widgets::action_button(ui, "Close", true, 82.0).clicked() {
                        clicks.push(Click::WatchedFiles(false));
                    }
                });
            });

        if modal.should_close() {
            clicks.push(Click::WatchedFiles(false));
        }
    }
}

fn paint_graph_legend(ui: &Ui, p: &egui::Painter, rect: Rect, scale: f32) {
    let clipped = p.with_clip_rect(rect.intersect(ui.clip_rect()));
    let mut x = rect.left() + metric::PAD * scale;
    let cy = rect.center().y;
    let line_w = 14.0 * scale;
    let gap_inner = space::S1 * scale + 1.0;
    let gap_item = space::S3 * scale;

    // 1. Spawn Edge
    draw::rule_h(&clipped, x, x + line_w, cy, color::RULE);
    x += line_w + gap_inner;
    let r1 = Rect::from_min_max(pos2(x, rect.top()), pos2(rect.right(), rect.bottom() - 1.0));
    let w1 = theme::paint_job(
        &clipped,
        r1,
        theme::sans_job("Spawn Edge", font_size::CHIP, color::SECONDARY, false),
        Align::Min,
        true,
    );
    x += w1 + gap_item;

    // 2. Watched File Edge
    if x + line_w < rect.right() {
        draw::rule_h(&clipped, x, x + line_w, cy, color::INFO);
        x += line_w + gap_inner;
        let r2 = Rect::from_min_max(pos2(x, rect.top()), pos2(rect.right(), rect.bottom() - 1.0));
        let w2 = theme::paint_job(
            &clipped,
            r2,
            theme::sans_job(
                "Watched File Edge",
                font_size::CHIP,
                color::SECONDARY,
                false,
            ),
            Align::Min,
            true,
        );
        x += w2 + gap_item;
    }

    // 3. Packet
    if x + 10.0 < rect.right() {
        draw::diamond(
            &clipped,
            pos2(x + 4.0, cy),
            4.0,
            StatusTone::Ok.color(),
            true,
        );
        x += 9.0 + gap_inner;
        let r3 = Rect::from_min_max(pos2(x, rect.top()), pos2(rect.right(), rect.bottom() - 1.0));
        theme::paint_job(
            &clipped,
            r3,
            theme::sans_job("Packet", font_size::CHIP, color::SECONDARY, false),
            Align::Min,
            true,
        );
    }
}

fn paint_feed_item(
    ui: &mut Ui,
    width: f32,
    started_at: f64,
    item: &FeedItem,
    last: bool,
    scale: f32,
) {
    let pad_x = PAD * scale;
    let pad_y = space::S2 * scale;
    let head_h = metric::ROW * scale;
    let body_w = (width - 2.0 * pad_x).max(1.0);

    let body_text = item.text.as_str();
    let (body_font, body_color) = match item.kind {
        FeedKind::ToolCall | FeedKind::ToolResult => (
            FontId::new(font_size::MONO_SMALL, theme::mono_family()),
            if item.is_error {
                color::ERROR
            } else {
                color::SECONDARY
            },
        ),
        FeedKind::Prompt | FeedKind::Reply => (
            FontId::new(font_size::BODY, theme::ui_family()),
            color::PARCHMENT,
        ),
    };

    let mut body_job = egui::text::LayoutJob::default();
    body_job.wrap.max_width = body_w;
    body_job.append(
        body_text,
        0.0,
        egui::TextFormat {
            font_id: body_font,
            color: body_color,
            ..Default::default()
        },
    );
    let galley = ui.painter().layout_job(body_job);
    let body_h = if body_text.is_empty() {
        0.0
    } else {
        galley.size().y.ceil()
    };
    let body_gap = if body_h > 0.0 { space::S1 * scale } else { 0.0 };
    let total_h = (pad_y + head_h + body_gap + body_h + pad_y).ceil();

    let (rect, resp) = ui.allocate_exact_size(vec2(width, total_h), Sense::hover());
    let first_line = item.text.lines().next().unwrap_or("");
    let a11y = match &item.tool {
        Some(tool) => format!("{} {tool}: {first_line}", item.kind.label()),
        None => format!("{}: {first_line}", item.kind.label()),
    };
    resp.widget_info(|| egui::WidgetInfo::labeled(egui::Role::Label, true, a11y.clone()));

    let p = ui.painter();
    let inner_left = rect.left() + pad_x;
    let inner_right = (rect.right() - pad_x).max(inner_left + 1.0);
    let head_rect = Rect::from_min_max(
        pos2(inner_left, rect.top() + pad_y),
        pos2(inner_right, rect.top() + pad_y + head_h),
    );

    let chip_rect = paint_status_chip(
        p,
        head_rect.left(),
        head_rect.center().y,
        item.kind.label(),
        feed_item_tone(item),
    );

    let elapsed_text = format!("+{}", agents::elapsed((item.at - started_at).max(0.0)));
    let elapsed_w = theme::paint_job(
        p,
        head_rect,
        theme::mono_job(&elapsed_text, font_size::MONO_SMALL, color::FAINT),
        Align::Max,
        false,
    );

    if let Some(tool) = &item.tool {
        let tool_left = chip_rect.right() + space::S2 * scale;
        let tool_right = (head_rect.right() - elapsed_w - space::S2 * scale).max(tool_left + 1.0);
        if tool_right > tool_left + 4.0 {
            let tool_rect = Rect::from_min_max(
                pos2(tool_left, head_rect.top()),
                pos2(tool_right, head_rect.bottom()),
            );
            theme::paint_job(
                p,
                tool_rect,
                theme::mono_job(tool, font_size::MONO_SMALL, color::PARCHMENT),
                Align::Min,
                true,
            );
        }
    }

    if body_h > 0.0 {
        let body_pos = pos2(inner_left.floor(), (head_rect.bottom() + body_gap).floor());
        let body_clip = Rect::from_min_max(body_pos, pos2(inner_right, rect.bottom() - 1.0));
        p.with_clip_rect(body_clip.intersect(ui.clip_rect()))
            .galley(body_pos, galley, Color32::PLACEHOLDER);
    }

    if !last {
        draw::rule_h(
            p,
            rect.left(),
            rect.right(),
            rect.bottom() - 1.0,
            color::RULE_FAINT,
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use astrolabe_engines::agents::{
        AgentKind, AgentRunState, DEMO_NOW_SECS, LinkState, demo::demo_activity_at,
    };
    use astrolabe_kit::ShellSpec;
    use egui::accesskit::Role;
    use egui::{Key as K, Modifiers};
    use egui_kittest::Harness;
    use egui_kittest::kittest::Queryable;

    use crate::agents_panel::AgentsPane;
    use crate::app::{AstrolabeApp, LaunchOptions, Panel};

    #[test]
    fn cubic_bezier_packet_interpolation_is_bounded_and_monotonic() {
        assert_eq!(eval_cubic_bezier(PACKET_EASING, 0.0), 0.0);
        assert_eq!(eval_cubic_bezier(PACKET_EASING, 1.0), 1.0);
        assert_eq!(eval_cubic_bezier(PACKET_EASING, -0.5), 0.0);
        assert_eq!(eval_cubic_bezier(PACKET_EASING, 1.5), 1.0);

        let samples: Vec<f32> = (0..=20)
            .map(|i| eval_cubic_bezier(PACKET_EASING, i as f32 / 20.0))
            .collect();
        for pair in samples.windows(2) {
            assert!(
                pair[1] >= pair[0],
                "easing curve must be monotonic: {samples:?}"
            );
        }
        let mid = eval_cubic_bezier(PACKET_EASING, 0.5);
        assert!(
            mid > 0.5 && mid < 1.0,
            "standard ease-out midpoint expected in (0.5, 1.0), got {mid}"
        );

        // Exact window semantics: [0.0, PACKET_DURATION).
        assert_eq!(packet_progress(100.0, 99.99), None);
        assert_eq!(packet_progress(100.0, 100.0), Some(0.0));
        assert_eq!(packet_progress(100.0, 100.15), Some(mid));
        assert_eq!(packet_progress(100.0, 100.0 + PACKET_DURATION), None);
        assert_eq!(packet_progress(100.0, 101.0), None);
        assert!(
            (EXIT_FADE_SECS - egui::style::ScrollAnimation::default().duration.max).abs() < 1e-6
        );
        assert!((EXIT_NOTICE_SECS - 5.0).abs() < 1e-6);
    }

    #[test]
    fn activity_three_pane_layout_non_overlapping_at_1440_and_2560() {
        for (w, h) in [(1440.0, 900.0), (2560.0, 1440.0)] {
            let full = Rect::from_min_size(pos2(0.0, 0.0), vec2(w, h));
            let shell = ShellSpec::default().compute(full);
            let (tree, flow, feed) = activity_pane_rects(shell.workspace, 1.0);

            assert_eq!(tree.left(), shell.workspace.left());
            assert_eq!(tree.right(), flow.left());
            assert_eq!(flow.right(), feed.left());
            assert_eq!(feed.right(), shell.workspace.right());
            assert_eq!(tree.height(), shell.workspace.height());
            assert_eq!(flow.height(), shell.workspace.height());
            assert_eq!(feed.height(), shell.workspace.height());
            assert!(
                tree.width() >= 320.0,
                "{w}x{h}: tree width {}",
                tree.width()
            );
            assert!(
                flow.width() >= 300.0,
                "{w}x{h}: flow width {}",
                flow.width()
            );
            assert!(
                feed.width() >= 320.0,
                "{w}x{h}: feed width {}",
                feed.width()
            );
        }
    }

    fn synthetic_node(id: &str, parent_id: Option<&str>, started_at: f64) -> AgentNode {
        AgentNode {
            id: AgentId::new(id),
            pid: None,
            parent_id: parent_id.map(AgentId::new),
            kind: AgentKind::Claude,
            label: id.to_owned(),
            model: None,
            state: AgentRunState::Running,
            started_at,
            ended_at: None,
            cwd: None,
            link: LinkState::Unlinked,
            tokens: None,
            feed: Vec::new(),
        }
    }

    #[test]
    fn graph_layout_places_all_nodes_inside_canvas_without_overlap() {
        let cases = vec![
            ("demo", demo_activity_at(DEMO_NOW_SECS)),
            (
                "single-root",
                ActivitySnapshot {
                    agents: vec![synthetic_node("r0", None, 10.0)],
                    messages: vec![],
                    watched_files: vec![],
                },
            ),
            (
                "deep-chain",
                ActivitySnapshot {
                    agents: vec![
                        synthetic_node("d0", None, 1.0),
                        synthetic_node("d1", Some("d0"), 2.0),
                        synthetic_node("d2", Some("d1"), 3.0),
                        synthetic_node("d3", Some("d2"), 4.0),
                    ],
                    messages: vec![],
                    watched_files: vec![],
                },
            ),
            (
                "wide-fanout",
                ActivitySnapshot {
                    agents: vec![
                        synthetic_node("root", None, 1.0),
                        synthetic_node("c1", Some("root"), 2.0),
                        synthetic_node("c2", Some("root"), 3.0),
                        synthetic_node("c3", Some("root"), 4.0),
                        synthetic_node("c4", Some("root"), 5.0),
                        synthetic_node("c5", Some("root"), 6.0),
                        synthetic_node("c6", Some("root"), 7.0),
                    ],
                    messages: vec![],
                    watched_files: vec![],
                },
            ),
        ];

        let canvases = [
            Rect::from_min_size(pos2(0.0, 0.0), vec2(360.0, 320.0)),
            Rect::from_min_size(pos2(20.0, 40.0), vec2(700.0, 600.0)),
            Rect::from_min_size(pos2(0.0, 0.0), vec2(260.0, 180.0)),
        ];

        for (name, snap) in &cases {
            let rows = snap.tree_rows();
            for &canvas in &canvases {
                let layout = compute_graph_layout(canvas, snap, &rows, 1.0);
                assert_eq!(
                    layout.nodes.len(),
                    snap.agents.len(),
                    "{name}: node count mismatch"
                );
                for (i, a) in layout.nodes.iter().enumerate() {
                    assert!(
                        canvas.contains_rect(a.rect),
                        "{name} in {canvas:?}: node {i} rect {:?} escapes canvas",
                        a.rect
                    );
                    assert!(a.rect.width() > 0.0 && a.rect.height() > 0.0);
                    for (j, b) in layout.nodes.iter().enumerate().skip(i + 1) {
                        assert!(
                            !a.rect.intersects(b.rect),
                            "{name} in {canvas:?}: node {i} {:?} overlaps node {j} {:?}",
                            a.rect,
                            b.rect
                        );
                    }
                    // Deeper columns must sit strictly to the right of shallower columns.
                    for b in &layout.nodes {
                        if b.depth > a.depth {
                            assert!(
                                a.rect.right() < b.rect.left(),
                                "{name} in {canvas:?}: depth {} ({:?}) does not precede depth {} ({:?})",
                                a.depth,
                                a.rect,
                                b.depth,
                                b.rect
                            );
                        }
                    }
                }
            }
        }
    }

    #[test]
    fn activity_view_navigation_selection_and_watched_files_modal() {
        for (w, h_px) in [(1440.0, 900.0), (2560.0, 1440.0)] {
            let mut h = Harness::builder()
                .with_size(vec2(w, h_px))
                .with_pixels_per_point(1.0)
                .build_eframe(|cc| AstrolabeApp::new(cc, LaunchOptions::demo(Panel::Agents)));
            h.run_steps(3);

            // Default Agents pane remains Limits.
            assert_eq!(h.state().agents.focused_pane, AgentsPane::Limits);

            // Switch to Activity via ⌘4.
            h.key_press_modifiers(Modifiers::COMMAND, K::Num4);
            h.run_steps(3);
            assert_eq!(h.state().agents.focused_pane, AgentsPane::Activity);

            // Verify all three pane headers sit side-by-side without overlap.
            let tree_head = h.get_by_label("Spawn Tree").rect();
            let flow_head = h.get_by_label("Message Flow").rect();
            let feed_head = h.get_by_label("Live Feed").rect();
            assert!(
                tree_head.max.x <= flow_head.min.x + 1.0,
                "{w}x{h_px}: tree overlaps flow"
            );
            assert!(
                flow_head.max.x <= feed_head.min.x + 1.0,
                "{w}x{h_px}: flow overlaps feed"
            );

            // By default the live map shows only the 3 Running demo agents; historical finished agents are hidden.
            assert!(!h.state().agents.show_finished);
            assert_eq!(
                h.state().agents.selected_agent,
                Some(AgentId::new("pid:4100:1763140200"))
            );
            let live_labels = [
                "Claude 4100: Running",
                "Gemini 4188: Running",
                "Claude 4302: Running",
            ];
            let finished_labels = ["Claude Subagent: Finished", "Codex 4215: Died"];
            for hidden in finished_labels {
                assert!(
                    h.query_by_label(hidden).is_none(),
                    "{w}x{h_px}: historical finished agent {hidden} must be hidden on default live map"
                );
                assert!(
                    h.query_by_label(&format!("Graph node: {hidden}")).is_none(),
                    "{w}x{h_px}: historical finished graph node {hidden} must be hidden on default live map"
                );
            }

            // ArrowDown on the live map steps across visible running agents only; ArrowUp steps back.
            h.key_press(K::ArrowDown);
            h.run_steps(2);
            assert_eq!(
                h.state().agents.selected_agent,
                Some(AgentId::new("pid:4188:1763140410"))
            );

            h.key_press(K::ArrowUp);
            h.run_steps(2);
            assert_eq!(
                h.state().agents.selected_agent,
                Some(AgentId::new("pid:4100:1763140200"))
            );

            // Toggle "Show Finished" ON to restore all 5 session agents in memory without overlap.
            h.get_by_label("Show Finished").click();
            h.run_steps(2);
            assert!(h.state().agents.show_finished);

            let tree_labels = [
                "Claude 4100: Running",
                "Claude Subagent: Finished",
                "Gemini 4188: Running",
                "Codex 4215: Died",
                "Claude 4302: Running",
            ];
            let mut prev_bottom = tree_head.max.y;
            for label in tree_labels {
                let r = h.get_by_label(label).rect();
                assert!(
                    r.min.y >= prev_bottom - 1.0,
                    "{w}x{h_px}: tree row overlap on {label}"
                );
                assert!(
                    r.min.x >= tree_head.min.x - 1.0 && r.max.x <= tree_head.max.x + 1.0,
                    "{w}x{h_px}: {label} escapes tree pane"
                );
                prev_bottom = r.max.y;
            }

            // All 5 graph nodes sit inside Message Flow without pairwise overlap.
            let graph_rects: Vec<Rect> = tree_labels
                .iter()
                .map(|label| h.get_by_label(&format!("Graph node: {label}")).rect())
                .collect();
            for (i, r) in graph_rects.iter().enumerate() {
                assert!(
                    r.min.x >= flow_head.min.x - 1.0 && r.max.x <= flow_head.max.x + 1.0,
                    "{w}x{h_px}: graph node {i} escapes flow pane"
                );
                for (j, other) in graph_rects.iter().enumerate().skip(i + 1) {
                    assert!(
                        !r.intersects(*other),
                        "{w}x{h_px}: graph node {i} overlaps {j}"
                    );
                }
            }

            // Toggle "Show Finished" OFF to return to the live map.
            h.get_by_label("Show Finished").click();
            h.run_steps(2);
            assert!(!h.state().agents.show_finished);
            for visible in live_labels {
                h.get_by_label(visible);
            }
            for hidden in finished_labels {
                assert!(h.query_by_label(hidden).is_none());
            }

            // Clicking a graph node selects that agent.
            h.get_by_label("Graph node: Gemini 4188: Running").click();
            h.run_steps(2);
            assert_eq!(
                h.state().agents.selected_agent,
                Some(AgentId::new("pid:4188:1763140410"))
            );

            // Clicking a message row selects its receiver (Root 1 for Gemini -> Claude).
            h.get_by_label("Message: Gemini → Claude · Watched File")
                .click();
            h.run_steps(2);
            assert_eq!(
                h.state().agents.selected_agent,
                Some(AgentId::new("pid:4100:1763140200"))
            );

            // Clicking the unlinked root updates Live Feed to show Session Unlinked.
            h.get_by_label("Claude 4302: Running").click();
            h.run_steps(2);
            assert_eq!(
                h.state().agents.selected_agent,
                Some(AgentId::new("pid:4302:1763140575"))
            );
            h.get_by_label("Session Unlinked");

            // Clicking Watched Files opens the modal, supports add/remove in demo mode, and closes cleanly.
            h.get_by_label("Watched Files").click();
            h.run_steps(3);
            assert!(h.state().agents.watched_files_open);
            h.get_by_label("/demo/workspaces/sextant-core/scratch/STATUS.md");

            h.state_mut().agents.watched_file_input =
                "/demo/workspaces/sextant-core/scratch/BOARD.md".into();
            h.run_steps(1);
            h.get_by_role_and_label(Role::Button, "Add File").click();
            h.run_steps(2);
            assert_eq!(h.state().agents.shared.activity.watched_files.len(), 2);
            assert!(h.state().agents.watched_file_input.is_empty());

            h.query_all_by_role_and_label(Role::Button, "Remove")
                .nth(1)
                .expect("second remove button")
                .click();
            h.run_steps(2);
            assert_eq!(h.state().agents.shared.activity.watched_files.len(), 1);

            h.get_by_role_and_label(Role::Button, "Close").click();
            h.run_steps(2);
            assert!(!h.state().agents.watched_files_open);

            // ⌘1 switches cleanly back to the 3-pane Limits view; sidebar Activity switches back to Activity.
            h.key_press_modifiers(Modifiers::COMMAND, K::Num1);
            h.run_steps(2);
            assert_eq!(h.state().agents.focused_pane, AgentsPane::Limits);

            h.get_by_label("Activity").click();
            h.run_steps(2);
            assert_eq!(h.state().agents.focused_pane, AgentsPane::Activity);
        }
    }

    #[test]
    fn live_smoke_activity_panel_renders_preexisting_running_agents() {
        use std::sync::Arc;
        use std::time::{Duration, Instant};

        use astrolabe_engines::agents::activity::process::{classify_command, snapshot_once};
        use astrolabe_engines::agents::activity::{ActivityEnv, ActivityTracker};
        use astrolabe_engines::agents::{Engine, Shared, paths};

        let home = paths::home();
        let probe_dir = paths::probe_dir();
        let signin_dir = paths::signin_dir();
        let pre_launch_agents = snapshot_once()
            .into_iter()
            .filter(|obs| {
                classify_command(
                    obs.exe.as_deref(),
                    &obs.args,
                    obs.cwd.as_deref(),
                    &probe_dir,
                    &signin_dir,
                )
                .is_some()
            })
            .count();

        if pre_launch_agents == 0 {
            eprintln!(
                "live_smoke_activity_panel_renders_preexisting_running_agents: skipped (no local coding agents running)"
            );
            return;
        }

        let engine = Engine::fixed(Shared::default());
        let shared = engine.shared.clone();
        let mut env = ActivityEnv::real(&home, &probe_dir);
        env.settings_file = None;
        let _tracker = ActivityTracker::start(env, shared, Arc::new(|| {}));

        let ctx = egui::Context::default();
        astrolabe_kit::install(&ctx);
        let mut panel = AgentsPanel::with_engine(&ctx, engine, false, None);
        panel.apply(vec![Click::FocusPane(AgentsPane::Activity)]);

        let deadline = Instant::now() + Duration::from_secs(5);
        while panel.shared.activity.agents.is_empty() && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(25));
            panel.tick(&ctx);
        }

        assert!(
            !panel.shared.activity.agents.is_empty(),
            "expected pre-existing live agents ({pre_launch_agents} observed) to reach AgentsPanel view model"
        );
        assert!(!panel.shared.activity.tree_rows().is_empty());

        let mut out = ctx.run_ui(egui::RawInput::default(), |ui| {
            let mut clicks = Vec::new();
            let rect = Rect::from_min_size(pos2(0.0, 0.0), vec2(1280.0, 800.0));
            panel.show_workspace(ui, rect, &mut clicks);
        });
        out.textures_delta.clear();
        assert!(
            panel.selected_agent.is_some(),
            "Activity workspace must auto-select the first live agent row"
        );
    }
}
