use gpui_kit::{TestAppContext, VisualTestContext};
use od_core::frontend::{FrontendEvent, ServicePort};
use od_core::protocol::{CommandError, Event};
use od_core::secrets::SiteLogin;

use super::super::tests::fixture;
use super::*;

fn setup(
    cx: &mut TestAppContext,
) -> (
    Entity<Controller>,
    Entity<CredentialsView>,
    ServicePort,
    VisualTestContext,
) {
    let (controller, port, mut visual) = fixture(cx);
    let view = visual
        .update(|window, cx| cx.new(|cx| CredentialsView::new(controller.clone(), window, cx)));
    let request = port.requests.try_recv().unwrap();
    assert!(matches!(request.command, Command::ListSiteLogins));
    port.events
        .try_send(FrontendEvent::Reply {
            id: request.id,
            result: Ok(Response::SiteLogins {
                logins: vec![site(7)],
                pending_cleanup: 0,
            }),
        })
        .unwrap();
    visual.run_until_parked();
    (controller, view, port, visual)
}

fn site(revision: u64) -> SiteLogin {
    SiteLogin {
        id: 4,
        revision,
        url_prefix: "https://example.test/private/".into(),
        username: "fixture-user".into(),
    }
}

#[gpui_kit::test]
fn account_form_validates_password_intent_submits_once_and_clears_input_history(
    cx: &mut TestAppContext,
) {
    let (_, view, port, mut visual) = setup(cx);
    visual.update(|window, cx| {
        view.update(cx, |view, cx| {
            view.edit(None, window, cx);
            view.address.update(cx, |input, cx| {
                input.set_value("https://EXAMPLE.test/private", window, cx)
            });
            view.username
                .update(cx, |input, cx| input.set_value("fixture-user", window, cx));
            view.save(window, cx);
            assert_eq!(view.error, Some("credentials-password-required"));
            assert!(port.requests.is_empty());
            view.password.update(cx, |input, cx| {
                input.replace_all("synthetic-password", window, cx)
            });
        });
        let password = view.read(cx).password.clone();
        window.open_dialog(cx, move |dialog, _, _| dialog.child(Input::new(&password)));
    });
    visual.run_until_parked();
    visual.update(|window, cx| {
        view.update(cx, |view, cx| {
            view.save(window, cx);
            view.save(window, cx);
            assert!(view.password.read(cx).value().is_empty());
            view.password.read(cx).focus_handle(cx).focus(window, cx);
        });
    });
    assert_eq!(port.requests.len(), 1);
    let request = port.requests.try_recv().unwrap();
    assert!(!format!("{:?}", request.command).contains("synthetic-password"));
    let Command::PutSiteLoginIfUnchanged { login, expected } = request.command else {
        panic!("expected site write")
    };
    assert_eq!(expected, None);
    assert_eq!(login.url_prefix, "https://example.test/private");
    assert_eq!(login.password.expose(), "synthetic-password");
    visual.dispatch_action(gpui_kit::component::input::Undo);
    visual.run_until_parked();
    view.read_with(cx, |view, cx| {
        assert!(view.password.read(cx).value().is_empty())
    });
    assert!(port.requests.is_empty());
}

#[gpui_kit::test]
fn account_replacement_and_confirmation_use_the_observed_revision_and_surface_conflicts(
    cx: &mut TestAppContext,
) {
    let (controller, view, port, mut visual) = setup(cx);
    visual.update(|window, cx| {
        view.update(cx, |view, cx| {
            let account = view.accounts[0].clone();
            view.edit(Some(account), window, cx);
            assert!(view.password.read(cx).value().is_empty());
            view.username
                .update(cx, |input, cx| input.set_value("edited-user", window, cx));
            view.empty_password = true;
            view.save(window, cx);
        })
    });
    let request = port.requests.try_recv().unwrap();
    assert!(
        matches!(request.command, Command::PutSiteLoginIfUnchanged { expected: Some(expected), login } if expected == site(7).version() && login.username == "edited-user" && login.password.expose().is_empty())
    );
    port.events
        .try_send(FrontendEvent::Reply {
            id: request.id,
            result: Err(CommandError::Conflict),
        })
        .unwrap();
    visual.run_until_parked();
    visual.update(|window, cx| {
        view.update(cx, |view, cx| {
            assert_eq!(view.error, Some("credentials-changed"));
            assert_eq!(view.username.read(cx).value().as_str(), "edited-user");
            assert!(!view.empty_password);
            view.ask_remove(view.accounts[0].clone(), window, cx);
            assert!(port.requests.is_empty());
            view.remove(cx);
            view.remove(cx);
        })
    });
    assert_eq!(port.requests.len(), 1);
    let request = port.requests.try_recv().unwrap();
    assert!(
        matches!(request.command, Command::RemoveSiteLoginIfUnchanged { expected } if expected == site(7).version())
    );
    port.events
        .try_send(FrontendEvent::Reply {
            id: request.id,
            result: Err(CommandError::Conflict),
        })
        .unwrap();
    visual.run_until_parked();
    view.read_with(cx, |view, _| {
        assert_eq!(view.error, Some("credentials-changed"))
    });
    controller.read_with(cx, |controller, _| assert!(controller.error.is_none()));
}

#[gpui_kit::test]
fn account_disconnect_clears_password_and_reconnect_only_refreshes_metadata(
    cx: &mut TestAppContext,
) {
    let (_, view, port, mut visual) = setup(cx);
    visual.update(|window, cx| {
        view.update(cx, |view, cx| {
            view.edit(Some(view.accounts[0].clone()), window, cx);
            view.password.update(cx, |input, cx| {
                input.set_value("submitted-password", window, cx)
            });
            view.save(window, cx);
        })
    });
    let write = port.requests.try_recv().unwrap();
    port.events.try_send(FrontendEvent::Disconnected).unwrap();
    visual.run_until_parked();
    view.read_with(cx, |view, cx| {
        assert!(!view.busy());
        assert!(view.password.read(cx).value().is_empty());
        assert_eq!(view.error, Some("credentials-outcome-unknown"));
    });
    port.events
        .try_send(FrontendEvent::Engine(Event::Snapshot {
            tasks: Vec::new(),
            settings: Default::default(),
        }))
        .unwrap();
    visual.run_until_parked();
    assert_eq!(port.requests.len(), 1);
    let refresh = port.requests.try_recv().unwrap();
    assert!(matches!(refresh.command, Command::ListSiteLogins));
    port.events
        .try_send(FrontendEvent::Reply {
            id: write.id,
            result: Ok(Response::SiteLogin { login: site(8) }),
        })
        .unwrap();
    visual.run_until_parked();
    view.read_with(cx, |view, _| {
        assert_eq!(view.pending.as_ref().map(|value| value.0), Some(refresh.id))
    });
    port.events
        .try_send(FrontendEvent::Reply {
            id: refresh.id,
            result: Ok(Response::SiteLogins {
                logins: vec![site(8)],
                pending_cleanup: 0,
            }),
        })
        .unwrap();
    visual.run_until_parked();
    assert!(port.requests.is_empty());
    view.read_with(cx, |view, _| {
        assert_eq!(view.accounts[0].version.revision, 8);
        // Refresh never silently advances the baseline of an open editor.
        assert_eq!(
            view.editor.as_ref().unwrap().expected,
            Some(site(7).version())
        );
    });
}

#[gpui_kit::test]
fn switching_account_kinds_clears_secret_input_and_keeps_proxy_commands_separate(
    cx: &mut TestAppContext,
) {
    let (_, view, port, mut visual) = setup(cx);
    visual.update(|window, cx| {
        view.update(cx, |view, cx| {
            view.edit(None, window, cx);
            view.password.update(cx, |input, cx| {
                input.replace_all("site-only-password", window, cx)
            });
            view.switch(Kind::Proxy, window, cx);
            assert!(view.password.read(cx).value().is_empty());
        })
    });
    let request = port.requests.try_recv().unwrap();
    assert!(matches!(request.command, Command::ListProxyLogins));
    port.events
        .try_send(FrontendEvent::Reply {
            id: request.id,
            result: Ok(Response::ProxyLogins {
                logins: Vec::new(),
                pending_cleanup: 2,
            }),
        })
        .unwrap();
    visual.run_until_parked();
    visual.update(|window, cx| {
        view.update(cx, |view, cx| {
            view.edit(None, window, cx);
            view.address.update(cx, |input, cx| {
                input.set_value("socks5h://LOCALHOST:1080", window, cx)
            });
            view.username
                .update(cx, |input, cx| input.set_value("proxy-user", window, cx));
            view.password.update(cx, |input, cx| {
                input.set_value("proxy-password", window, cx)
            });
            view.save(window, cx);
            assert_eq!(view.cleanup_pending, 2);
        })
    });
    let request = port.requests.try_recv().unwrap();
    assert!(
        matches!(request.command, Command::PutProxyLoginIfUnchanged { login, expected: None } if login.endpoint == "socks5h://localhost:1080/" && login.password.expose() == "proxy-password")
    );
}

#[gpui_kit::test]
fn failed_password_cleanup_refreshes_the_committed_account_removal(cx: &mut TestAppContext) {
    let (_, view, port, mut visual) = setup(cx);
    visual.update(|window, cx| {
        view.update(cx, |view, cx| {
            view.ask_remove(view.accounts[0].clone(), window, cx);
            view.remove(cx);
        });
    });
    let remove = port.requests.try_recv().unwrap();
    port.events
        .try_send(FrontendEvent::Reply {
            id: remove.id,
            result: Err(CommandError::Credentials),
        })
        .unwrap();
    visual.run_until_parked();
    let reload = port.requests.try_recv().unwrap();
    assert!(matches!(reload.command, Command::ListSiteLogins));
    port.events
        .try_send(FrontendEvent::Reply {
            id: reload.id,
            result: Ok(Response::SiteLogins {
                logins: Vec::new(),
                pending_cleanup: 1,
            }),
        })
        .unwrap();
    visual.run_until_parked();
    view.read_with(cx, |view, _| {
        assert!(view.accounts.is_empty());
        assert!(view.removing.is_none());
        assert!(!view.busy());
        assert_eq!(view.cleanup_pending, 1);
        assert_eq!(view.error, Some("error-credentials"));
    });
    assert!(port.requests.is_empty());
}
