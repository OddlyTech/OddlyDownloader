use gpui_kit::{TestAppContext, VisualTestContext};
use od_core::frontend::{FrontendEvent, ServicePort};
use od_core::protocol::Event;

use super::super::tests::fixture;
use super::*;

fn setup(cx: &mut TestAppContext) -> (Entity<NewForm>, ServicePort, VisualTestContext) {
    let (controller, port, mut visual) = fixture(cx);
    let form = visual.update(|window, cx| cx.new(|cx| NewForm::new(controller, window, cx)));
    visual.update(|window, cx| {
        form.update(cx, |form, cx| {
            form.url.update(cx, |input, cx| {
                input.set_value("https://example.test/file", window, cx)
            });
            form.add_header(window, cx);
            form.headers[0]
                .name
                .update(cx, |input, cx| input.set_value("Cookie", window, cx));
            form.headers[0].value.update(cx, |input, cx| {
                input.replace_all("session=synthetic-secret", window, cx)
            });
            form.checksum_algorithm = Some(HashAlgorithm::Sha256);
            form.checksum
                .update(cx, |input, cx| input.set_value("ab".repeat(32), window, cx));
        });
    });
    visual.run_until_parked();
    assert!(port.requests.is_empty());
    (form, port, visual)
}

#[gpui_kit::test]
fn preview_and_creation_share_request_data_and_submission_clears_secret_undo(
    cx: &mut TestAppContext,
) {
    let (form, port, mut visual) = setup(cx);
    let secret = form.read_with(cx, |form, _| form.headers[0].value.clone());
    visual.update(|window, cx| {
        let field = secret.clone();
        window.open_dialog(cx, move |dialog, _, _| dialog.child(Input::new(&field)));
        form.update(cx, |form, cx| form.probe(window, cx));
    });
    visual.run_until_parked();
    let preview = port.requests.try_recv().unwrap();
    assert!(!format!("{:?}", preview.command).contains("synthetic-secret"));
    let Command::ProbeSource {
        request: preview_data,
    } = preview.command
    else {
        panic!("expected preview")
    };
    assert_eq!(
        preview_data.headers.0["cookie"].expose(),
        "session=synthetic-secret"
    );
    assert_eq!(
        preview_data
            .options
            .as_ref()
            .unwrap()
            .checksum
            .as_ref()
            .unwrap()
            .value,
        "ab".repeat(32)
    );
    visual.update(|window, cx| {
        form.update(cx, |form, cx| {
            form.submit(window, cx);
            form.submit(window, cx);
            assert!(form.headers.is_empty());
        });
        secret.read(cx).focus_handle(cx).focus(window, cx);
    });
    assert_eq!(port.requests.len(), 1);
    let created = port.requests.try_recv().unwrap();
    assert!(!format!("{:?}", created.command).contains("synthetic-secret"));
    let Command::CreateTask { task, .. } = created.command else {
        panic!("expected create")
    };
    assert_eq!(task.headers, preview_data.headers);
    assert_eq!(task.options, preview_data.options);
    visual.dispatch_action(gpui_kit::component::input::Undo);
    visual.run_until_parked();
    assert!(secret.read_with(cx, |input, _| input.value().is_empty()));
}

#[gpui_kit::test]
fn invalid_headers_and_checksums_never_enter_the_command_port(cx: &mut TestAppContext) {
    let (form, port, mut visual) = setup(cx);
    visual.update(|window, cx| {
        form.update(cx, |form, cx| {
            form.headers[0]
                .name
                .update(cx, |input, cx| input.set_value("Range", window, cx));
            form.probe(window, cx);
            assert_eq!(form.error, Some("new-headers-invalid"));
            form.headers[0]
                .name
                .update(cx, |input, cx| input.set_value("Cookie", window, cx));
            form.add_header(window, cx);
            form.headers[1]
                .name
                .update(cx, |input, cx| input.set_value("cOOkie", window, cx));
            form.headers[1]
                .value
                .update(cx, |input, cx| input.set_value("other-secret", window, cx));
            form.submit(window, cx);
            assert_eq!(form.error, Some("new-headers-invalid"));
            let id = form.headers[1].id;
            form.remove_header(id, window, cx);
            form.checksum
                .update(cx, |input, cx| input.set_value("abcd", window, cx));
            form.submit(window, cx);
            assert_eq!(form.error, Some("new-checksum-invalid"));
            form.checksum_algorithm = None;
            form.url.update(cx, |input, cx| {
                input.set_value("ftp://example.test/file", window, cx)
            });
            form.sync_source(window, cx);
            form.add_header(window, cx);
            form.headers[0]
                .name
                .update(cx, |input, cx| input.set_value("User-Agent", window, cx));
            form.headers[0]
                .value
                .update(cx, |input, cx| input.set_value("fixture-agent", window, cx));
            form.submit(window, cx);
            assert_eq!(form.error, Some("new-headers-http-only"));
            assert!(port.requests.is_empty());
        });
    });
}

#[gpui_kit::test]
fn changed_headers_and_options_discard_old_previews_but_focus_notifications_do_not(
    cx: &mut TestAppContext,
) {
    let (form, port, mut visual) = setup(cx);
    visual.update(|window, cx| form.update(cx, |form, cx| form.probe(window, cx)));
    let old = port.requests.try_recv().unwrap();
    visual.update(|_, cx| {
        form.read(cx).headers[0]
            .value
            .clone()
            .update(cx, |_, cx| cx.notify())
    });
    visual.run_until_parked();
    form.read_with(cx, |form, _| {
        assert_eq!(form.probing.map(|value| value.0), Some(old.id))
    });
    visual.update(|window, cx| {
        form.read(cx).headers[0]
            .value
            .clone()
            .update(cx, |input, cx| input.set_value("new-secret", window, cx));
    });
    visual.run_until_parked();
    port.events
        .try_send(FrontendEvent::Reply {
            id: old.id,
            result: Ok(Response::SourcePreview {
                preview: SourcePreview {
                    file_name: "stale.zip".into(),
                    total_bytes: Some(4096),
                    supports_resume: true,
                },
            }),
        })
        .unwrap();
    visual.run_until_parked();
    form.read_with(cx, |form, _| {
        assert!(form.preview.is_none() && form.probing.is_none())
    });
    visual.update(|window, cx| {
        form.update(cx, |form, cx| {
            form.probe(window, cx);
            form.connections
                .update(cx, |input, cx| input.set_value("1", window, cx));
        });
    });
    visual.run_until_parked();
    form.read_with(cx, |form, _| assert!(form.probing.is_none()));
}

#[gpui_kit::test]
fn changing_origin_and_closing_clear_headers_even_when_the_form_is_retained(
    cx: &mut TestAppContext,
) {
    let (form, _, mut visual) = setup(cx);
    let value = form.read_with(cx, |form, _| form.headers[0].value.clone());
    visual.update(|window, cx| {
        form.read(cx).url.clone().update(cx, |input, cx| {
            input.set_value("https://example.test/other", window, cx)
        });
    });
    visual.run_until_parked();
    form.read_with(cx, |form, cx| {
        assert!(!form.request_headers(cx).unwrap().is_empty())
    });
    visual.update(|window, cx| {
        form.read(cx).url.clone().update(cx, |input, cx| {
            input.set_value("https://other.test/file", window, cx)
        });
    });
    visual.run_until_parked();
    form.read_with(cx, |form, _| {
        assert!(form.headers.is_empty());
        assert_eq!(form.request_notice, Some("new-headers-cleared"));
    });
    assert!(value.read_with(cx, |input, _| input.value().is_empty()));
    visual.update(|window, cx| {
        form.update(cx, |form, cx| {
            form.add_header(window, cx);
            form.headers[0].value.update(cx, |input, cx| {
                input.replace_all("unsent-secret", window, cx)
            });
            let field = form.headers[0].value.clone();
            assert!(form.prepare_close(window, cx));
            assert!(form.headers.is_empty());
            assert!(field.read(cx).value().is_empty());
        });
    });
}

#[gpui_kit::test]
fn conflict_keeps_only_the_submitted_headers_and_disconnect_does_not_replay_them(
    cx: &mut TestAppContext,
) {
    let (form, port, mut visual) = setup(cx);
    visual.update(|window, cx| form.update(cx, |form, cx| form.submit(window, cx)));
    let first = port.requests.try_recv().unwrap();
    let conflict = NameConflict {
        save_dir: "downloads".into(),
        file_name: "file".into(),
        kind: od_core::creation::ConflictKind::File,
        existing_task: None,
        can_resume: false,
        overwrite: None,
    };
    port.events
        .try_send(FrontendEvent::Reply {
            id: first.id,
            result: Ok(Response::NameConflict {
                conflict: conflict.clone(),
            }),
        })
        .unwrap();
    visual.run_until_parked();
    visual.update(|_, cx| {
        form.update(cx, |form, cx| {
            assert!(form.headers.is_empty());
            form.choose_creation(CreationChoice::Number, false, cx);
        })
    });
    let second = port.requests.try_recv().unwrap();
    let Command::CreateTask { task, .. } = &second.command else {
        panic!("expected numbered create")
    };
    assert_eq!(
        task.headers.0["cookie"].expose(),
        "session=synthetic-secret"
    );
    port.events.try_send(FrontendEvent::Disconnected).unwrap();
    visual.run_until_parked();
    form.read_with(cx, |form, _| {
        assert!(form.submitted.is_none() && form.pending.is_none() && form.conflict.is_none());
    });
    port.events
        .try_send(FrontendEvent::Engine(Event::Snapshot {
            tasks: Vec::new(),
            settings: Default::default(),
        }))
        .unwrap();
    port.events
        .try_send(FrontendEvent::Reply {
            id: second.id,
            result: Ok(Response::NameConflict { conflict }),
        })
        .unwrap();
    visual.run_until_parked();
    assert!(port.requests.is_empty());
    form.read_with(cx, |form, _| {
        assert!(form.conflict.is_none() && form.submitted.is_none())
    });
}
