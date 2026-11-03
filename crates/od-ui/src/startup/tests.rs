use super::*;
use gpui_kit::TestAppContext;

#[gpui_kit::test]
fn startup_queries_and_changes_are_explicit_bounded_and_correlated(cx: &mut TestAppContext) {
    let (frontend, port) = od_core::startup::channel();
    let view = cx.new(|cx| StartupControl::new(Some(frontend), cx));
    assert!(port.requests.is_empty());
    view.update(cx, |view, cx| {
        view.set(true, cx);
        view.read(cx);
        view.read(cx);
    });
    assert_eq!(port.requests.len(), 1);
    let read = port.requests.try_recv().unwrap();
    assert!(matches!(read.command, StartupCommand::Read));
    port.replies
        .try_send(StartupReply {
            id: read.id + 1,
            result: Ok(StartupState::Enabled),
        })
        .unwrap();
    cx.run_until_parked();
    view.read_with(cx, |view, _| assert!(view.busy() && view.state.is_none()));
    port.replies
        .try_send(StartupReply {
            id: read.id,
            result: Ok(StartupState::Disabled),
        })
        .unwrap();
    cx.run_until_parked();
    view.update(cx, |view, cx| {
        view.set(true, cx);
        view.set(true, cx);
    });
    assert_eq!(port.requests.len(), 1);
    let write = port.requests.try_recv().unwrap();
    assert!(matches!(
        write.command,
        StartupCommand::Set {
            expected: StartupState::Disabled,
            enabled: true
        }
    ));
    port.replies
        .try_send(StartupReply {
            id: write.id,
            result: Ok(StartupState::Enabled),
        })
        .unwrap();
    cx.run_until_parked();
    view.read_with(cx, |view, _| {
        assert_eq!(view.state, Some(StartupState::Enabled))
    });
}

#[gpui_kit::test]
fn startup_failure_requires_fresh_read_and_never_replays_a_write(cx: &mut TestAppContext) {
    let (frontend, port) = od_core::startup::channel();
    let view = cx.new(|cx| StartupControl::new(Some(frontend), cx));
    view.update(cx, |view, cx| {
        view.state = Some(StartupState::Disabled);
        view.set(true, cx);
    });
    let write = port.requests.try_recv().unwrap();
    port.replies
        .try_send(StartupReply {
            id: write.id,
            result: Err(StartupError::Conflict),
        })
        .unwrap();
    cx.run_until_parked();
    view.update(cx, |view, cx| {
        assert_eq!(view.error, Some("startup-changed"));
        view.set(true, cx);
    });
    assert!(port.requests.is_empty());
    view.update(cx, |view, cx| view.read(cx));
    let read = port.requests.try_recv().unwrap();
    port.replies
        .try_send(StartupReply {
            id: read.id,
            result: Ok(StartupState::Occupied),
        })
        .unwrap();
    cx.run_until_parked();
    view.update(cx, |view, cx| {
        view.set(false, cx);
        view.set(true, cx);
    });
    assert!(port.requests.is_empty());
    port.replies.close();
    cx.run_until_parked();
    view.update(cx, |view, cx| {
        assert_eq!(view.error, Some("startup-unavailable"));
        assert!(!view.busy());
        view.read(cx);
    });
    assert!(port.requests.is_empty());
}

#[gpui_kit::test]
fn an_unavailable_platform_cannot_be_reported_as_enabled(cx: &mut TestAppContext) {
    let view = cx.new(|cx| StartupControl::new(None, cx));
    view.update(cx, |view, cx| {
        view.read(cx);
        view.set(true, cx);
        assert!(view.state.is_none());
        assert!(!view.busy());
        assert_eq!(view.error, Some("startup-unavailable"));
    });
}
