//! "替我审批" suggestion banner (Codex parity): after several manual
//! approval decisions in a session still running in interactive `Request`
//! mode, a slim banner floats above the composer offering to switch the
//! permission preset to auto-approval (`Auto`). Visibility is derived from
//! `ApprovalSuggestionState` plus the live approval mode, so the banner
//! disappears by itself once auto/full mode is active or the user
//! dismissed it.

use jian_widgets::{HorizontalAlign, Painter, Rect};
use zode_app_model::{AppCommand, ZodeAppState};
use zode_node_protocol::ApprovalMode;

use crate::{paint_single_line, RectExt, WidgetId, ZodeTheme};

/// The banner surface itself (group node; not actionable).
pub const APPROVAL_SUGGESTION_BANNER_ID: WidgetId = WidgetId(316);
pub const APPROVAL_SUGGESTION_ENABLE_ID: WidgetId = WidgetId(314);
pub const APPROVAL_SUGGESTION_DISMISS_ID: WidgetId = WidgetId(315);

const BANNER_H: f32 = 30.0;
const BANNER_GAP: f32 = 6.0;
const BANNER_EDGE: f32 = 12.0;
const BUTTON_W: f32 = 56.0;
const BUTTON_H: f32 = 22.0;
const BUTTON_GAP: f32 = 6.0;

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ApprovalSuggestionLayout {
    pub banner: Rect,
    pub enable: Rect,
    pub dismiss: Rect,
}

pub struct ApprovalSuggestion;

impl ApprovalSuggestion {
    /// Banner geometry, `None` while the suggestion should not be shown
    /// (below the threshold, dismissed, or the session is no longer in
    /// `Request` mode).
    pub fn layout(composer: Rect, state: &ZodeAppState) -> Option<ApprovalSuggestionLayout> {
        if !state
            .approval_suggestion
            .should_show(state.composer.approval_mode)
        {
            return None;
        }
        if composer.size.x <= 0.0 || composer.size.y <= 0.0 {
            return None;
        }
        let banner = Rect::xywh(
            composer.origin.x + BANNER_EDGE,
            composer.origin.y - BANNER_H - BANNER_GAP,
            (composer.size.x - BANNER_EDGE * 2.0).max(0.0),
            BANNER_H,
        );
        let button_y = banner.origin.y + (BANNER_H - BUTTON_H) / 2.0;
        let dismiss = Rect::xywh(banner.max_x() - BUTTON_W, button_y, BUTTON_W, BUTTON_H);
        let enable = Rect::xywh(
            dismiss.origin.x - BUTTON_GAP - BUTTON_W,
            button_y,
            BUTTON_W,
            BUTTON_H,
        );
        Some(ApprovalSuggestionLayout {
            banner,
            enable,
            dismiss,
        })
    }

    pub fn command_for_widget(state: &ZodeAppState, id: WidgetId) -> Option<AppCommand> {
        // Stale ids (e.g. a click racing a mode switch) resolve to nothing.
        if !state
            .approval_suggestion
            .should_show(state.composer.approval_mode)
        {
            return None;
        }
        match id {
            APPROVAL_SUGGESTION_ENABLE_ID => Some(AppCommand::SetPermissionPreset {
                approval_mode: ApprovalMode::Auto,
                sandbox_mode: state.composer.sandbox_mode,
                network: state.composer.sandbox_network,
            }),
            APPROVAL_SUGGESTION_DISMISS_ID => Some(AppCommand::DismissApprovalSuggestion),
            _ => None,
        }
    }

    pub fn paint(
        painter: &mut dyn Painter,
        layout: &ApprovalSuggestionLayout,
        hovered: Option<WidgetId>,
        state: &ZodeAppState,
        theme: &ZodeTheme,
    ) {
        painter.fill_round_rect(layout.banner, 8.0, theme.tokens.card);
        painter.stroke_round_rect(layout.banner, 8.0, theme.tokens.border, 1.0);
        let text = format!(
            "已手动批准 {} 次 · 可开启自动批准",
            state.approval_suggestion.manual_approvals
        );
        paint_single_line(
            painter,
            &text,
            Rect::xywh(
                layout.banner.origin.x + 12.0,
                layout.banner.origin.y,
                (layout.enable.origin.x - layout.banner.origin.x - 18.0).max(0.0),
                BANNER_H,
            ),
            11.0,
            500,
            theme.tokens.foreground,
            HorizontalAlign::Start,
        );
        for (rect, label, accent, id) in [
            (layout.enable, "开启", true, APPROVAL_SUGGESTION_ENABLE_ID),
            (
                layout.dismiss,
                "关闭",
                false,
                APPROVAL_SUGGESTION_DISMISS_ID,
            ),
        ] {
            painter.fill_round_rect(
                rect,
                rect.size.x / 2.0,
                if hovered == Some(id) {
                    if accent {
                        theme.accent_blue
                    } else {
                        theme.tokens.muted
                    }
                } else if accent {
                    theme.accent_blue.with_alpha(0.85)
                } else {
                    theme.tokens.muted.with_alpha(0.7)
                },
            );
            paint_single_line(
                painter,
                label,
                rect,
                11.0,
                600,
                if accent {
                    theme.tokens.accent_foreground
                } else {
                    theme.tokens.foreground
                },
                HorizontalAlign::Center,
            );
        }
    }
}
