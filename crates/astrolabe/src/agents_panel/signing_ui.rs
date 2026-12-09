//! Bundle Signing one-time ad-hoc popup and Settings integration.

use std::sync::Arc;
use std::sync::mpsc::{Receiver, Sender, channel};

use astrolabe_engines::agents::{
    paths,
    signing::{
        MacSigningBackend, MemorySigningBackend, SignatureStatus, SigningBackend, SigningConfig,
        SigningIdentity, SigningSnapshot,
    },
};
use astrolabe_kit::sternbild_tokens::space;
use astrolabe_kit::{
    StatusTone, color, draw, font_size, metric, pane_child, primary_button, status_chip, theme,
};
use egui::{
    Align, CursorIcon, FontId, Id, Pos2, Rect, RichText, ScrollArea, Sense, Ui, ViewportCommand,
    pos2, vec2,
};

use super::{AgentsPanel, Click};
use crate::widgets;

pub(crate) struct SigningController {
    pub(crate) backend: Arc<dyn SigningBackend>,
    pub(crate) snapshot: Option<SigningSnapshot>,
    pub(crate) open: bool,
    pub(crate) selected_fingerprint: Option<String>,
    pub(crate) signed_relaunch_ready: bool,
    pub(crate) status_error: Option<String>,
    pub(crate) pending_viewport_close: bool,
    probe_tx: Sender<(SigningSnapshot, bool)>,
    probe_rx: Receiver<(SigningSnapshot, bool)>,
}

impl SigningController {
    pub(crate) fn live(ctx: &egui::Context) -> Self {
        let backend: Arc<dyn SigningBackend> = Arc::new(MacSigningBackend::default());
        let (probe_tx, probe_rx) = channel();
        let worker_backend = backend.clone();
        let worker_tx = probe_tx.clone();
        let repaint = ctx.clone();
        std::thread::Builder::new()
            .name("bundle-signing-probe".into())
            .spawn(move || {
                let snap = worker_backend.probe();
                let _ = worker_tx.send((snap, true));
                repaint.request_repaint();
            })
            .expect("bundle-signing-probe thread");
        Self {
            backend,
            snapshot: None,
            open: false,
            selected_fingerprint: None,
            signed_relaunch_ready: false,
            status_error: None,
            pending_viewport_close: false,
            probe_tx,
            probe_rx,
        }
    }

    pub(crate) fn demo() -> Self {
        Self::with_backend_sync(Arc::new(MemorySigningBackend::demo()))
    }

    pub(crate) fn with_backend_sync(backend: Arc<dyn SigningBackend>) -> Self {
        let (probe_tx, probe_rx) = channel();
        let mut ctrl = Self {
            backend,
            snapshot: None,
            open: false,
            selected_fingerprint: None,
            signed_relaunch_ready: false,
            status_error: None,
            pending_viewport_close: false,
            probe_tx,
            probe_rx,
        };
        let snap = ctrl.backend.probe();
        ctrl.ingest_snapshot(snap, true);
        ctrl
    }

    pub(crate) fn poll(&mut self, ctx: &egui::Context, demo: bool) {
        while let Ok((snap, is_startup)) = self.probe_rx.try_recv() {
            self.ingest_snapshot(snap, is_startup);
        }
        if self.pending_viewport_close {
            self.pending_viewport_close = false;
            if !demo {
                ctx.send_viewport_cmd(ViewportCommand::Close);
            }
        }
    }

    pub(crate) fn refresh_now(&mut self, demo: bool) {
        self.status_error = None;
        if demo {
            let snap = self.backend.probe();
            self.ingest_snapshot(snap, false);
        } else {
            let backend = self.backend.clone();
            let tx = self.probe_tx.clone();
            std::thread::spawn(move || {
                let snap = backend.probe();
                let _ = tx.send((snap, false));
            });
        }
    }

    fn ingest_snapshot(&mut self, mut snap: SigningSnapshot, is_startup: bool) {
        let keep_current = self
            .selected_fingerprint
            .as_deref()
            .is_some_and(|fp| snap.identities.iter().any(|i| i.fingerprint == fp));
        if !keep_current {
            let from_saved = snap.config.identity.as_deref().and_then(|saved| {
                snap.identities
                    .iter()
                    .find(|i| i.fingerprint.eq_ignore_ascii_case(saved) || i.name == saved)
                    .map(|i| i.fingerprint.clone())
            });
            self.selected_fingerprint =
                from_saved.or_else(|| snap.identities.first().map(|i| i.fingerprint.clone()));
        }

        if is_startup && snap.signature.is_adhoc() && !snap.config.adhoc_prompt_shown {
            self.open = true;
            snap.config.adhoc_prompt_shown = true;
            let _ = self.backend.save_config(&snap.config);
        }
        self.snapshot = Some(snap);
    }

    pub(crate) fn mark_prompt_dismissed(&mut self) {
        if let Some(snap) = &mut self.snapshot
            && !snap.config.adhoc_prompt_shown
        {
            snap.config.adhoc_prompt_shown = true;
            let _ = self.backend.save_config(&snap.config);
        }
    }

    pub(crate) fn selected_identity(&self) -> Option<SigningIdentity> {
        let snap = self.snapshot.as_ref()?;
        let fp = self.selected_fingerprint.as_deref()?;
        snap.identities
            .iter()
            .find(|i| i.fingerprint == fp)
            .cloned()
    }

    pub(crate) fn sign_selected(&mut self) {
        let Some(bundle) = self.snapshot.as_ref().and_then(|s| s.bundle_path.clone()) else {
            self.status_error =
                Some("Astrolabe is not running from an installed .app bundle".into());
            return;
        };
        let Some(identity) = self.selected_identity() else {
            self.status_error = Some("Select a code-signing identity first".into());
            return;
        };

        match self.backend.resign_bundle(&bundle, &identity) {
            Ok(()) => {
                let next_cfg = SigningConfig {
                    identity: Some(identity.fingerprint.clone()),
                    identity_name: Some(identity.name.clone()),
                    adhoc_prompt_shown: true,
                };
                if let Err(err) = self.backend.save_config(&next_cfg) {
                    self.status_error = Some(format!(
                        "Signed bundle, but could not save signing.toml: {err}"
                    ));
                    self.signed_relaunch_ready = false;
                    return;
                }
                if let Some(snap) = &mut self.snapshot {
                    snap.signature = SignatureStatus::Identity {
                        authority: identity.name.clone(),
                    };
                    snap.config = next_cfg;
                }
                self.status_error = None;
                self.signed_relaunch_ready = true;
            }
            Err(err) => {
                self.status_error = Some(err);
                self.signed_relaunch_ready = false;
            }
        }
    }

    pub(crate) fn relaunch(&mut self) {
        let Some(bundle) = self.snapshot.as_ref().and_then(|s| s.bundle_path.clone()) else {
            self.status_error = Some("Astrolabe bundle path is unavailable for relaunch".into());
            return;
        };
        match self.backend.relaunch_bundle(&bundle) {
            Ok(()) => {
                self.status_error = None;
                self.open = false;
                self.pending_viewport_close = true;
            }
            Err(err) => {
                self.status_error = Some(err);
            }
        }
    }

    pub(crate) fn chip_spec(&self) -> (&'static str, StatusTone) {
        match self.snapshot.as_ref().map(|s| &s.signature) {
            Some(SignatureStatus::AdHoc) => ("Ad-Hoc Signed", StatusTone::Warn),
            Some(SignatureStatus::Identity { .. }) => ("Identity Signed", StatusTone::Ok),
            Some(SignatureStatus::Unbundled) => ("Unbundled", StatusTone::Neutral),
            Some(SignatureStatus::Unknown(_)) => ("Signature Unknown", StatusTone::Info),
            None => ("Checking Signature", StatusTone::Neutral),
        }
    }

    pub(crate) fn settings_summary(&self) -> String {
        let Some(snap) = &self.snapshot else {
            return "Inspecting local app bundle signature".into();
        };
        match &snap.signature {
            SignatureStatus::Identity { authority } => format!("Signed: {authority}"),
            SignatureStatus::AdHoc => match snap
                .config
                .identity_name
                .as_deref()
                .or(snap.config.identity.as_deref())
            {
                Some(saved) => format!("Ad-hoc running · Next build uses {saved}"),
                None => {
                    "Ad-hoc signature · macOS prompts for Keychain access after rebuilds".into()
                }
            },
            SignatureStatus::Unbundled => match snap
                .config
                .identity_name
                .as_deref()
                .or(snap.config.identity.as_deref())
            {
                Some(saved) => format!("Unbundled binary · scripts/bundle.sh uses {saved}"),
                None => "Unbundled binary · Configure identity for scripts/bundle.sh".into(),
            },
            SignatureStatus::Unknown(detail) => detail.clone(),
        }
    }
}

impl AgentsPanel {
    /// Renders the compact Bundle Signing section inside the Agents `Settings` modal.
    pub(super) fn settings_signing_section(
        &self,
        ui: &mut Ui,
        width: f32,
        clicks: &mut Vec<Click>,
    ) {
        ui.add_space(12.0);
        let (rule_rect, _) = ui.allocate_exact_size(vec2(width, 1.0), Sense::hover());
        draw::rule_h(
            ui.painter(),
            rule_rect.left(),
            rule_rect.right(),
            rule_rect.top(),
            color::RULE_FAINT,
        );
        ui.add_space(10.0);

        ui.horizontal(|ui| {
            ui.label(
                RichText::new("BUNDLE SIGNING")
                    .font(FontId::new(font_size::LABEL, theme::ui_family()))
                    .extra_letter_spacing(metric::TRACKING)
                    .color(color::PARCHMENT),
            );
            let (chip_word, chip_tone) = self.signing.chip_spec();
            status_chip(ui, chip_word, chip_tone);
        });

        ui.add_space(6.0);
        ui.label(
            RichText::new(self.signing.settings_summary())
                .size(font_size::MONO_SMALL)
                .color(color::SECONDARY),
        );
        ui.add_space(8.0);
        if widgets::action_button(ui, "Bundle Signing", true, 128.0).clicked() {
            clicks.push(Click::BundleSigning(true));
        }
    }

    /// Renders the `Bundle Signing` modal across any top-level Astrolabe panel when open.
    pub fn signing_overlay(&mut self, ctx: &egui::Context, clicks: &mut Vec<Click>) {
        if !self.signing.open {
            return;
        }
        let (chip_word, chip_tone) = self.signing.chip_spec();
        let snap = self.signing.snapshot.clone();
        let selected_fp = self.signing.selected_fingerprint.clone();
        let signed_ready = self.signing.signed_relaunch_ready;
        let status_error = self.signing.status_error.clone();

        let modal = egui::Modal::new(Id::unique("astrolabe_bundle_signing"))
            .frame(widgets::modal_frame())
            .show(ctx, |ui| {
                let dialog_w = 520.0;
                ui.set_width(dialog_w);

                ui.horizontal(|ui| {
                    ui.label(
                        RichText::new("BUNDLE SIGNING")
                            .font(FontId::new(font_size::LABEL, theme::ui_family()))
                            .extra_letter_spacing(metric::TRACKING)
                            .color(color::PARCHMENT),
                    );
                    status_chip(ui, chip_word, chip_tone);
                });

                ui.add_space(10.0);
                ui.label(
                    RichText::new(
                        "An ad-hoc signature changes its code hash on every rebuild, so macOS treats each build as an unfamiliar app and asks for Keychain access again. Pick a code-signing certificate below to re-sign this bundle and save the choice for scripts/bundle.sh.",
                    )
                    .font(FontId::new(font_size::BODY, theme::ui_family()))
                    .color(color::SECONDARY),
                );

                ui.add_space(10.0);
                let bundle_display = snap
                    .as_ref()
                    .and_then(|s| s.bundle_path.as_deref())
                    .map(paths::tilde)
                    .unwrap_or_else(|| "Unbundled binary (build Astrolabe.app with scripts/bundle.sh)".into());
                let saved_display = snap
                    .as_ref()
                    .and_then(|s| {
                        s.config
                            .identity_name
                            .as_deref()
                            .or(s.config.identity.as_deref())
                    })
                    .unwrap_or("None (ad-hoc default)");

                paint_meta_line(ui, dialog_w, "BUNDLE", &bundle_display);
                paint_meta_line(ui, dialog_w, "SAVED", saved_display);

                ui.add_space(10.0);
                ui.label(
                    RichText::new("CODE-SIGNING IDENTITIES")
                        .font(FontId::new(font_size::LABEL, theme::ui_family()))
                        .extra_letter_spacing(metric::TRACKING)
                        .color(color::SECONDARY),
                );
                ui.add_space(6.0);

                let identities = snap
                    .as_ref()
                    .map(|s| s.identities.as_slice())
                    .unwrap_or(&[]);
                let id_err = snap.as_ref().and_then(|s| s.identities_error.as_deref());

                let row_h = metric::ROW + space::S3;
                let well_h = if identities.is_empty() {
                    118.0
                } else {
                    (row_h * 3.5).ceil()
                };
                let (well_rect, _) = ui.allocate_exact_size(vec2(dialog_w, well_h), Sense::hover());
                ui.painter().rect_filled(well_rect, 0.0, color::WELL);
                draw::box_outline(ui.painter(), well_rect, color::RULE);
                let well_inner = well_rect.shrink(1.0);

                pane_child(ui, "bundle_signing_identities_well", well_inner, |ui| {
                    if let Some(err) = id_err {
                        ui.add_space(8.0);
                        ui.horizontal(|ui| {
                            ui.add_space(metric::PAD);
                            ui.label(
                                RichText::new(err)
                                    .font(FontId::new(font_size::MONO_SMALL, theme::mono_family()))
                                    .color(color::ERROR),
                            );
                        });
                    } else if identities.is_empty() {
                        paint_xcode_certificate_steps(ui, well_inner);
                    } else {
                        ScrollArea::vertical()
                            .id_salt("bundle_signing_identities_scroll")
                            .auto_shrink([false, false])
                            .show(ui, |ui| {
                                ui.spacing_mut().item_spacing = vec2(0.0, 0.0);
                                let w = ui.available_width().max(1.0);
                                for (idx, identity) in identities.iter().enumerate() {
                                    let is_selected =
                                        selected_fp.as_deref() == Some(identity.fingerprint.as_str());
                                    if paint_identity_row(
                                        ui,
                                        w,
                                        row_h,
                                        identity,
                                        is_selected,
                                        idx + 1 == identities.len(),
                                    ) {
                                        clicks.push(Click::SelectSigningIdentity(
                                            identity.fingerprint.clone(),
                                        ));
                                    }
                                }
                            });
                    }
                });

                if let Some(err) = &status_error {
                    ui.add_space(8.0);
                    ui.label(
                        RichText::new(err)
                            .font(FontId::new(font_size::MONO_SMALL, theme::mono_family()))
                            .color(color::ERROR),
                    );
                } else if signed_ready {
                    ui.add_space(8.0);
                    ui.label(
                        RichText::new(
                            "Signed Astrolabe.app and saved identity in signing.toml. Relaunch Astrolabe to apply the new signature.",
                        )
                        .font(FontId::new(font_size::MONO_SMALL, theme::mono_family()))
                        .color(color::OK),
                    );
                }

                ui.add_space(14.0);
                let has_bundle = snap.as_ref().is_some_and(|s| s.bundle_path.is_some());
                let has_selection = selected_fp
                    .as_deref()
                    .is_some_and(|fp| identities.iter().any(|i| i.fingerprint == fp));

                ui.horizontal(|ui| {
                    if signed_ready {
                        if primary_button(ui, "Relaunch Now", None, has_bundle).clicked() {
                            clicks.push(Click::RelaunchSignedBundle);
                        }
                        if widgets::action_button(ui, "Close", true, 82.0).clicked() {
                            clicks.push(Click::BundleSigning(false));
                        }
                    } else {
                        if primary_button(ui, "Sign Bundle", None, has_bundle && has_selection)
                            .clicked()
                        {
                            clicks.push(Click::SignInstalledBundle);
                        }
                        if widgets::action_button(ui, "Refresh", true, 86.0).clicked() {
                            clicks.push(Click::RefreshSigning);
                        }
                        if widgets::action_button(ui, "Close", true, 82.0).clicked() {
                            clicks.push(Click::BundleSigning(false));
                        }
                    }
                });
            });

        if modal.should_close() {
            clicks.push(Click::BundleSigning(false));
        }
    }
}

fn paint_meta_line(ui: &mut Ui, width: f32, label: &str, value: &str) {
    let h = metric::ROW;
    let (rect, _) = ui.allocate_exact_size(vec2(width, h), Sense::hover());
    let p = ui.painter();
    let label_w = 68.0;
    let label_rect = Rect::from_min_size(rect.min, vec2(label_w, h));
    let val_rect = Rect::from_min_max(
        pos2(rect.left() + label_w + space::S2, rect.top()),
        rect.max,
    );
    theme::paint_job(
        p,
        label_rect,
        theme::label_job(label, color::FAINT),
        Align::Min,
        true,
    );
    theme::paint_job(
        p,
        val_rect,
        theme::mono_job(value, font_size::MONO_SMALL, color::PARCHMENT),
        Align::Min,
        true,
    );
}

fn paint_xcode_certificate_steps(ui: &mut Ui, rect: Rect) {
    let pad = metric::PAD;
    let inner_w = (rect.width() - pad * 2.0).max(1.0);
    ui.add_space(8.0);
    let lines = [
        (
            "No valid code-signing identities found",
            color::WARN,
            font_size::MONO_SMALL,
            true,
        ),
        (
            "1. Open Xcode and choose Xcode > Settings.",
            color::PARCHMENT,
            font_size::BODY,
            false,
        ),
        (
            "2. Select Accounts, pick your Apple Account, and click Manage Certificates.",
            color::PARCHMENT,
            font_size::BODY,
            false,
        ),
        (
            "3. Click + to create an Apple Development certificate, then click Refresh.",
            color::PARCHMENT,
            font_size::BODY,
            false,
        ),
        (
            "Astrolabe never creates or imports certificates.",
            color::FAINT,
            font_size::CHIP,
            false,
        ),
    ];
    for (text, ink, size, mono) in lines {
        let (row_rect, resp) = ui.allocate_exact_size(vec2(rect.width(), 20.0), Sense::hover());
        resp.widget_info(|| egui::WidgetInfo::labeled(egui::Role::Label, true, text));
        let text_rect = Rect::from_min_size(
            pos2(row_rect.left() + pad, row_rect.top()),
            vec2(inner_w, 20.0),
        );
        let job = if mono {
            theme::mono_job(text, size, ink)
        } else {
            theme::sans_job(text, size, ink, false)
        };
        theme::paint_job(ui.painter(), text_rect, job, Align::Min, true);
    }
}

fn paint_identity_row(
    ui: &mut Ui,
    width: f32,
    height: f32,
    identity: &SigningIdentity,
    selected: bool,
    last: bool,
) -> bool {
    let (rect, resp) = ui.allocate_exact_size(vec2(width, height), Sense::click());
    resp.widget_info(|| {
        egui::WidgetInfo::selected(egui::Role::Button, true, selected, identity.name.clone())
    });
    let p = ui.painter();
    if selected {
        p.rect_filled(rect, 0.0, color::SELECTED);
        p.rect_filled(
            Rect::from_min_size(rect.min, vec2(metric::SELECTION_BAR, rect.height())),
            0.0,
            color::BRONZE,
        );
    } else if resp.hovered() {
        p.rect_filled(rect, 0.0, color::PLATE_HOVER);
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

    let pad = metric::PAD;
    let marker_center: Pos2 = pos2(rect.left() + pad + 4.0, rect.center().y);
    draw::diamond(
        p,
        marker_center,
        3.5,
        if selected {
            color::BRONZE
        } else {
            color::SECONDARY
        },
        selected,
    );

    let short_fp = identity.short_fingerprint();
    let fp_job = theme::mono_job(short_fp, font_size::CHIP, color::FAINT);
    let fp_w = theme::job_width(ui, fp_job.clone()).ceil();
    let fp_rect = Rect::from_min_max(
        pos2(
            (rect.right() - pad - fp_w).max(rect.left() + pad),
            rect.top(),
        ),
        pos2(rect.right() - pad, rect.bottom() - 1.0),
    );
    theme::paint_job(p, fp_rect, fp_job, Align::Max, true);

    let name_left = rect.left() + pad + 14.0;
    let name_right = (fp_rect.left() - space::S2).max(name_left + 1.0);
    let name_rect = Rect::from_min_max(
        pos2(name_left, rect.top()),
        pos2(name_right, rect.bottom() - 1.0),
    );
    let name_ink = if selected {
        color::BRONZE
    } else {
        color::PARCHMENT
    };
    theme::paint_job(
        p,
        name_rect,
        theme::sans_job(&identity.name, font_size::BODY, name_ink, selected),
        Align::Min,
        true,
    );

    let resp = resp
        .on_hover_cursor(CursorIcon::PointingHand)
        .on_hover_text(format!(
            "{}\nSHA-1: {}",
            identity.name, identity.fingerprint
        ));
    resp.clicked()
}
