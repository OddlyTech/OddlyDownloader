use gpui_kit::TestAppContext;
use od_core::creation::ConflictKind;
use od_core::frontend::FrontendEvent;
use od_core::protocol::{CommandError, Event};

use super::super::tests::fixture;
use super::*;

fn prompt(nonce: u8) -> ResponseNamePrompt {
    ResponseNamePrompt {
        id: 42,
        nonce: [nonce; 16],
        conflict: NameConflict {
            save_dir: "downloads".into(),
            file_name: "server.zip".into(),
            kind: ConflictKind::File,
            existing_task: None,
            can_resume: false,
            overwrite: None,
        },
    }
}

#[gpui_kit::test]
fn response_choice_is_sent_once_and_disconnect_never_replays_it(cx: &mut TestAppContext) {
    let (controller, port, mut visual) = fixture(cx);
    let requested = prompt(1);
    port.events
        .try_send(FrontendEvent::Engine(Event::ResponseNameRequested {
            prompt: Box::new(requested.clone()),
        }))
        .unwrap();
    visual.run_until_parked();
    let form = visual.update(|window, cx| {
        cx.new(|cx| ResponseForm::new(controller.clone(), requested.clone(), window, cx))
    });
    visual.update(|_, cx| {
        form.update(cx, |form, cx| {
            form.choose(CreationChoice::Number, true, cx);
            form.choose(CreationChoice::Number, true, cx);
        })
    });
    assert_eq!(port.requests.len(), 1);
    let request = port.requests.try_recv().unwrap();
    assert!(
        matches!(request.command, Command::ChooseResponseName { id: 42, nonce, choice: Some(CreationChoice::Number), remember_numbering: true } if nonce == requested.nonce)
    );
    port.events.try_send(FrontendEvent::Disconnected).unwrap();
    port.events
        .try_send(FrontendEvent::Reply {
            id: request.id,
            result: Err(CommandError::Unavailable),
        })
        .unwrap();
    visual.run_until_parked();
    assert!(port.requests.is_empty());
    controller.read_with(cx, |controller, _| {
        assert!(controller.response_names.is_empty())
    });
    form.read_with(cx, |form, _| assert!(form.pending.is_none()));
}

#[gpui_kit::test]
fn a_late_reply_or_end_event_cannot_close_the_next_response_prompt(cx: &mut TestAppContext) {
    let (controller, port, mut visual) = fixture(cx);
    let first = prompt(1);
    port.events
        .try_send(FrontendEvent::Engine(Event::ResponseNameRequested {
            prompt: Box::new(first.clone()),
        }))
        .unwrap();
    visual.run_until_parked();
    let form = visual.update(|window, cx| {
        let form = cx.new(|cx| ResponseForm::new(controller, first.clone(), window, cx));
        let child = form.clone();
        window.open_dialog(cx, move |dialog, _, _| dialog.child(child.clone()));
        form
    });
    visual.update(|_, cx| {
        form.update(cx, |form, cx| {
            form.choose(CreationChoice::Number, false, cx)
        })
    });
    let request = port.requests.try_recv().unwrap();
    let next = prompt(2);
    port.events
        .try_send(FrontendEvent::Engine(Event::ResponseNameRequested {
            prompt: Box::new(next.clone()),
        }))
        .unwrap();
    port.events
        .try_send(FrontendEvent::Reply {
            id: request.id,
            result: Ok(Response::Ack),
        })
        .unwrap();
    port.events
        .try_send(FrontendEvent::Engine(Event::ResponseNameEnded {
            id: 42,
            nonce: first.nonce,
        }))
        .unwrap();
    visual.run_until_parked();
    visual.update(|window, cx| {
        assert!(window.has_active_dialog(cx));
        assert_eq!(form.read(cx).prompt.nonce, next.nonce);
        assert!(form.read(cx).pending.is_none());
    });
    visual.update(|_, cx| {
        form.update(cx, |form, cx| {
            form.choose(CreationChoice::Number, false, cx)
        });
    });
    let current = port.requests.try_recv().unwrap();
    port.events
        .try_send(FrontendEvent::Reply {
            id: current.id,
            result: Ok(Response::Ack),
        })
        .unwrap();
    visual.run_until_parked();
    visual.update(|window, cx| {
        assert!(!window.has_active_dialog(cx));
        assert!(form.read(cx).controller.read(cx).response_names.is_empty());
    });
    port.events
        .try_send(FrontendEvent::Engine(Event::ResponseNameEnded {
            id: 42,
            nonce: next.nonce,
        }))
        .unwrap();
    visual.run_until_parked();
    visual.update(|window, cx| assert!(!window.has_active_dialog(cx)));
    assert!(port.requests.is_empty());
}

#[gpui_kit::test]
fn pending_response_names_wait_for_the_active_form_and_snapshot_removes_old_prompts(
    cx: &mut TestAppContext,
) {
    let (controller, port, mut visual) = fixture(cx);
    port.events
        .try_send(FrontendEvent::Engine(Event::ResponseNameRequested {
            prompt: Box::new(prompt(1)),
        }))
        .unwrap();
    visual.run_until_parked();
    visual.update(|window, cx| {
        window.open_dialog(cx, |dialog, _, _| dialog);
        maybe_open_response_name(controller.clone(), window, cx);
        window.close_dialog(cx);
        assert!(!window.has_active_dialog(cx));
        assert_eq!(controller.read(cx).response_names.len(), 1);
        open_response_name(controller.clone(), 42, window, cx);
        assert!(window.has_active_dialog(cx));
    });
    port.events
        .try_send(FrontendEvent::Engine(Event::Snapshot {
            tasks: Vec::new(),
            settings: Default::default(),
        }))
        .unwrap();
    visual.run_until_parked();
    visual.update(|window, cx| assert!(!window.has_active_dialog(cx)));
    assert!(port.requests.is_empty());
}
