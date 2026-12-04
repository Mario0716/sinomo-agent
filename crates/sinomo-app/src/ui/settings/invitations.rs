//! Outstanding invitations are read through cluster control when the page opens or refreshes.
use super::*;
use sinomo_runtime::node::{
    ClusterId, ClusterInvitationStateRecord, ClusterInviteId, cluster_invitation_key,
};
use time::{OffsetDateTime, format_description::well_known::Rfc3339};

#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub(super) struct View {
    rows: Option<Arc<[ClusterInvitationStateRecord]>>,
    pub(super) confirming: Option<ClusterInviteId>,
    pub(super) showing: Option<ClusterInviteId>,
    pub(super) error: Option<String>,
}

pub(super) struct Manager {
    pub(super) refresh_needed: bool,
    pub(super) view: View,
}

impl Default for Manager {
    fn default() -> Self {
        Self {
            refresh_needed: true,
            view: View::default(),
        }
    }
}

fn queue(shared: &Shared, cluster_id: ClusterId, action: ClusterInvitationsAction) -> bool {
    if shared.settings().cluster_id.as_deref() != Some(cluster_id.as_str()) {
        return false;
    }
    queue_settings_operation(
        shared,
        SettingsOperationScope::Cluster,
        SettingsOperation::ManageInvitations(ClusterInvitationsRequest { cluster_id, action }),
    )
}

fn refresh(shared: &Shared) -> bool {
    let Some(cluster) = shared.settings().cluster_id.clone() else {
        return false;
    };
    let Ok(id) = ClusterId::new(cluster) else {
        return false;
    };
    shared.settings_mut_unpublished().invitations.refresh_needed = false;
    queue(shared, id, ClusterInvitationsAction::List)
}

pub(super) fn refresh_if_needed(shared: &Shared) -> bool {
    if !shared.tab_visible(Tab::Settings) {
        return false;
    }
    let state = shared.settings();
    if !state.clustered
        || state.invitation_onboarding
        || state.selected != Some(SettingsSection::Cluster)
    {
        return false;
    }
    let load = state.invitations.refresh_needed
        && state.qr_task.is_none()
        && !state.domain_pending(SettingsOperationDomain::Cluster);
    let now = OffsetDateTime::now_utc();
    let has_expired = state
        .invitations
        .view
        .rows
        .as_ref()
        .is_some_and(|rows| rows.first().is_some_and(|row| row.expires_at <= now));
    drop(state);
    if has_expired {
        let mut state = shared.settings_mut();
        let rows = state.invitations.view.rows.as_deref().unwrap_or_default();
        let active = rows
            .iter()
            .filter(|r| r.expires_at > now)
            .cloned()
            .collect();
        replace_rows(&mut state, active);
    }
    (load && refresh(shared)) || has_expired
}

fn replace_rows(state: &mut SettingsState, rows: Vec<ClusterInvitationStateRecord>) {
    if let Some(invite) = &state.invite_result
        && !rows
            .iter()
            .any(|r| cluster_invitation_key(&r.invite_id) == invite.persisted_key)
    {
        state.invite_result = None;
        state.invitations.view.showing = None;
    }
    if let Some(id) = &state.invitations.view.confirming
        && !rows.iter().any(|r| &r.invite_id == id)
    {
        state.invitations.view.confirming = None;
    }
    state.invitations.view.rows = Some(rows.into());
}

pub(super) fn apply(
    state: &mut SettingsState,
    request: ClusterInvitationsRequest,
    result: Result<ClusterInvitationsResponse, String>,
) {
    if state.cluster_id.as_deref() != Some(request.cluster_id.as_str()) {
        return;
    }
    let applied = result.and_then(|response| {
        if request.cluster_id != response.cluster_id {
            return Err("Cluster changed. Refresh invitations.".into());
        }
        let selected = response
            .selected
            .map(crate::backend::cluster::app_invitation)
            .transpose()?;
        replace_rows(state, response.outstanding);
        if let (Some(invite), ClusterInvitationsAction::Show { invite_id }) =
            (selected, &request.action)
        {
            state.invitations.view.showing = Some(invite_id.clone());
            state.invite_result = Some(invite);
        }
        Ok(())
    });
    state.invitations.view.error = applied.err();
    if state.invitations.view.error.is_some() {
        state.invitations.view.rows = None;
        if let ClusterInvitationsAction::Revoke { invite_id }
        | ClusterInvitationsAction::Show { invite_id } = request.action
            && state
                .invite_result
                .as_ref()
                .is_some_and(|invite| invite.persisted_key == cluster_invitation_key(&invite_id))
        {
            state.invite_result = None;
            state.invitations.view.showing = None;
        }
    } else if matches!(request.action, ClusterInvitationsAction::Revoke { .. }) {
        state.set_cluster_action_status("Invitation revoked");
    }
}

pub(super) fn card(shared: &Shared, reader: &ThemeReader) -> impl Widget + use<> {
    // Also wake the background controller for a restored settings page.
    if let Some(waker) = &shared.borrow().waker {
        waker.wake();
    }
    let idle = settings_projection(shared, "invitation management idle", |s| !s.cluster.pending);
    let action = shared.clone();
    let refresh_button = sui::Button::new("Refresh invitations")
        .theme_when(clone_reader(reader))
        .enabled_from(idle)
        .on_press(move || {
            refresh(&action);
        });
    let model = settings_projection(shared, "outstanding invitations", |s| {
        (
            s.cluster.invitations.clone(),
            s.cluster
                .invitations
                .showing
                .as_ref()
                .and_then(|_| s.cluster.invite.clone()),
        )
    });
    let s = shared.clone();
    let r = reader.clone();
    let list = RebuildOnChange::key_from(model, move |(view, selected)| {
        if let Some(error) = &view.error {
            return WidgetPod::new(settings_label(&s, error.clone(), TextSize::Base));
        }
        let Some(rows) = &view.rows else {
            return WidgetPod::new(muted_label(&s, "Loading invitations…"));
        };
        if rows.is_empty() {
            return WidgetPod::new(muted_label(&s, "No outstanding invitations"));
        }
        let mut column = Column::new(&r, |theme| theme.metrics.form_section_body_gap);
        for row in rows.iter() {
            let confirming = view.confirming.as_ref() == Some(&row.invite_id);
            let showing = view.showing.as_ref() == Some(&row.invite_id);
            column = column.with_child(row_view(&s, &r, row, confirming, showing));
            if showing && let Some(invite) = selected {
                column = column.with_child(cluster_invite_rows(&s, &r, invite.clone()));
            }
        }
        WidgetPod::new(column)
    });
    SectionCard::new("Outstanding invitations")
        .header_action(refresh_button)
        .row(list)
        .build(shared, reader)
}

fn row_view(
    shared: &Shared,
    reader: &ThemeReader,
    row: &ClusterInvitationStateRecord,
    confirming: bool,
    showing: bool,
) -> impl Widget + use<> {
    let idle = settings_projection(shared, "invitation row idle", |s| !s.cluster.pending);
    let button = |label| {
        sui::Button::new(label)
            .theme_when(clone_reader(reader))
            .enabled_from(idle.clone())
    };
    let mut controls = Flex::horizontal().wrap(FlexWrap::Wrap).gap(8.);
    let s = shared.clone();
    let id = row.invite_id.clone();
    let cluster = row.cluster_id.clone();
    if confirming {
        let cancel = shared.clone();
        controls = controls
            .with_child(
                button("Cancel")
                    .on_press(move || cancel.settings_mut().invitations.view.confirming = None),
            )
            .with_child(
                button("Confirm revoke")
                    .tone(SemanticTone::Danger)
                    .on_press(move || {
                        queue(
                            &s,
                            cluster.clone(),
                            ClusterInvitationsAction::Revoke {
                                invite_id: id.clone(),
                            },
                        );
                    }),
            );
    } else {
        let revoke = shared.clone();
        let revoke_id = id.clone();
        let show = button(if showing {
            "Hide link and QR"
        } else {
            "Show link and QR"
        })
        .on_press(move || {
            if showing {
                let mut state = s.settings_mut();
                state.invite_result = None;
                state.invitations.view.showing = None;
            } else {
                queue(
                    &s,
                    cluster.clone(),
                    ClusterInvitationsAction::Show {
                        invite_id: id.clone(),
                    },
                );
            }
        });
        controls = controls.with_child(show).with_child(
            button("Revoke")
                .tone(SemanticTone::Danger)
                .on_press(move || {
                    revoke.settings_mut().invitations.view.confirming = Some(revoke_id.clone());
                }),
        );
    }
    let expiry = row
        .expires_at
        .format(&Rfc3339)
        .unwrap_or_else(|_| row.expires_at.to_string());
    let help = if confirming {
        "Revoking this invitation stops new joins through its link and QR code.".into()
    } else {
        let app = shared.borrow();
        let issuer = app
            .ready
            .as_ref()
            .and_then(|ready| {
                ready
                    .cluster
                    .snapshot
                    .nodes
                    .iter()
                    .find(|node| node.node_id == row.issuer_node_id.as_str())
            })
            .map(|node| node.display_name.as_str())
            .filter(|name| !name.is_empty())
            .unwrap_or(row.issuer_node_id.as_str());
        format!("Issued by {issuer} · Expires {expiry}")
    };
    SettingRow::new(row.invite_id.to_string())
        .help(help)
        .control(controls)
        .build(shared)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::state::AppState;
    use sinomo_runtime::cluster::ClusterControlInviteResponse;

    #[test]
    fn outstanding_invitations_show_existing_qr_and_confirm_the_selected_revoke() -> sui::Result<()>
    {
        let shared = Shared::new(AppState::ready(Backend::local_fallback()));
        let cluster = ClusterId::generate();
        let id = ClusterInviteId::generate();
        let now = OffsetDateTime::now_utc();
        let record = ClusterInvitationStateRecord {
            cluster_id: cluster.clone(),
            invite_id: id.clone(),
            state: "active".into(),
            issuer_node_id: sinomo_runtime::node::NodeId::generate(),
            expires_at: now + time::Duration::hours(1),
            updated_at: now,
        };
        let request = |action| ClusterInvitationsRequest {
            cluster_id: cluster.clone(),
            action,
        };
        {
            let mut state = shared.settings_mut();
            state.clustered = true;
            state.cluster_id = Some(cluster.to_string());
            state.open(SettingsSection::Cluster);
            apply(
                &mut state,
                request(ClusterInvitationsAction::List),
                Ok(ClusterInvitationsResponse {
                    cluster_id: cluster.clone(),
                    outstanding: vec![record.clone()],
                    selected: None,
                }),
            );
        }
        let runtime = sui::Application::new()
            .window(
                sui::WindowBuilder::new()
                    .title("Invitations")
                    .root(card(&shared, &shared_reader(&shared))),
            )
            .build()?;
        let app = sui_testing::TestApp::from_runtime(runtime)?;
        let window = app.main_window()?;
        let button = |name| window.get_by_role(SemanticsRole::Button).with_name(name);
        button("Revoke").click()?;
        assert_eq!(
            shared.settings().invitations.view.confirming.as_ref(),
            Some(&id)
        );
        assert!(
            !shared
                .settings()
                .domain_pending(SettingsOperationDomain::Cluster)
        );
        button("Confirm revoke").expect().to_be_visible()?;
        button("Cancel").click()?;
        assert!(shared.settings().invitations.view.confirming.is_none());
        let uri = format!("sinomo-join://v1/?public_key=test&invite_id={id}&secret=fixture");
        apply(
            &mut shared.settings_mut(),
            request(ClusterInvitationsAction::Show {
                invite_id: id.clone(),
            }),
            Ok(ClusterInvitationsResponse {
                cluster_id: cluster.clone(),
                outstanding: vec![record.clone()],
                selected: Some(ClusterControlInviteResponse {
                    invite: uri.clone(),
                    cluster_id: Some(cluster.clone()),
                    expires_at: Some(record.expires_at),
                }),
            }),
        );
        assert_eq!(shared.settings().invite_result.as_ref().unwrap().uri, uri);
        button("Save QR image").expect().to_be_visible()?;
        apply(
            &mut shared.settings_mut(),
            request(ClusterInvitationsAction::Revoke { invite_id: id }),
            Ok(ClusterInvitationsResponse {
                cluster_id: cluster.clone(),
                outstanding: vec![],
                selected: None,
            }),
        );
        window
            .get_by_text("No outstanding invitations")
            .expect()
            .to_be_visible()?;
        assert!(shared.settings().invite_result.is_none());
        Ok(())
    }
}
