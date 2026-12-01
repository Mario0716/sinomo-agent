use super::*;
use super::super::chat_request::matches_item;

pub(super) fn panel(
    s: &Shared,
    r: &ThemeReader,
    f: &CredentialForm,
    lib: &Library,
    request: &ChatGrantRequest,
) -> impl Widget + use<> {
    if let (Some(review), Some(item)) = (&f.review, f.item()) {
        return column().with_child(review_panel(s, r, lib, item, review));
    }
    let mut body = column()
        .gap(12.)
        .with_child(heading(s, "Credential access request"))
        .with_child(field(
            s,
            "Requesting agent",
            primary_label(
                s,
                f.chat_subject
                    .as_ref()
                    .map(|a| a.label.as_str())
                    .unwrap_or("Unavailable"),
            ),
        ))
        .with_child(field(
            s,
            "Requesting node",
            primary_label(s, lib.node_name(&request.node)),
        ))
        .with_child(field(
            s,
            "Action",
            primary_label(s, operation_name(&request.scope.operation)),
        ))
        .with_child(field(
            s,
            "Destination",
            primary_label(s, &request.scope.destination),
        ));
    if let Some(name) = &request.scope.field {
        body = body.with_child(field(s, "Field", primary_label(s, name)));
    }
    let items: Vec<_> = lib
        .items
        .iter()
        .filter(|i| matches_item(request, i))
        .collect();
    let cancel = btn(s, r, "Cancel", |s| change(s, CredentialForm::close));
    if items.is_empty() {
        return body
            .with_child(muted_label(
                s,
                "No matching credential is owned on this device.",
            ))
            .with_child(cancel);
    }
    let refs: Vec<_> = items.iter().map(|i| i.reference.clone()).collect();
    body = body.with_child(picker(
        s,
        r,
        "vault-request-item",
        "Credential",
        items
            .iter()
            .map(|i| display_id(&i.label, &i.reference.item))
            .collect(),
        refs.iter().position(|i| Some(i) == f.selected.as_ref()),
        move |f, i| {
            f.selected = refs.get(i).cloned();
            f.chat_field = None;
        },
    ));
    if request.scope.field.is_none()
        && let Some(ItemSummary {
            kind: LibraryKind::Fields { names },
            ..
        }) = f.item()
    {
        let choices = names.clone();
        body = body.with_child(picker(
            s,
            r,
            "vault-request-field",
            "Private field",
            choices.clone(),
            choices
                .iter()
                .position(|n| Some(n) == f.chat_field.as_ref()),
            move |f, i| f.chat_field = choices.get(i).cloned(),
        ));
    }
    body = body.with_child(picker(
        s,
        r,
        "vault-request-duration",
        "Duration",
        vec!["Once".into(), "This session".into(), "Ongoing".into()],
        Some(match f.chat_duration {
            DurationChoice::Once => 0,
            DurationChoice::Session => 1,
            DurationChoice::Ongoing => 2,
        }),
        |f, i| {
            f.chat_duration = match i {
                1 => DurationChoice::Session,
                2 => DurationChoice::Ongoing,
                _ => DurationChoice::Once,
            };
        },
    ));
    body.with_child(bar(vec![
        cancel,
        btn(s, r, "Review grant", |s| {
            change(s, |f| {
                if let Err(error) = f.review_chat_choice() {
                    f.feedback = error;
                }
            })
        }),
    ]))
}
