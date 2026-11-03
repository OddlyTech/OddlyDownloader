use super::*;
use od_core::secrets::{SecretText, SiteCredentials};

fn headers(value: &str) -> HeaderMap {
    let mut headers = HeaderMap::new();
    headers.insert(
        WWW_AUTHENTICATE,
        HeaderValue::from_bytes(value.as_bytes()).unwrap(),
    );
    headers
}

fn authentication() -> Authentication {
    Authentication::new(SiteCredentials {
        url_prefix: "http://example.test/".into(),
        username: "Mufasa".into(),
        password: SecretText::new("Circle of Life".into()),
    })
    .unwrap()
}

#[test]
fn digest_matches_rfc7616_vectors_for_md5_and_sha256() {
    for (algorithm, expected) in [
        ("MD5", "8ca523f5e9506fed4657c9700eebdbec"),
        (
            "SHA-256",
            "753927fa0e85d155564e2e272a28d1802ca10daf4496794697cf8db5856cb6c1",
        ),
    ] {
        let auth = authentication();
        let url = Url::parse("http://example.test/dir/index.html").unwrap();
        assert!(auth.cached(&url).unwrap().is_none());
        auth.challenge(&url, &headers(&format!("Digest realm=\"http-auth@example.org\", qop=\"auth, auth-int\", algorithm={algorithm}, nonce=\"7ypf/xlj9XXwfDPEoM4URrv/xwf94BcCAzFZH4GiTo0v\"")), None).unwrap();
        if let Session::Digest { cnonce, .. } =
            auth.sessions.lock().unwrap().get_mut(url.path()).unwrap()
        {
            *cnonce = "f2/wE4q74E6zIJEtWaHKaf5wv/H5QzzpXusqGemxURZJ".into();
        }
        let signed = auth.cached(&url).unwrap().unwrap();
        let value = signed.value.to_str().unwrap();
        assert!(value.contains(&format!("response=\"{expected}\"")));
        assert!(value.contains("nc=00000001"));
        assert!(signed.value.is_sensitive());
        assert!(!format!("{:?}", signed.value).contains(expected));
    }
}

#[test]
fn utf8_quoted_values_multiple_challenges_and_invalid_inputs_are_bounded() {
    let auth = authentication();
    let url = Url::parse("http://example.test/private").unwrap();
    let challenge = headers(
        r#"Negotiate abc==, Basic realm="fallback", Digest Realm="下载, \"区域\"", Nonce="合法", algorithm=SHA-256, qop="auth", charset=UTF-8"#,
    );
    auth.challenge(&url, &challenge, None).unwrap();
    let signed = auth.cached(&url).unwrap().unwrap();
    let text = std::str::from_utf8(signed.value.as_bytes()).unwrap();
    assert!(text.starts_with("Digest "));
    assert!(text.contains("下载"));
    assert!(text.contains("合法"));
    for invalid in [
        "Digest realm=\"unterminated",
        "Digest realm=\"x\", nonce=\"n\", nonce=\"duplicate\"",
        "Digest realm=\"x\", nonce=\"\"",
        "Digest realm=\"x\", nonce=\"n\", qop=\"unsupported\"",
        "Digest realm=\"x\", nonce=\"n\", algorithm=SHA-1, Basic realm=\"fallback\"",
        "Basic realm=\"x\", charset=unsupported",
        "Digest realm=\"中文\", nonce=\"n\" trailing",
    ] {
        assert!(select_challenge(&headers(invalid)).is_err());
    }
    assert!(parse_challenges("Basic realm=\"x\"\r\nInjected: value").is_err());
    assert!(
        parse_challenges(&format!(
            "Basic realm=\"{}\"",
            "x".repeat(MAX_CHALLENGE_BYTES)
        ))
        .is_err()
    );
    let mut variants = HeaderMap::new();
    for algorithm in ["MD5", "SHA-512-256", "SHA-256"] {
        variants.append(
            WWW_AUTHENTICATE,
            HeaderValue::from_str(&format!(
                "Digest realm=\"r\", nonce=\"n\", algorithm={algorithm}"
            ))
            .unwrap(),
        );
    }
    let Session::Digest { prompt, .. } = select_challenge(&variants).unwrap() else {
        panic!("digest expected")
    };
    assert_eq!(prompt.algorithm.algo, AlgorithmType::SHA2_512_256);
}

#[test]
fn concurrent_nonce_counts_never_reset_on_repeated_initial_challenges() {
    let auth = std::sync::Arc::new(authentication());
    let url = Url::parse("http://example.test/private?signature=synthetic").unwrap();
    let challenge = headers(r#"Digest realm="r", nonce="n", algorithm=SHA-256, qop="auth""#);
    auth.challenge(&url, &challenge, None).unwrap();
    let handles: Vec<_> = (0..16)
        .map(|_| {
            let auth = auth.clone();
            let url = url.clone();
            let challenge = challenge.clone();
            std::thread::spawn(move || {
                auth.challenge(&url, &challenge, None).unwrap();
                let signed = auth.cached(&url).unwrap().unwrap();
                let value = signed.value.to_str().unwrap();
                assert!(value.contains("uri=\"/private?signature=synthetic\""));
                digest_auth::AuthorizationHeader::parse(value).unwrap().nc
            })
        })
        .collect();
    let counts: std::collections::BTreeSet<_> = handles
        .into_iter()
        .map(|handle| handle.join().unwrap())
        .collect();
    assert_eq!(counts, (1..=16).collect());
    assert!(
        auth.cached(&Url::parse("http://example.test/other").unwrap())
            .unwrap()
            .is_none()
    );
    assert!(
        auth.cached(&Url::parse("http://outside.test/private").unwrap())
            .unwrap()
            .is_none()
    );
}

#[test]
fn authentication_failures_require_a_new_stale_nonce_without_downgrading() {
    let auth = authentication();
    let url = Url::parse("http://example.test/private").unwrap();
    auth.challenge(
        &url,
        &headers(r#"Digest realm="r", nonce="n", algorithm=SHA-256, qop="auth""#),
        None,
    )
    .unwrap();
    let previous = auth.cached(&url).unwrap().unwrap().attempt;
    for invalid in [
        r#"Basic realm="r""#,
        r#"Digest realm="r", nonce="next", algorithm=SHA-256, qop="auth""#,
        r#"Digest realm="r", nonce="n", algorithm=SHA-256, qop="auth", stale=true"#,
        r#"Digest realm="r", nonce="next", algorithm=MD5, qop="auth", stale=true"#,
        r#"Digest realm="other", nonce="next", algorithm=SHA-256, qop="auth", stale=true"#,
    ] {
        assert!(
            auth.challenge(&url, &headers(invalid), Some(&previous))
                .is_err()
        );
    }
    auth.challenge(
        &url,
        &headers(r#"Digest realm="r", nonce="next", algorithm=SHA-256, qop="auth", stale=true"#),
        Some(&previous),
    )
    .unwrap();
    assert!(
        auth.cached(&url)
            .unwrap()
            .unwrap()
            .value
            .to_str()
            .unwrap()
            .contains("nc=00000001")
    );
}

#[test]
fn legacy_session_digest_sends_the_cnonce_used_for_its_hash() {
    let auth = authentication();
    let url = Url::parse("http://example.test/private").unwrap();
    auth.challenge(
        &url,
        &headers(r#"Digest realm="r", nonce="n", algorithm=SHA-256-sess"#),
        None,
    )
    .unwrap();
    if let Session::Digest { cnonce, .. } =
        auth.sessions.lock().unwrap().get_mut(url.path()).unwrap()
    {
        *cnonce = "0123456789abcdef".into();
    }
    let signed = auth.cached(&url).unwrap().unwrap();
    let value = signed.value.to_str().unwrap();
    // Independently computed with Python hashlib, including the session HA1.
    assert!(
        value.contains(
            "response=\"4f92982930c773b9fe45bf4a722c7dc043d4766a6b72771ae5a262e9bee179dc\""
        )
    );
    assert!(value.contains("cnonce=\"0123456789abcdef\""));
    assert!(!value.contains("qop="));
}
