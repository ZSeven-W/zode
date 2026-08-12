use jian_widgets::Rect;
use zode_app_model::{demo_state, ApprovalSuggestionState, APPROVAL_SUGGESTION_THRESHOLD};
use zode_app_ui::{
    accessibility_tree, ApprovalSuggestion, Insets, RectExt, WorkspaceSnapshot,
    APPROVAL_SUGGESTION_BANNER_ID, APPROVAL_SUGGESTION_DISMISS_ID, APPROVAL_SUGGESTION_ENABLE_ID,
    COMPOSER_ID,
};
use zode_node_protocol::{ApprovalMode, SandboxMode};

fn composer_rect() -> Rect {
    Rect::xywh(200.0, 700.0, 800.0, 128.0)
}

fn state_with_approvals(manual: u32) -> zode_app_model::ZodeAppState {
    let mut state = demo_state();
    state.approval_suggestion = ApprovalSuggestionState {
        manual_approvals: manual,
        dismissed: false,
    };
    state
}

#[test]
fn banner_is_hidden_below_the_threshold() {
    let state = state_with_approvals(APPROVAL_SUGGESTION_THRESHOLD - 1);
    assert!(ApprovalSuggestion::layout(composer_rect(), &state).is_none());
}

#[test]
fn banner_appears_at_and_above_the_threshold_in_request_mode() {
    for manual in APPROVAL_SUGGESTION_THRESHOLD..=5 {
        let state = state_with_approvals(manual);
        let layout = ApprovalSuggestion::layout(composer_rect(), &state)
            .expect("banner should show once the threshold is reached");
        assert!(layout.banner.max_y() <= composer_rect().origin.y);
        assert!(layout.enable.origin.x < layout.dismiss.origin.x);
        assert_eq!(layout.dismiss.max_x(), layout.banner.max_x());
    }
}

#[test]
fn banner_hides_when_dismissed_or_out_of_request_mode() {
    let mut state = state_with_approvals(APPROVAL_SUGGESTION_THRESHOLD);
    state.approval_suggestion.dismissed = true;
    assert!(ApprovalSuggestion::layout(composer_rect(), &state).is_none());

    let state = state_with_approvals(APPROVAL_SUGGESTION_THRESHOLD);
    assert!(ApprovalSuggestion::layout(composer_rect(), &state).is_some());

    // Auto/full mode makes the suggestion moot.
    for mode in [ApprovalMode::Auto, ApprovalMode::Full] {
        let mut state = state_with_approvals(APPROVAL_SUGGESTION_THRESHOLD);
        state.composer.approval_mode = mode;
        assert!(ApprovalSuggestion::layout(composer_rect(), &state).is_none());
    }
}

#[test]
fn enable_maps_to_the_auto_preset_and_dismiss_to_a_local_command() {
    let mut state = state_with_approvals(APPROVAL_SUGGESTION_THRESHOLD);
    state.composer.sandbox_mode = SandboxMode::WorkspaceWrite;
    state.composer.sandbox_network = true;
    assert_eq!(
        ApprovalSuggestion::command_for_widget(&state, APPROVAL_SUGGESTION_ENABLE_ID),
        Some(zode_app_model::AppCommand::SetPermissionPreset {
            approval_mode: ApprovalMode::Auto,
            sandbox_mode: SandboxMode::WorkspaceWrite,
            network: true,
        }),
    );
    assert_eq!(
        ApprovalSuggestion::command_for_widget(&state, APPROVAL_SUGGESTION_DISMISS_ID),
        Some(zode_app_model::AppCommand::DismissApprovalSuggestion),
    );
    // Below threshold the ids resolve to nothing (stale clicks are inert).
    let below = state_with_approvals(0);
    assert_eq!(
        ApprovalSuggestion::command_for_widget(&below, APPROVAL_SUGGESTION_ENABLE_ID),
        None,
    );
}

#[test]
fn banner_buttons_are_accessible_and_hit_testable() {
    let state = state_with_approvals(APPROVAL_SUGGESTION_THRESHOLD);
    let snapshot = WorkspaceSnapshot::build(&state, 1200.0, 900.0, Insets::ZERO);
    let layout = ApprovalSuggestion::layout(snapshot.layout.composer, &state).unwrap();

    let enable = snapshot
        .nodes
        .iter()
        .find(|node| node.id == APPROVAL_SUGGESTION_ENABLE_ID)
        .expect("enable button semantic node");
    assert_eq!(enable.name, "开启");
    assert_eq!(enable.rect, layout.enable);
    assert_eq!(
        snapshot.hit_test(jian_widgets::Point2D::new(
            layout.enable.origin.x + layout.enable.size.x / 2.0,
            layout.enable.origin.y + layout.enable.size.y / 2.0,
        )),
        Some(APPROVAL_SUGGESTION_ENABLE_ID),
    );

    let dismiss = snapshot
        .nodes
        .iter()
        .find(|node| node.id == APPROVAL_SUGGESTION_DISMISS_ID)
        .expect("dismiss button semantic node");
    assert_eq!(dismiss.name, "关闭");
    assert_eq!(
        snapshot.hit_test(jian_widgets::Point2D::new(
            layout.dismiss.origin.x + layout.dismiss.size.x / 2.0,
            layout.dismiss.origin.y + layout.dismiss.size.y / 2.0,
        )),
        Some(APPROVAL_SUGGESTION_DISMISS_ID),
    );

    let group = snapshot
        .nodes
        .iter()
        .find(|node| node.id == APPROVAL_SUGGESTION_BANNER_ID)
        .expect("banner group node");
    assert!(group.name.contains("已手动批准"));

    // The banner does not hide the composer input.
    assert!(snapshot.node(COMPOSER_ID).is_some());
}

#[test]
fn banner_hit_testing_disappears_after_dismissal() {
    let mut state = state_with_approvals(APPROVAL_SUGGESTION_THRESHOLD);
    let snapshot = WorkspaceSnapshot::build(&state, 1200.0, 900.0, Insets::ZERO);
    let layout = ApprovalSuggestion::layout(snapshot.layout.composer, &state).unwrap();
    assert_eq!(
        snapshot.hit_test(jian_widgets::Point2D::new(
            layout.enable.origin.x + 4.0,
            layout.enable.origin.y + 4.0,
        )),
        Some(APPROVAL_SUGGESTION_ENABLE_ID),
    );

    state.approval_suggestion.dismissed = true;
    let snapshot = WorkspaceSnapshot::build(&state, 1200.0, 900.0, Insets::ZERO);
    assert!(snapshot
        .nodes
        .iter()
        .all(|node| node.id != APPROVAL_SUGGESTION_ENABLE_ID
            && node.id != APPROVAL_SUGGESTION_DISMISS_ID
            && node.id != APPROVAL_SUGGESTION_BANNER_ID));
}

#[test]
fn accessibility_tree_covers_the_banner_buttons() {
    let state = state_with_approvals(APPROVAL_SUGGESTION_THRESHOLD);
    let snapshot = WorkspaceSnapshot::build(&state, 1200.0, 900.0, Insets::ZERO);
    let update = accessibility_tree(&snapshot, 1.0);
    let names = update
        .nodes
        .iter()
        .map(|(_, node)| node.label().map(str::to_owned).unwrap_or_default())
        .collect::<Vec<_>>();
    assert!(names.iter().any(|name| name == "开启"));
    assert!(names.iter().any(|name| name == "关闭"));
}
