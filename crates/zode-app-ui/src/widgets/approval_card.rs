use jian_widgets::{HorizontalAlign, Painter, Rect};
use zode_app_model::AppCommand;
use zode_node_protocol::{ApprovalDecision, ApprovalScopeChoice};

use crate::{paint_single_line, ZodeTheme};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ApprovalAction {
    AllowOnce,
    AllowAlways,
    /// "始终允许，仅本站点" - an always-allow scoped to the origin the
    /// request named. Only offered when the request carries a site option.
    AllowAlwaysForSite,
    Deny,
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ApprovalButtonLayout {
    pub action: ApprovalAction,
    pub label: &'static str,
    pub rect: Rect,
}

pub struct ApprovalCard;

impl ApprovalCard {
    /// The wire decision plus the optional site-scope choice an action
    /// implies. `AllowAlwaysForSite` answers `AllowAlways` scoped to the
    /// site; every other action carries no scope (historical behavior).
    pub const fn decision(
        action: ApprovalAction,
    ) -> (ApprovalDecision, Option<ApprovalScopeChoice>) {
        match action {
            ApprovalAction::AllowOnce => (ApprovalDecision::AllowOnce, None),
            ApprovalAction::AllowAlways => (ApprovalDecision::AllowAlways, None),
            ApprovalAction::AllowAlwaysForSite => (
                ApprovalDecision::AllowAlways,
                Some(ApprovalScopeChoice::Site),
            ),
            ApprovalAction::Deny => (ApprovalDecision::Deny, None),
        }
    }

    pub fn command(id: impl Into<String>, action: ApprovalAction) -> AppCommand {
        let (decision, scope) = Self::decision(action);
        AppCommand::Approve {
            id: id.into(),
            decision,
            scope,
        }
    }

    /// Returns the exact button geometry consumed by paint, hit testing and
    /// accessibility. Keeping this calculation in one place prevents a
    /// semantic control from drifting away from its visible target. The
    /// site-scoped "always" button appears between the global "always" and
    /// "deny" actions only when the request offered a site option.
    pub fn button_layout(rect: Rect, site_option: bool) -> Vec<ApprovalButtonLayout> {
        let mut buttons = Vec::with_capacity(4);
        for (action, label) in [
            (ApprovalAction::AllowOnce, "允许一次"),
            (ApprovalAction::AllowAlways, "始终允许"),
            (ApprovalAction::AllowAlwaysForSite, "仅本站点允许"),
            (ApprovalAction::Deny, "拒绝"),
        ] {
            if action == ApprovalAction::AllowAlwaysForSite && !site_option {
                continue;
            }
            let index = buttons.len();
            buttons.push(ApprovalButtonLayout {
                action,
                label,
                rect: Rect::xywh(
                    rect.origin.x + 12.0 + index as f32 * 80.0,
                    rect.origin.y + 32.0,
                    72.0,
                    26.0,
                ),
            });
        }
        buttons
    }

    pub fn paint(
        painter: &mut dyn Painter,
        rect: Rect,
        tool: &str,
        origin: Option<&str>,
        site_option: bool,
        theme: &ZodeTheme,
    ) {
        painter.fill_round_rect(rect, 10.0, theme.tokens.muted);
        painter.stroke_round_rect(rect, 10.0, theme.tokens.border, 1.0);
        let headline = match origin {
            Some(origin) => format!("需要批准 · {tool} · {origin}"),
            None => format!("需要批准 · {tool}"),
        };
        paint_single_line(
            painter,
            &headline,
            Rect::xywh(
                rect.origin.x + 12.0,
                rect.origin.y + 2.0,
                (rect.size.x - 24.0).max(0.0),
                30.0,
            ),
            12.0,
            600,
            theme.tokens.foreground,
            HorizontalAlign::Start,
        );
        for button in Self::button_layout(rect, site_option) {
            let destructive = button.action == ApprovalAction::Deny;
            painter.fill_round_rect(
                button.rect,
                7.0,
                if destructive {
                    theme.tokens.destructive.with_alpha(0.12)
                } else {
                    theme.tokens.card
                },
            );
            paint_single_line(
                painter,
                button.label,
                button.rect,
                11.0,
                500,
                if destructive {
                    theme.tokens.destructive
                } else {
                    theme.tokens.foreground
                },
                HorizontalAlign::Center,
            );
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn three_buttons_are_laid_out_without_a_site_option() {
        let buttons = ApprovalCard::button_layout(Rect::xywh(0.0, 0.0, 300.0, 66.0), false);
        assert_eq!(buttons.len(), 3);
        assert_eq!(buttons[0].action, ApprovalAction::AllowOnce);
        assert_eq!(buttons[1].action, ApprovalAction::AllowAlways);
        assert_eq!(buttons[2].action, ApprovalAction::Deny);
        // Same geometry as the pre-scope card.
        assert_eq!(buttons[1].rect.origin.x, 92.0);
        assert_eq!(buttons[2].rect.origin.x, 172.0);
    }

    #[test]
    fn site_option_inserts_the_site_scoped_button() {
        let buttons = ApprovalCard::button_layout(Rect::xywh(0.0, 0.0, 400.0, 66.0), true);
        assert_eq!(buttons.len(), 4);
        assert_eq!(buttons[2].action, ApprovalAction::AllowAlwaysForSite);
        assert_eq!(buttons[2].label, "仅本站点允许");
        assert_eq!(buttons[3].action, ApprovalAction::Deny);
    }

    #[test]
    fn site_action_maps_to_an_allow_always_scoped_to_the_site() {
        let (decision, scope) = ApprovalCard::decision(ApprovalAction::AllowAlwaysForSite);
        assert_eq!(decision, ApprovalDecision::AllowAlways);
        assert_eq!(scope, Some(ApprovalScopeChoice::Site));
        for action in [
            ApprovalAction::AllowOnce,
            ApprovalAction::AllowAlways,
            ApprovalAction::Deny,
        ] {
            let (_, scope) = ApprovalCard::decision(action);
            assert_eq!(scope, None, "{action:?} must carry no scope");
        }
    }

    #[test]
    fn command_carries_the_site_scope() {
        let command = ApprovalCard::command("approval-1", ApprovalAction::AllowAlwaysForSite);
        assert!(matches!(
            command,
            AppCommand::Approve {
                ref id,
                decision: ApprovalDecision::AllowAlways,
                scope: Some(ApprovalScopeChoice::Site),
            } if id == "approval-1"
        ));
    }
}
