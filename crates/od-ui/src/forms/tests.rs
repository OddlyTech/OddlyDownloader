use gpui_kit::{TestAppContext, VisualTestContext};
use od_core::frontend::{FrontendEvent, ServicePort};
use od_core::protocol::{CommandError, Event};
use od_core::settings::Settings;

use super::*;
use crate::desktop::DesktopOptions;

#[gpui_kit::test]
fn overwrite_submission_keeps_the_selected_file_snapshot_and_never_remembers_overwrite(
    cx: &mut TestAppContext,
) {
    let (controller, port, mut visual) = fixture(cx);
    let form = visual.update(|window, cx| cx.new(|cx| NewForm::new(controller, window, cx)));
    visual.update(|window, cx| {
        form.update(cx, |form, cx| {
            form.url.update(cx, |input, cx| {
                input.set_value("https://example.test/file", window, cx)
            });
            form.submit(window, cx);
        })
    });
    let request = port.requests.try_recv().unwrap();
    let original = od_core::files::replacement::OriginalFile {
        bytes: 123,
        modified: std::time::SystemTime::UNIX_EPOCH,
        created: None,
        identity: None,
    };
    port.events
        .try_send(FrontendEvent::Reply {
            id: request.id,
            result: Ok(Response::NameConflict {
                conflict: NameConflict {
                    save_dir: "downloads".into(),
                    file_name: "file".into(),
                    kind: od_core::creation::ConflictKind::File,
                    existing_task: None,
                    can_resume: false,
                    overwrite: Some(original),
                },
            }),
        })
        .unwrap();
    visual.run_until_parked();
    visual.update(|_, cx| {
        form.update(cx, |form, cx| {
            let conflict = form.conflict.as_ref().unwrap();
            form.choose_creation(
                CreationChoice::Overwrite {
                    original: conflict.overwrite.unwrap(),
                    existing: conflict.existing_task,
                },
                false,
                cx,
            );
        })
    });
    let Command::CreateTask {
        choice,
        remember_numbering,
        ..
    } = port.requests.try_recv().unwrap().command
    else {
        panic!("expected create")
    };
    assert_eq!(
        choice,
        CreationChoice::Overwrite {
            original,
            existing: None
        }
    );
    assert!(!remember_numbering);
}

#[gpui_kit::test]
fn input_value_changes_discard_inflight_previews_but_other_notifications_do_not(
    cx: &mut TestAppContext,
) {
    let (controller, port, mut visual) = fixture(cx);
    let form = visual.update(|window, cx| cx.new(|cx| NewForm::new(controller, window, cx)));
    visual.update(|window, cx| {
        form.update(cx, |form, cx| {
            form.url.update(cx, |input, cx| {
                input.set_value("https://example.test/old", window, cx)
            });
            form.probe(window, cx);
        })
    });
    let request = port.requests.try_recv().unwrap();
    visual.run_until_parked();
    visual.update(|_, cx| {
        form.read(cx).url.clone().update(cx, |_, cx| cx.notify());
    });
    visual.run_until_parked();
    form.read_with(cx, |form, _| {
        assert_eq!(form.probing.map(|pending| pending.0), Some(request.id))
    });
    visual.update(|window, cx| {
        form.read(cx).url.clone().update(cx, |input, cx| {
            input.replace_all("https://example.test/new", window, cx)
        });
    });
    visual.run_until_parked();
    port.events
        .try_send(FrontendEvent::Reply {
            id: request.id,
            result: Ok(Response::SourcePreview {
                preview: SourcePreview {
                    file_name: "old.zip".into(),
                    total_bytes: Some(12),
                    supports_resume: true,
                },
            }),
        })
        .unwrap();
    visual.run_until_parked();
    form.read_with(cx, |form, _| {
        assert!(form.probing.is_none());
        assert!(form.preview.is_none());
    });
    assert!(port.requests.is_empty());
}

#[gpui_kit::test]
fn conflict_keeps_the_submitted_task_and_requires_an_explicit_choice(cx: &mut TestAppContext) {
    let (controller, port, mut visual) = fixture(cx);
    let form = visual.update(|window, cx| cx.new(|cx| NewForm::new(controller, window, cx)));
    visual.update(|window, cx| {
        form.update(cx, |form, cx| {
            form.url.update(cx, |input, cx| {
                input.set_value("https://example.test/file?token=private", window, cx)
            });
            form.name
                .update(cx, |input, cx| input.set_value("report.bin", window, cx));
            form.start = false;
            form.submit(window, cx);
        })
    });
    let request = port.requests.try_recv().unwrap();
    port.events
        .try_send(FrontendEvent::Reply {
            id: request.id,
            result: Ok(Response::NameConflict {
                conflict: NameConflict {
                    save_dir: "downloads".into(),
                    file_name: "report.bin".into(),
                    kind: od_core::creation::ConflictKind::File,
                    existing_task: None,
                    can_resume: false,
                    overwrite: None,
                },
            }),
        })
        .unwrap();
    visual.run_until_parked();
    form.read_with(cx, |form, _| {
        assert!(form.pending.is_none());
        assert!(form.conflict.is_some());
        assert!(form.error.is_none());
    });
    visual.update(|window, cx| {
        form.update(cx, |form, cx| {
            form.submit(window, cx);
            assert!(port.requests.is_empty());
            // Programmatic changes cannot alter the task awaiting a name decision.
            form.url.update(cx, |input, cx| {
                input.set_value("https://example.test/changed", window, cx)
            });
            form.choose_creation(CreationChoice::Number, true, cx);
            form.choose_creation(CreationChoice::Number, true, cx);
        })
    });
    assert_eq!(port.requests.len(), 1);
    let Command::CreateTask {
        task,
        choice,
        remember_numbering,
    } = port.requests.try_recv().unwrap().command
    else {
        panic!("expected create")
    };
    assert_eq!(choice, CreationChoice::Number);
    assert!(remember_numbering);
    assert_eq!(task.source, "https://example.test/file?token=private");
    assert_eq!(task.file_name.as_deref(), Some("report.bin"));
    assert!(!task.start);
}

#[gpui_kit::test]
fn stale_resume_reply_updates_the_available_task_revision(cx: &mut TestAppContext) {
    let (controller, port, mut visual) = fixture(cx);
    let form = visual.update(|window, cx| cx.new(|cx| NewForm::new(controller, window, cx)));
    visual.update(|window, cx| {
        form.update(cx, |form, cx| {
            form.url.update(cx, |input, cx| {
                input.set_value("https://example.test/file", window, cx)
            });
            form.submit(window, cx);
        })
    });
    let request = port.requests.try_recv().unwrap();
    let reply = |revision| {
        Ok(Response::NameConflict {
            conflict: NameConflict {
                save_dir: "downloads".into(),
                file_name: "file".into(),
                kind: od_core::creation::ConflictKind::Task,
                existing_task: Some(od_core::creation::ConflictTask {
                    id: 10,
                    revision,
                    state: od_core::model::TaskState::Paused,
                }),
                can_resume: true,
                overwrite: None,
            },
        })
    };
    port.events
        .try_send(FrontendEvent::Reply {
            id: request.id,
            result: reply(5),
        })
        .unwrap();
    visual.run_until_parked();
    visual.update(|_, cx| {
        form.update(cx, |form, cx| {
            form.choose_creation(
                CreationChoice::Resume {
                    id: 10,
                    revision: 5,
                },
                false,
                cx,
            )
        })
    });
    let request = port.requests.try_recv().unwrap();
    port.events
        .try_send(FrontendEvent::Reply {
            id: request.id,
            result: reply(9),
        })
        .unwrap();
    visual.run_until_parked();
    form.read_with(cx, |form, _| {
        assert_eq!(
            form.conflict
                .as_ref()
                .unwrap()
                .existing_task
                .as_ref()
                .unwrap()
                .revision,
            9
        );
        assert!(form.pending.is_none());
    });
    assert!(port.requests.is_empty());
}

pub(super) fn fixture(
    cx: &mut TestAppContext,
) -> (Entity<Controller>, ServicePort, VisualTestContext) {
    cx.update(gpui_kit::init);
    let (frontend, port) = od_core::frontend::channel();
    let controller = cx.new(|cx| {
        Controller::new(
            frontend,
            DesktopOptions {
                settings: Settings::default(),
                download_dir: Some("downloads".into()),
                tray: false,
                show_window: true,
                startup: None,
            },
            cx,
        )
    });
    port.events
        .try_send(FrontendEvent::Engine(Event::Snapshot {
            tasks: Vec::new(),
            settings: Settings::default(),
        }))
        .unwrap();
    cx.run_until_parked();
    let (handle, _) = cx.update(|cx| {
        gpui_kit::open_window(Default::default(), cx, |_, cx| cx.new(|_| gpui_kit::Empty)).unwrap()
    });
    (controller, port, VisualTestContext::from_window(handle, cx))
}

#[gpui_kit::test]
fn new_form_validates_input_and_sends_one_command_until_its_reply(cx: &mut TestAppContext) {
    let (controller, port, mut visual) = fixture(cx);
    let form = visual.update(|window, cx| cx.new(|cx| NewForm::new(controller, window, cx)));
    visual.update(|window, cx| {
        form.update(cx, |form, cx| {
            form.url.update(cx, |input, cx| {
                input.set_value("https://user:password@example.test/file", window, cx)
            });
            form.submit(window, cx);
            assert_eq!(form.error, Some("form-invalid-url"));
            assert!(port.requests.is_empty());
            form.url.update(cx, |input, cx| {
                input.set_value("https://example.test/file?token=private", window, cx)
            });
            form.name
                .update(cx, |input, cx| input.set_value("报告.pdf", window, cx));
            form.connections
                .update(cx, |input, cx| input.set_value("4", window, cx));
            form.start = false;
            form.submit(window, cx);
            form.submit(window, cx);
        })
    });
    assert_eq!(port.requests.len(), 1);
    let request = port.requests.try_recv().unwrap();
    let Command::CreateTask {
        task,
        choice: CreationChoice::Ask,
        remember_numbering: false,
    } = request.command
    else {
        panic!("expected task command");
    };
    assert_eq!(task.file_name.as_deref(), Some("报告.pdf"));
    assert_eq!(task.options.unwrap().connections, Some(4));
    assert!(!task.start);
    port.events
        .try_send(FrontendEvent::Reply {
            id: request.id,
            result: Err(CommandError::Unavailable),
        })
        .unwrap();
    visual.run_until_parked();
    form.read_with(cx, |form, _| {
        assert!(form.pending.is_none());
        assert_eq!(form.error, Some("error-outcome-unknown"));
    });
    assert!(port.requests.is_empty());
}

#[gpui_kit::test]
fn source_preview_ignores_old_addresses_and_keeps_manual_names_and_categories(
    cx: &mut TestAppContext,
) {
    let (controller, port, mut visual) = fixture(cx);
    let form = visual.update(|window, cx| cx.new(|cx| NewForm::new(controller, window, cx)));
    visual.update(|window, cx| {
        form.update(cx, |form, cx| {
            form.url.update(cx, |input, cx| {
                input.set_value("https://example.test/old", window, cx)
            });
            form.name
                .update(cx, |input, cx| input.set_value("手工.pdf", window, cx));
            form.category_id = Some(4);
        });
    });
    visual.run_until_parked();
    visual.update(|window, cx| form.update(cx, |form, cx| form.probe(window, cx)));
    let first = port.requests.try_recv().unwrap();
    assert!(matches!(first.command, Command::ProbeSource { .. }));
    visual.update(|window, cx| {
        form.update(cx, |form, cx| {
            form.url.update(cx, |input, cx| {
                input.set_value("https://example.test/new", window, cx)
            });
        });
    });
    visual.run_until_parked();
    visual.update(|window, cx| form.update(cx, |form, cx| form.probe(window, cx)));
    let second = port.requests.try_recv().unwrap();
    let preview = |name: &str| {
        Ok(Response::SourcePreview {
            preview: SourcePreview {
                file_name: name.into(),
                total_bytes: Some(2048),
                supports_resume: true,
            },
        })
    };
    port.events
        .try_send(FrontendEvent::Reply {
            id: first.id,
            result: preview("old.zip"),
        })
        .unwrap();
    visual.run_until_parked();
    form.read_with(cx, |form, _| {
        assert!(form.preview.is_none());
        assert_eq!(form.probing.map(|(id, _)| id), Some(second.id));
    });
    port.events
        .try_send(FrontendEvent::Reply {
            id: second.id,
            result: preview("new.zip"),
        })
        .unwrap();
    visual.run_until_parked();
    form.read_with(cx, |form, cx| {
        assert_eq!(form.preview.as_ref().unwrap().file_name, "new.zip");
        assert_eq!(form.name.read(cx).value().as_str(), "手工.pdf");
        assert_eq!(form.category_id, Some(4));
    });
    visual.update(|window, cx| form.update(cx, |form, cx| form.submit(window, cx)));
    let Command::CreateTask { task, .. } = port.requests.try_recv().unwrap().command else {
        panic!("missing add command");
    };
    assert_eq!(task.file_name.as_deref(), Some("手工.pdf"));
    assert_eq!(task.category_id, Some(4));
    assert_eq!(task.source, "https://example.test/new");
}

#[gpui_kit::test]
fn preview_failures_stay_in_the_form_and_do_not_claim_to_add_a_task(cx: &mut TestAppContext) {
    let (controller, port, mut visual) = fixture(cx);
    let form =
        visual.update(|window, cx| cx.new(|cx| NewForm::new(controller.clone(), window, cx)));
    visual.update(|window, cx| {
        form.update(cx, |form, cx| {
            form.url.update(cx, |input, cx| {
                input.set_value("https://example.test/file", window, cx)
            });
        });
    });
    visual.run_until_parked();
    visual.update(|window, cx| {
        form.update(cx, |form, cx| {
            form.probe(window, cx);
            form.probe(window, cx);
        })
    });
    assert_eq!(port.requests.len(), 1);
    let request = port.requests.try_recv().unwrap();
    port.events
        .try_send(FrontendEvent::Reply {
            id: request.id,
            result: Err(CommandError::ProbeFailed {
                failure: od_core::model::TaskFailure::Authentication,
            }),
        })
        .unwrap();
    visual.run_until_parked();
    form.read_with(cx, |form, _| {
        assert!(form.probing.is_none());
        assert!(form.pending.is_none());
        assert_eq!(form.error, Some("failure-authentication"));
    });
    controller.read_with(cx, |controller, _| assert!(controller.error.is_none()));
    assert!(port.requests.is_empty());
}
