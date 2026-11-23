//! Accounts pane: per-provider sign-in state, last check timestamp, and
//! square CLI sign-in buttons across all 13 non-Ollama providers.

use astrolabe_engines::agents::{self, AccountRow, AccountState};
use astrolabe_kit::{StatusTone, color, draw, font_size, metric, paint_status_chip, theme};
use egui::{Align, CursorIcon, Rect, ScrollArea, Sense, Ui, Vec2, pos2, vec2};

use super::{AgentsPanel, Click, ICON, PAD, table_row};

const ACCOUNT_ROW_H: f32 = 32.0;
const SIGN_IN_BTN_H: f32 = 22.0;
const COL_STATE: f32 = 0.38;
const COL_CHECKED: f32 = 0.655;
const COL_ACTION: f32 = 0.85;
const COL_GAP: f32 = 6.0;
const ICON_GAP: f32 = 8.0;

fn state_tone(state: AccountState) -> StatusTone {
    match state {
        AccountState::SignedIn => StatusTone::Ok,
        AccountState::SignInNeeded => StatusTone::Warn,
        AccountState::NotInstalled => StatusTone::Neutral,
        AccountState::Unknown => StatusTone::Info,
    }
}

impl AgentsPanel {
    pub(super) fn accounts_body(&self, ui: &mut Ui, t: f64, clicks: &mut Vec<Click>) {
        ui.spacing_mut().item_spacing = vec2(0.0, 0.0);
        let width = ui.available_width().max(1.0);

        // Sticky booktabs column header.
        let (head, _) = ui.allocate_exact_size(vec2(width, metric::TABLE_HEADER), Sense::hover());
        let p = ui.painter();
        draw::rule_h(p, head.left(), head.right(), head.bottom() - 1.0, color::RULE);

        let prov_head = Rect::from_min_max(
            pos2(head.left() + PAD, head.top()),
            pos2((head.left() + width * COL_STATE - COL_GAP).max(head.left() + PAD + 1.0), head.bottom() - 1.0),
        );
        let state_head = Rect::from_min_max(
            pos2(head.left() + width * COL_STATE, head.top()),
            pos2((head.left() + width * COL_CHECKED - COL_GAP).max(head.left() + width * COL_STATE + 1.0), head.bottom() - 1.0),
        );
        let checked_head = Rect::from_min_max(
            pos2(head.left() + width * COL_CHECKED, head.top()),
            pos2((head.left() + width * COL_ACTION - COL_GAP).max(head.left() + width * COL_CHECKED + 1.0), head.bottom() - 1.0),
        );
        let action_head = Rect::from_min_max(
            pos2(head.left() + width * COL_ACTION, head.top()),
            pos2((head.right() - PAD).max(head.left() + width * COL_ACTION + 1.0), head.bottom() - 1.0),
        );

        theme::paint_job(p, prov_head, theme::label_job("Provider", color::SECONDARY), Align::Min, true);
        theme::paint_job(p, state_head, theme::label_job("State", color::SECONDARY), Align::Min, true);
        theme::paint_job(p, checked_head, theme::label_job("Checked", color::SECONDARY), Align::Min, true);
        theme::paint_job(p, action_head, theme::label_job("Action", color::SECONDARY), Align::Max, true);

        // Scrollable provider account rows (all 13 fit without scrolling at 1440x900).
        ScrollArea::vertical().id_salt("agents_accounts_scroll").auto_shrink([false, false]).show(ui, |ui| {
            ui.spacing_mut().item_spacing = vec2(0.0, 0.0);
            let w = ui.available_width().max(1.0);
            let rows = self.shared.account_rows();
            for (i, row) in rows.iter().enumerate() {
                self.account_row(ui, w, row, i + 1 == rows.len(), t, clicks);
            }
        });
    }

    fn account_row(&self, ui: &mut Ui, width: f32, row: &AccountRow, last: bool, t: f64, clicks: &mut Vec<Click>) {
        let row_label = format!("{} account: {}", row.provider.name(), row.state.label());
        let (rect, _) = table_row(ui, width, ACCOUNT_ROW_H, last, &row_label);

        let state_left = rect.left() + width * COL_STATE;
        let checked_left = rect.left() + width * COL_CHECKED;
        let action_left = rect.left() + width * COL_ACTION;

        // Provider icon tile + name.
        let tile_rect = Rect::from_center_size(pos2(rect.left() + PAD + ICON * 0.5, rect.center().y), Vec2::splat(ICON));
        self.paint_tile(ui, tile_rect, self.provider_icon(row.provider), row.provider.name());
        let name_left = tile_rect.right() + ICON_GAP;
        let name_right = (state_left - COL_GAP).max(name_left + 1.0);
        let name_rect = Rect::from_min_max(pos2(name_left, rect.top()), pos2(name_right, rect.bottom() - 1.0));
        theme::paint_job(
            ui.painter(),
            name_rect,
            theme::sans_job(row.provider.name(), font_size::BODY, color::PARCHMENT, true),
            Align::Min,
            true,
        );

        // Sign-in state chip.
        let state_rect = Rect::from_min_max(
            pos2(state_left, rect.top()),
            pos2((checked_left - COL_GAP).max(state_left + 1.0), rect.bottom() - 1.0),
        );
        let state_painter = ui.painter().with_clip_rect(state_rect.intersect(ui.clip_rect()));
        paint_status_chip(&state_painter, state_rect.left(), rect.center().y, row.state.label(), state_tone(row.state));

        // Square Sign In button geometry (computed first so Checked uses all space left of the button).
        let enabled = row.cli_path.is_some();
        let text_w = theme::job_width(ui, theme::label_job("Sign In", color::PARCHMENT));
        let btn_w = (text_w + 14.0).ceil();
        let btn_right = (rect.right() - PAD).floor();
        let btn_left = (btn_right - btn_w).max(action_left).floor();
        let btn_top = (rect.center().y - SIGN_IN_BTN_H * 0.5).floor();
        let btn_rect =
            Rect::from_min_max(pos2(btn_left, btn_top), pos2(btn_right.max(btn_left + 1.0), btn_top + SIGN_IN_BTN_H));

        // Relative timestamp of last check.
        let checked_rect = Rect::from_min_max(
            pos2(checked_left, rect.top()),
            pos2((btn_left - COL_GAP).max(checked_left + 1.0), rect.bottom() - 1.0),
        );
        let (checked_text, checked_color) = match row.checked_at {
            Some(at) => (agents::limits::ago(t - at), color::SECONDARY),
            None => ("—".to_owned(), color::FAINT),
        };
        theme::paint_job(
            ui.painter(),
            checked_rect,
            theme::mono_job(&checked_text, font_size::MONO_SMALL, checked_color),
            Align::Min,
            true,
        );

        let sense = if enabled { Sense::click() } else { Sense::hover() };
        let resp = ui.interact(btn_rect, ui.scope_id().with(("account_sign_in", row.provider)), sense);
        let btn_label = format!("Sign In {}", row.provider.name());
        resp.widget_info(|| egui::WidgetInfo::labeled(egui::Role::Button, enabled, btn_label.clone()));

        let hovered = enabled && resp.hovered();
        let held = enabled && resp.is_pointer_button_down_on();
        let focused = enabled && resp.has_focus();

        let (fill, outline, ink) = if !enabled {
            (None, color::RULE_FAINT, color::FAINT)
        } else if held && hovered {
            (Some(color::PARCHMENT), color::PARCHMENT, color::DEEP)
        } else if hovered {
            (Some(color::PLATE_HOVER), if focused { color::BRONZE } else { color::RULE }, color::PARCHMENT)
        } else {
            (None, if focused { color::BRONZE } else { color::RULE }, color::PARCHMENT)
        };

        let p = ui.painter();
        if let Some(bg) = fill {
            p.rect_filled(btn_rect, 0.0, bg);
        }
        draw::box_outline(p, btn_rect, outline);
        theme::paint_job(p, btn_rect, theme::label_job("Sign In", ink), Align::Center, false);

        let hover_text = if enabled {
            row.login.map(|spec| spec.display).unwrap_or("Sign In")
        } else if row.login.is_none() {
            "API key in Settings"
        } else {
            "CLI not installed"
        };
        let resp = if enabled {
            resp.on_hover_cursor(CursorIcon::PointingHand).on_hover_text(hover_text)
        } else {
            resp.on_hover_text(hover_text)
        };

        if enabled && resp.clicked() {
            clicks.push(Click::SignIn(row.provider));
        }
    }
}
